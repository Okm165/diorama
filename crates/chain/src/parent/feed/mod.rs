//! The feed bridge: the parent chain's live feed rounds → the devnet's
//! mirror aggregators.
//!
//! **The bridge is the single price writer** of every feed it is configured
//! for, and it owns the target end to end: it installs the mirror runtime at
//! the target address itself (the aggregator behind the production proxy, so
//! a consumer reads the proxy it reads in production and hears the
//! aggregator's events where it hears them in production) and writes each
//! source round onto it. The value's source is the *parent chain's* proxy
//! for the same feed, read at the source block the applier last landed on T —
//! the devnet serves the round mainnet served at that block, never a newer
//! one. The proxy on T is the source's own ([`proxy`]), and every log the
//! source aggregator emits is emitted at the target ([`events`]).
//!
//! Stamping carries the source: the target's `updatedAt` is the source
//! round's own `updatedAt`. T's clock is aligned to the source's block
//! timestamps, so a round's age on T is its age on mainnet — a feed that is
//! quiet for its heartbeat reads as old here exactly as it does there, and a
//! stopped publisher goes stale. Nothing re-stamps a round to keep it fresh.
//!
//! Every write is silent (`anvil_setStorageAt`): no transaction, no writer
//! account, no nonce and no block to wait for, so a chain without a producer
//! cannot wedge the bridge (measured 2026-11-23: 17,781 `nonce too low`
//! refusals in five hours while T mined nothing).
//!
//! Scenario discipline, the named-feed contract both engines serve
//! (`diorama_devnet::named_feeds`): `override` holds a feed at a scripted
//! answer, which the bridge restates at the scripted heartbeat so the
//! scenario does not go stale by itself; `pause` is the outage — the bridge
//! stops and the round ages; `resume` hands the feed back to its source. A
//! write that did not come through those doors is a scenario too: the bridge
//! detects it (the target no longer holds the round it last wrote) and
//! pauses the feed instead of overwriting the value.
//!
//! An override or a pause is taken only inside a recorded test run
//! (`diorama_devnet::runs`, the owner's decision of 2026-12-13): T's run book
//! is the bridge's, in the engine's state directory; a run's end, or its
//! deadline (checked every pass), resumes every feed it named. A scripted
//! round emits the production update's events ([`events::scripted_round`]).
pub(crate) mod chainlink;
pub(crate) mod events;
pub(crate) mod http;
pub(crate) mod metrics;
pub(crate) mod policy;
pub(crate) mod proxy;

use crate::parent::ctx::Ctx;
use crate::parent::error::{Error, Result};
use diorama_config::FeedSection;
use diorama_devnet::facts::Fact;
use diorama_devnet::named_feeds::{restate_due, FeedOwner, FeedStatus};
use diorama_devnet::runs::{EndWhy, Run, RunBook, RunStart};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

pub(crate) use http::admin_routes;

use crate::parent::feed::chainlink::{
    aggregator_round_id, install, is_installed, proxy_aggregator, read_decimals, read_round,
    read_target_round, write_round, Round,
};
pub(crate) use crate::parent::feed::metrics::FeedBridgeMetrics;
use crate::parent::feed::policy::{step, Step};

/// What a scenario holds a feed at, if anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hold {
    /// Nothing: the bridge follows the source.
    Source,
    /// The outage: nobody writes the feed, and its round ages.
    Paused,
    /// A scripted answer, restated at the scripted heartbeat.
    Scripted(i128),
}

impl Hold {
    fn owner(self) -> FeedOwner {
        match self {
            Hold::Source => FeedOwner::Bridge,
            Hold::Paused | Hold::Scripted(_) => FeedOwner::Scenario,
        }
    }
}

/// One feed's runtime state (the section is the config; this is the truth the
/// pass compares against).
struct FeedRuntime {
    section: FeedSection,
    /// The round the bridge last wrote (or found already in step). `None` is
    /// first contact: a fresh install, a restart, or a hand-back.
    written: Mutex<Option<Round>>,
    /// What a scenario holds the feed at.
    hold: Mutex<Hold>,
    /// The last pass fault, when one happened (the verifier caught a wiped
    /// target error-looping invisibly: /admin/feed showed a stale value and
    /// the counter never moved).
    last_error: Mutex<Option<String>>,
    /// The source's decimals (read at boot; the install writes the same).
    decimals: u8,
    /// The proxy is the source's on T ([`proxy`]): checked once per process
    /// and after every install.
    proxy_restored: AtomicBool,
    /// Whether the target gets the bridge's window echo ([`events`]); false
    /// at first contact (a start, an install, a hand-back).
    following: AtomicBool,
    /// The source round last read, with the block (number and hash) it was
    /// read at: a pass at the same block reuses it (a round at a block never
    /// changes; the hash keeps a reorged block a new read).
    source_read: Mutex<Option<(SourceBlock, (Round, u128))>>,
}

/// A source block as the bridge reads at it: its number and, once the
/// applier recorded it, its hash.
type SourceBlock = (u64, Option<alloy_primitives::B256>);

impl FeedRuntime {
    fn written(&self) -> Option<Round> {
        *self.written.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_written(&self, round: Option<Round>) {
        *self.written.lock().unwrap_or_else(PoisonError::into_inner) = round;
    }

    fn hold(&self) -> Hold {
        *self.hold.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_hold(&self, hold: Hold) {
        *self.hold.lock().unwrap_or_else(PoisonError::into_inner) = hold;
    }

    fn following(&self) -> bool {
        self.following.load(Ordering::Relaxed)
    }

    fn set_following(&self, following: bool) {
        self.following.store(following, Ordering::Relaxed);
    }

    fn set_last_error(&self, error: Option<String>) {
        *self
            .last_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = error;
    }
}

// TRUST: the mirror aggregators are the devnet's own price surface. The
// guards: the install writes the source's decimals (an unscaled answer would
// poison every consumer), and a round the bridge did not write pauses the
// feed — a scenario's crash is never overwritten.

pub(crate) struct FeedBridge {
    feeds: Vec<FeedRuntime>,
    poll: Duration,
    /// The cheatcode batch bound the applier uses (the deployment's contract).
    chunk_size: usize,
    /// How old a scripted round may get before the bridge restates it.
    scripted_heartbeat_secs: u64,
    /// Shared with the Ctx so `/metrics` renders the bridge's counters.
    pub metrics: Arc<FeedBridgeMetrics>,
    /// T's recorded test runs: the only door to an override or a pause.
    pub runs: RunBook,
    /// The source block the following feeds' events are echoed through
    /// (`None` before the first echo).
    echoed_through: Mutex<Option<u64>>,
}

/// What one feed's pass did, for the pass's echo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Passed {
    /// The pass failed: the feed stays at first contact.
    Failed,
    /// Nothing published (in step, held, or nothing applied yet).
    Quiet,
    /// The source's aggregator round `.0` was published.
    Published(u128),
}

impl FeedBridge {
    /// Build the bridge: read the source's decimals for every feed up front
    /// (an unreachable source feed is a boot fault naming it — a silently
    /// mis-scaled price would poison every scenario).
    pub async fn new(ctx: &Ctx) -> Result<Self> {
        let section = &ctx.engine.feed_bridge;
        if section.feeds.is_empty() {
            return Err(Error::FeedBridgeUnconfigured);
        }
        let mut feeds = Vec::with_capacity(section.feeds.len());
        for feed in &section.feeds {
            let decimals = read_decimals(&ctx.source_rpc, feed.source)
                .await
                .map_err(|e| Error::FeedBridgeFeed {
                    feed: feed.name.clone(),
                    what: "source decimals",
                    source: Box::new(e),
                })?;
            feeds.push(FeedRuntime {
                section: feed.clone(),
                written: Mutex::new(None),
                hold: Mutex::new(Hold::Source),
                last_error: Mutex::new(None),
                decimals,
                proxy_restored: AtomicBool::new(false),
                following: AtomicBool::new(false),
                source_read: Mutex::new(None),
            });
        }
        Ok(Self {
            feeds,
            poll: Duration::from_millis(section.poll_interval_ms),
            chunk_size: ctx.engine.loops.chunk_size,
            scripted_heartbeat_secs: ctx.engine.scripted_feed_heartbeat_secs,
            metrics: ctx.feed_bridge_metrics.clone(),
            runs: RunBook::open(Some(ctx.engine.state_dir.join("runs.jsonl")))?,
            echoed_through: Mutex::new(None),
        })
    }

    /// Run forever: one pass per applied source block, with the configured
    /// interval as the reconciliation net.
    ///
    /// A source feed answer can only move in a source block, and the applier
    /// mirrors every one, so `ctx.feed_wake` is the primary cadence. The timer
    /// remains for the cases the wake cannot cover (a bridge that started
    /// after the block, a source read that failed transiently, a catch-up
    /// that does not wake per block).
    pub async fn run(self: Arc<Self>, ctx: Arc<Ctx>) {
        loop {
            self.end_due_runs();
            let mut passed = Vec::with_capacity(self.feeds.len());
            for feed in &self.feeds {
                match self.pass_one(&ctx, feed).await {
                    Ok(published) => {
                        feed.set_last_error(None);
                        passed.push(published.map_or(Passed::Quiet, Passed::Published));
                    }
                    Err(e) => {
                        self.metrics.inc_pass_errors();
                        feed.set_last_error(Some(e.to_string()));
                        tracing::warn!(feed = %feed.section.name, error = %e, "feed bridge pass failed; will retry");
                        passed.push(Passed::Failed);
                    }
                }
            }
            if let Err(e) = self.echo(&ctx, &passed).await {
                self.metrics.inc_pass_errors();
                tracing::warn!(error = %e, "feed bridge echo failed; the window is read again next pass");
            }
            tokio::select! {
                biased;
                _ = ctx.feed_wake.notified() => {}
                _ = tokio::time::sleep(self.poll) => {}
            }
        }
    }

    /// One feed, one pass: a held feed is the scenario's (restated when it is
    /// scripted and due, left alone when it is paused); otherwise make sure
    /// the target is the bridge's own runtime, read both sides, apply the
    /// policy's decision, and make sure the proxy is the source's. Returns
    /// the aggregator round it published, if any (the pass's echo emits its
    /// events). The proxy comes after the publish: on the pass that installs
    /// the runtime, the proxy reads the target only once it serves the
    /// source's round.
    async fn pass_one(&self, ctx: &Ctx, feed: &FeedRuntime) -> Result<Option<u128>> {
        match feed.hold() {
            Hold::Source => {}
            Hold::Paused => {
                feed.set_following(false);
                return Ok(None);
            }
            Hold::Scripted(answer) => {
                feed.set_following(false);
                self.restate_if_due(ctx, feed, answer).await?;
                return Ok(None);
            }
        }
        // The source is read at the block T mirrors, not at the source's own
        // head: a round T's clock has not reached yet would carry a stamp in
        // T's future. Before the first applied block there is nothing to
        // mirror.
        let Some(at) = ctx.plane.state.source_last_block()? else {
            return Ok(None);
        };
        self.ensure_installed(ctx, feed).await?;
        let (source, source_id) = source_round(ctx, feed, at).await?;
        let source_id = aggregator_round_id(source_id);
        let Some((target, served_round_id)) =
            read_target_round(&ctx.target_rpc, feed.section.target).await?
        else {
            // The runtime is there but its words are not a round: the target
            // is not serving a feed. Install it again (every word) and let the
            // next pass make first contact — one line, not a fault per pass.
            self.install_target(ctx, feed, "its words did not decode as a round")
                .await?;
            return Ok(None);
        };
        let published = match step(feed.written(), target, source) {
            Step::Held => {
                feed.set_written(Some(source));
                None
            }
            Step::Publish => {
                self.publish(ctx, feed, (source, source_id), (target, served_round_id))
                    .await?;
                Some(source_id)
            }
            Step::Pause { found } => {
                self.pause_on(ctx, feed, found);
                return Ok(None);
            }
        };
        self.ensure_proxy(ctx, feed, at).await?;
        Ok(published)
    }

    /// The pass's echo ([`events::echo_pass`]): the following feeds get the
    /// window's events in one read; a feed at first contact gets the round it
    /// published this pass (if any) and follows from here. A held feed is
    /// neither; a feed whose pass failed stays at first contact.
    async fn echo(&self, ctx: &Ctx, passed: &[Passed]) -> Result<()> {
        let Some(at) = ctx.plane.state.source_last_block()? else {
            return Ok(());
        };
        let following: Vec<_> = self
            .feeds
            .iter()
            .filter(|feed| feed.hold() == Hold::Source && feed.following())
            .map(|feed| feed.section.target)
            .collect();
        let fresh: Vec<(&FeedRuntime, Passed)> = self
            .feeds
            .iter()
            .zip(passed.iter().copied())
            .filter(|(feed, passed)| feed.hold() == Hold::Source && !feed.following() && *passed != Passed::Failed)
            .collect();
        let first: Vec<_> = fresh
            .iter()
            .filter_map(|(feed, passed)| match passed {
                Passed::Published(round) => Some((feed.section.target, *round)),
                Passed::Quiet | Passed::Failed => None,
            })
            .collect();
        let through = *self.echoed_through.lock().unwrap_or_else(PoisonError::into_inner);
        let done = events::echo_pass(ctx, &following, &first, (through, at)).await?;
        *self.echoed_through.lock().unwrap_or_else(PoisonError::into_inner) = Some(done);
        for (feed, _) in fresh {
            feed.set_following(true);
        }
        Ok(())
    }

    /// The feed's proxy on T is the source's: restored once per process
    /// ([`proxy`]: its code and words from the source at `at`, its account
    /// handed back to the follow), and reading the feed's target on every
    /// pass. A proxy on another aggregator (a new phase on the source) fails
    /// the pass by name.
    async fn ensure_proxy(&self, ctx: &Ctx, feed: &FeedRuntime, at: u64) -> Result<()> {
        let proxy = feed.section.source;
        if !feed.proxy_restored.load(Ordering::Relaxed) {
            let writes = proxy::restore_writes(&ctx.source_rpc, &ctx.target_rpc, proxy, at).await?;
            if !writes.is_empty() {
                chainlink::apply(&ctx.target_rpc, &writes, self.chunk_size).await?;
            }
            let released = ctx.plane.shadow.lock()?.release(proxy);
            ctx.plane.save_shadow()?;
            if !writes.is_empty() || released > 0 {
                tracing::info!(feed = %feed.section.name, %proxy, restored = writes.len(), released, "the feed's proxy is the source's again: its code and words restored, its account handed back to the follow");
            }
            feed.proxy_restored.store(true, Ordering::Relaxed);
        }
        let reads = proxy_aggregator(&ctx.target_rpc, proxy).await?;
        if reads != feed.section.target {
            return Err(Error::FeedBridgeAbi {
                what: "the proxy's aggregator",
                detail: format!(
                    "proxy {proxy} reads {reads}, not the feed's target {}: a new phase on the source; set the row's target (and its fixture_addresses entry) to the new aggregator",
                    feed.section.target
                ),
            });
        }
        Ok(())
    }

    /// Restate a scripted answer once its round is the scripted heartbeat old
    /// on T's own clock. A target that no longer holds the scripted answer
    /// was moved through another door (the silent `/admin/feed` control): the
    /// bridge stops restating and leaves the value alone.
    async fn restate_if_due(&self, ctx: &Ctx, feed: &FeedRuntime, answer: i128) -> Result<()> {
        let Some((target, served_round_id)) =
            read_target_round(&ctx.target_rpc, feed.section.target).await?
        else {
            return Ok(());
        };
        if target.answer != answer {
            feed.set_hold(Hold::Paused);
            tracing::warn!(
                feed = %feed.section.name,
                scripted = answer,
                found = target.answer,
                "the scripted answer was moved by another writer; the bridge stops restating it"
            );
            return Ok(());
        }
        let head_ts = head_timestamp(ctx).await?;
        if !restate_due(head_ts, target.updated_at, self.scripted_heartbeat_secs) {
            return Ok(());
        }
        let round = Round {
            answer,
            updated_at: head_ts,
        };
        let id = write_round(
            &ctx.target_rpc,
            feed.section.target,
            Some((target, served_round_id)),
            (round, None),
            self.chunk_size,
        )
        .await?;
        feed.set_written(Some(round));
        emit_scripted(ctx, feed, id, round).await?;
        tracing::info!(
            feed = %feed.section.name,
            answer,
            stamp = head_ts,
            "feed bridge restated the scripted answer (its heartbeat)"
        );
        Ok(())
    }

    /// Write the source's round onto the target and record it as the bridge's;
    /// `served` is the round the target serves now, which the write keeps in
    /// the target's history.
    async fn publish(
        &self,
        ctx: &Ctx,
        feed: &FeedRuntime,
        (source, source_id): (Round, u128),
        served: (Round, u128),
    ) -> Result<()> {
        write_round(
            &ctx.target_rpc,
            feed.section.target,
            Some(served),
            (source, Some(source_id)),
            self.chunk_size,
        )
        .await?;
        feed.set_written(Some(source));
        self.metrics.record_update(&feed.section.name);
        ctx.plane.facts.publish(Fact::FeedPublished {
            chain: "t",
            feed: feed.section.name.clone(),
            target: feed.section.target,
            answer: source.answer,
            source_stamp: source.updated_at,
        });
        tracing::info!(
            feed = %feed.section.name,
            answer = source.answer,
            source_stamp = source.updated_at,
            "feed bridge published"
        );
        Ok(())
    }

    /// A scenario owns this feed's value now; the bridge pauses it (resume
    /// hands back).
    fn pause_on(&self, ctx: &Ctx, feed: &FeedRuntime, found: Round) {
        feed.set_hold(Hold::Paused);
        self.metrics.record_pause(&feed.section.name);
        ctx.plane.facts.publish(Fact::FeedPaused {
            chain: "t",
            feed: feed.section.name.clone(),
            target: feed.section.target,
            found: found.answer,
        });
        tracing::warn!(
            feed = %feed.section.name,
            written = ?feed.written(),
            found = ?found,
            "a scenario owns this feed's value now; the bridge paused it (resume to hand back)"
        );
    }

    /// The target holds the mirror runtime with the source's decimals, or the
    /// bridge installs it now. A fresh fork serves the real aggregator proxy
    /// at the canonical address (whose round is frozen at the pin), and a
    /// chain reset takes an install with it; either way the next pass is
    /// first contact.
    async fn ensure_installed(&self, ctx: &Ctx, feed: &FeedRuntime) -> Result<()> {
        if is_installed(&ctx.target_rpc, feed.section.target, feed.decimals).await? {
            return Ok(());
        }
        self.install_target(ctx, feed, "the target did not hold the mirror aggregator")
            .await
    }

    /// Install the mirror aggregator at the feed's target and forget what the
    /// bridge wrote there before.
    async fn install_target(&self, ctx: &Ctx, feed: &FeedRuntime, why: &'static str) -> Result<()> {
        install(
            &ctx.target_rpc,
            feed.section.target,
            feed.decimals,
            self.chunk_size,
        )
        .await?;
        feed.set_written(None);
        feed.set_following(false);
        feed.proxy_restored.store(false, Ordering::Relaxed);
        tracing::info!(
            feed = %feed.section.name,
            target = %feed.section.target,
            decimals = feed.decimals,
            why,
            "feed bridge installed the mirror aggregator at the target"
        );
        Ok(())
    }

    /// The admin list: each feed's state.
    pub fn list(&self) -> Vec<FeedStatus> {
        self.feeds
            .iter()
            .map(|f| {
                let written = f.written();
                let hold = f.hold();
                FeedStatus {
                    kind: diorama_devnet::named_feeds::FeedKind::Bridged,
                    name: f.section.name.clone(),
                    target: format!("{:?}", f.section.target).to_lowercase(),
                    source: format!("{:?}", f.section.source).to_lowercase(),
                    owner: hold.owner(),
                    confirmed_answer: written.map(|r| r.answer),
                    confirmed_source_stamp: written.map(|r| r.updated_at),
                    scripted_answer: match hold {
                        Hold::Scripted(answer) => Some(answer),
                        Hold::Source | Hold::Paused => None,
                    },
                    last_error: f
                        .last_error
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone(),
                    decimals: Some(f.decimals),
                }
            })
            .collect()
    }

    /// The outage: the bridge stops writing this feed and nothing restates
    /// its round, so it ages past the consumer's bound.
    pub fn pause(&self, name: &str) -> Result<()> {
        let feed = self.find(name)?;
        feed.set_hold(Hold::Paused);
        tracing::warn!(feed = %feed.section.name, "feed paused: its round ages until resume");
        Ok(())
    }

    /// Hand a feed back to the bridge; the written round is forgotten so the
    /// next pass is first contact and re-establishes the source's round (the
    /// hand-back rule).
    pub fn resume(&self, name: &str) -> Result<()> {
        let feed = self.find(name)?;
        feed.set_written(None);
        feed.set_following(false);
        feed.set_hold(Hold::Source);
        tracing::info!(feed = %feed.section.name, "feed resumed: the bridge follows the source again");
        Ok(())
    }

    /// Hold a feed at `answer`: write it now and restate it at the scripted
    /// heartbeat. The round is stamped at T's head — a scenario's observation
    /// is made on the devnet, at the devnet's time.
    pub async fn override_answer(&self, ctx: &Ctx, name: &str, answer: i128) -> Result<()> {
        let feed = self.find(name)?;
        self.ensure_installed(ctx, feed).await?;
        let served = read_target_round(&ctx.target_rpc, feed.section.target).await?;
        let round = Round {
            answer,
            updated_at: head_timestamp(ctx).await?,
        };
        // The hold first: a pass racing the write must not read the
        // scenario's round as a foreign one, nor as its own to overwrite.
        feed.set_hold(Hold::Scripted(answer));
        let id = write_round(
            &ctx.target_rpc,
            feed.section.target,
            served,
            (round, None),
            self.chunk_size,
        )
        .await?;
        feed.set_written(Some(round));
        emit_scripted(ctx, feed, id, round).await?;
        tracing::warn!(feed = %feed.section.name, answer, stamp = round.updated_at, "feed overridden: a scenario holds its answer");
        Ok(())
    }

    /// Open a run on T: every name it lists is one of the bridged feeds.
    pub fn start_run(&self, start: RunStart) -> Result<Run> {
        for name in &start.names {
            self.find(name)?;
        }
        Ok(self.runs.start(start, diorama_config::boot::now_ms())?)
    }

    /// End run `id`: hand every feed it named back to its source (the next
    /// pass publishes the source's round and echoes its events), then record
    /// the end.
    pub fn end_run(&self, id: &str, why: EndWhy) -> Result<Run> {
        let run = self.runs.to_end(id)?;
        for name in &run.start.names {
            self.resume(name)?;
        }
        self.runs
            .ended(id, why, run.start.names.clone(), diorama_config::boot::now_ms())?;
        tracing::warn!(run = id, ?why, feeds = ?run.start.names, "test run ended: its feeds follow their sources again");
        Ok(run)
    }

    /// End every run whose deadline passed.
    fn end_due_runs(&self) {
        for run in self.runs.due(diorama_config::boot::now_ms()) {
            if let Err(e) = self.end_run(&run.start.id, EndWhy::Deadline) {
                tracing::warn!(run = %run.start.id, error = %e, "feed bridge: ending a test run at its deadline failed; will retry");
            }
        }
    }

    fn find(&self, name: &str) -> Result<&FeedRuntime> {
        self.feeds
            .iter()
            .find(|f| f.section.name == name)
            .ok_or_else(|| Error::FeedBridgeUnknown {
                feed: name.to_string(),
            })
    }
}

/// The feed's source round at the applied block `at`: read once per block
/// (the bridge passes on every applied block and on its timer; measured
/// 2026-12-13 on a local T at the head: the ten feeds' timer passes re-read
/// the same block's rounds about 120 times a minute).
async fn source_round(ctx: &Ctx, feed: &FeedRuntime, at: u64) -> Result<(Round, u128)> {
    let block = (at, ctx.plane.state.source_last_hash()?);
    let cached = *feed.source_read.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, round)) = cached.filter(|(seen, _)| *seen == block) {
        return Ok(round);
    }
    let round = read_round(&ctx.source_rpc, feed.section.source, Some(at)).await?;
    *feed.source_read.lock().unwrap_or_else(PoisonError::into_inner) = Some((block, round));
    Ok(round)
}

/// A scripted round's production events at the feed's target, shaped on
/// the source's latest update before the block T mirrors.
async fn emit_scripted(ctx: &Ctx, feed: &FeedRuntime, id: u128, round: Round) -> Result<()> {
    let at = ctx.plane.state.source_last_block()?.unwrap_or(0);
    events::emit_scripted(ctx, feed.section.target, at, (id, round.answer, round.updated_at)).await
}

/// T's head timestamp: the devnet's own clock, which a scripted round is
/// stamped and aged on.
async fn head_timestamp(ctx: &Ctx) -> Result<u64> {
    let head = ctx.target_rpc.block_number().await?;
    let (_, block) = ctx.target_rpc.head_and_block(head).await?;
    Ok(block.header.timestamp)
}
