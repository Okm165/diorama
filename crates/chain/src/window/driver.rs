//! The fork driver: V's lifecycle from boot to epoch to steady state.
//!
//! V is a fork-mode anvil of chain 999 answering its own wire id (the mirror rule's 900000999). The driver's jobs:
//!
//! - **boot asserts**: V answers, is the venue chain, and automine is off;
//! - **reset detection**: the mirror bundle's detector — V's chain-instance
//!   canary no longer matches the pin (a re-pin moved the base, an OOM restart
//!   lost the word) — checked on every pass; V's cursor hashes cannot tell
//!   (below the pin, heights resolve to the source's own blocks, ADR 0002);
//! - **the restart rule** ([`crate::window::restore`]): the same instance
//!   back from its own exit dump, behind the engine's records, is resumed
//!   where its follow stamp proves it is;
//! - **the epoch rule**: a fresh pin means the base moved (drop marks and
//!   values: a new epoch); the same pin means the recorded writes are still
//!   coherent (re-apply them and keep the marks);
//! - **probes-at-pin**: V vs the fork source at the pin, devnet-owned targets
//!   skipped and counted;
//! - **the steady-state scan**: every devnet tx's writes become shadowed
//!   (COW), so a hand-back can restore the source's truth and probes can skip
//!   what the devnet owns;
//! - **the source follow** ([`crate::window::follow`]): compose the window since the
//!   last composed source block and land the changed keys on V under the COW
//!   filter — the venue's counterpart of the mainnet applier's parent stream.
use crate::window::ctx::Ctx;
use crate::window::error::Result;
use crate::window::reset::{read_canary, write_canary};
use diorama_devnet::engine::Engine as _;
use diorama_devnet::metrics::Registry as _;
use diorama_devnet::probes::ProbeOutcome;
use diorama_devnet::scan;
use diorama_config::bundle::MinePolicy;
use diorama_devnet::spine::ResetSignal;
use diorama_devnet::state::{cursor_from, ChainCursor};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

/// Boot: wait for V, assert the chain, reconcile the registry, run the at-pin
/// probes. A boot fault is fatal (the bin exits): a driver over the wrong
/// chain or a broken registry must not serve. A transport fault is not such
/// a fault (see [`until_answered`]).
pub(crate) async fn boot(ctx: &Ctx) -> Result<()> {
    diorama_devnet::engine::boot_prefix(
        ctx,
        ctx.fork,
        diorama_devnet::engine::ChainIds {
            target: ctx.evm_chain_id,
            source: ctx.source_chain_id,
        },
        Duration::from_secs(ctx.engine.boot_timeout_secs),
        "the chain's source",
    )
    .await?;
    let pin = until_answered(ctx, "reconcile", || reconcile(ctx)).await?;
    until_answered(ctx, "at-pin probes", || probes_at_pin(ctx, pin)).await?;
    until_answered(ctx, "echo fronts", || install_echo_fronts(ctx)).await
}

/// One boot step, run until a node answers it. A transport fault (no answer:
/// V still warming its first cold reads through the fork source, measured
/// 26 Dec 16:08:31Z as a 30 s timeout) is asked again, once a second, until
/// the boot deadline (`boot_timeout_secs`, the same budget the wait for V
/// has); then the last fault is the boot error. Any answer the node gives,
/// a refusal included, returns at once: a wrong chain or a broken registry
/// stays fatal. Asking again is the reset path's own rule
/// ([`recover_from_reset`]): every step re-reads V before it writes, and its
/// writes are `set` cheatcodes.
///
/// Its log (LOG-TYPES: a repeat is a per-minute summary, never a line per
/// retry): one WARN at the first miss naming the step and the deadline, at
/// most one WARN a minute after it with the miss count and the time waited
/// ([`Misses`]), and one INFO when the step is answered, with the total.
async fn until_answered<T, F, Fut>(ctx: &Ctx, what: &'static str, step: F) -> Result<T>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let budget = Duration::from_secs(ctx.engine.boot_timeout_secs);
    let start = std::time::Instant::now();
    let mut misses = Misses::default();
    loop {
        match step().await {
            Err(e) if e.is_transport() && start.elapsed() < budget => {
                match misses.miss(start.elapsed()) {
                    Some(MissLine::First) => tracing::warn!(
                        step = what,
                        deadline_secs = budget.as_secs(),
                        error = %e,
                        "boot step got no answer; asking again once a second until the deadline"
                    ),
                    Some(MissLine::Summary { misses, waited_secs }) => tracing::warn!(
                        step = what,
                        misses,
                        waited_secs,
                        deadline_secs = budget.as_secs(),
                        error = %e,
                        "boot step still unanswered"
                    ),
                    None => {}
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            done => {
                if done.is_ok() && misses.count > 0 {
                    tracing::info!(
                        step = what,
                        misses = misses.count,
                        waited_ms = start.elapsed().as_millis() as u64,
                        "boot step answered"
                    );
                }
                return done;
            }
        }
    }
}

/// A boot step's misses, for its log: which miss earns a line.
#[derive(Debug, Default)]
struct Misses {
    count: u64,
    /// When the last line was logged, from the step's start.
    last_line: Option<Duration>,
}

/// The line a miss earns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MissLine {
    First,
    Summary { misses: u64, waited_secs: u64 },
}

impl Misses {
    /// How often a step still unanswered is summarized.
    const EVERY: Duration = Duration::from_secs(60);

    /// Count one miss `waited` after the step's start; the line it earns:
    /// the first miss, then one a minute after the last line. Pure.
    fn miss(&mut self, waited: Duration) -> Option<MissLine> {
        self.count += 1;
        match self.last_line {
            None => {
                self.last_line = Some(waited);
                Some(MissLine::First)
            }
            Some(last) if waited.saturating_sub(last) >= Self::EVERY => {
                self.last_line = Some(waited);
                Some(MissLine::Summary { misses: self.count, waited_secs: waited.as_secs() })
            }
            Some(_) => None,
        }
    }
}

/// Put the echo front (`diorama_devnet::echo`) at every oracle adapter the
/// follow mirrors, so the follow can emit the adapter's source events at the
/// adapter's address; reads keep running the adapter's own code. A one-time,
/// idempotent step on the existing chain: the code moves to its side address,
/// the storage stays. Both code words are marked devnet-owned: the adapter is
/// watched, and the follow would otherwise write its source code back over
/// the front (a re-fork restores both from the marks).
async fn install_echo_fronts(ctx: &Ctx) -> Result<()> {
    let adapters: std::collections::BTreeSet<alloy_primitives::Address> =
        ctx.engine.oracle_words.iter().map(|word| word.adapter).collect();
    for adapter in adapters {
        let (owned, now) =
            diorama_devnet::echo::install(&ctx.target_rpc, adapter, diorama_devnet::echo::SENDER).await?;
        {
            let mut shadow = ctx.plane.shadow.lock()?;
            for write in &owned {
                shadow.mark(write);
            }
        }
        ctx.plane.save_shadow()?;
        if now {
            tracing::info!(%adapter, "the echo front is installed at the oracle adapter");
        }
    }
    Ok(())
}

/// V's block production, its own cadence: the pool is drained on a tick
/// independent of the follow's window work. A slow window against the public
/// source must not delay an external tx (measured: a 143-block compose ran
/// 3m49s and the bridge's 30 s receipt window missed while its tx sat
/// pending) — T's producer is the applier's per-parent mine, V's is this
/// loop (the `MinePolicy` split).
pub(crate) async fn mine_loop(ctx: Arc<Ctx>) {
    let poll = ctx.engine.loops.poll();
    loop {
        if diorama_devnet::engine::halt_gate(&*ctx, poll).await {
            continue;
        }
        mine_pending_best_effort(&ctx).await;
        tokio::time::sleep(poll).await;
    }
}

/// How often V's next block is given the source's base fee: twice a block, so
/// every one-second block V mines takes it.
pub(crate) const BASE_FEE_EVERY: std::time::Duration = std::time::Duration::from_millis(500);

/// V's base fee is the source's: anvil prices each block by EIP-1559 from the
/// last one, so V's mostly empty blocks decayed it to anvil's 7 wei floor
/// while HyperEVM's head pays about 0.1 gwei (100.9 to 102.7 Mwei, measured
/// 2026-12-09). Every [`BASE_FEE_EVERY`] the next block is given the source
/// head's base fee as the follow last read it ([`next_base_fee`]); a block
/// mined between two settings decays it by at most one step (12.5 %).
pub(crate) async fn base_fee_loop(ctx: Arc<Ctx>) {
    let mut failing = false;
    loop {
        tokio::time::sleep(BASE_FEE_EVERY).await;
        let Some(fee) = next_base_fee(ctx.source_base_fee.load(std::sync::atomic::Ordering::Relaxed)) else {
            continue;
        };
        match ctx.target_rpc.anvil_set_next_block_base_fee(fee).await {
            Ok(()) if failing => {
                failing = false;
                tracing::info!(base_fee = fee, "V's base fee follows the source again");
            }
            Ok(()) => {}
            Err(e) if !failing => {
                failing = true;
                tracing::warn!(base_fee = fee, error = %e, "V's base fee could not be set; its blocks decay toward anvil's floor until it can");
            }
            Err(_) => {}
        }
    }
}

/// The base fee V's next block is given: the source head's, once read.
pub(crate) fn next_base_fee(source: u64) -> Option<u64> {
    (source > 0).then_some(source)
}

/// The steady-state loop (boot has already run) — the venue's counterpart
/// of the applier's `apply_loop`.
pub(crate) async fn follow_loop(ctx: Arc<Ctx>) {
    let poll = ctx.engine.loops.poll();
    let status_interval = ctx.engine.loops.status_log_interval_ms;
    let mut last_status = 0u64;
    let via = diorama_devnet::engine::source_set(&ctx.source_rpc.urls());
    // The pass's own backoff: a failed pass — the public source throttling,
    // a transient transport fault — doubles the pause up to the endpoint
    // policy's own cooldown cap, and a pass that serves resets it. The fixed
    // cadence alone hammered a throttled endpoint (measured live: a burst
    // tripped the public RPC's limiter and the retry loop kept it hot). The
    // bounds are the deployment's `[endpoint_defaults]`, not a second copy.
    let policy = ctx.source_rpc.pool().policy();
    let mut backoff = diorama_anvil::Backoff::new(policy.cooldown_base(), policy.cooldown_max());
    loop {
        // The follow's heartbeat (the configured cadence, the same shape on
        // both mirrors): the steady DEBUG line only speaks for an idle chain,
        // and the live source is never at the followed height.
        diorama_devnet::engine::FollowStatus {
            via: &via,
            source_head: ctx
                .follow_metrics
                .source_head
                .load(std::sync::atomic::Ordering::Relaxed),
            followed: ctx
                .follow_metrics
                .source_followed
                .load(std::sync::atomic::Ordering::Relaxed),
            applied: ctx
                .follow_metrics
                .follow_windows_total
                .load(std::sync::atomic::Ordering::Relaxed),
            guard: diorama_devnet::engine::GapGuard::catching_up(
                ctx.plane
                    .gap_paused
                    .load(std::sync::atomic::Ordering::Relaxed),
            ),
        }
        .log_if_due(ctx.mirror.label(), &mut last_status, status_interval);
        if diorama_devnet::engine::halt_gate(&*ctx, poll).await {
            continue;
        }
        let (progress, more) = pass_progress(&ctx).await;
        backoff.record(progress);
        // A pass that served sleeps the plain cadence; a failed one sleeps the
        // grown delay; a bounded catch-up window with more blocks to follow
        // yields at once instead of waiting the idle cadence between windows.
        let pause = pause_after(progress, more, poll, backoff.delay());
        if pause.is_zero() {
            tokio::task::yield_now().await;
        } else {
            tokio::time::sleep(pause).await;
        }
    }
}

/// How long the venue follow sleeps after a pass: no sleep when a bounded window left more
/// of the source to catch up on; otherwise the configured cadence, or the grown backoff after
/// a stall. Pure.
fn pause_after(
    progress: diorama_anvil::Progress,
    more: bool,
    poll: Duration,
    stalled: Duration,
) -> Duration {
    if more {
        if let diorama_anvil::Progress::Progressed = progress {
            return Duration::ZERO;
        }
    }
    match progress {
        diorama_anvil::Progress::Progressed => poll,
        diorama_anvil::Progress::Stalled => poll.max(stalled),
    }
}

/// One pass's progress and whether another bounded window is already pending, with the
/// source-lag wait split from a real failure.
async fn pass_progress(ctx: &Ctx) -> (diorama_anvil::Progress, bool) {
    match pass(ctx).await {
        Ok(Pass::Steady { more }) => (diorama_anvil::Progress::Progressed, more),
        Ok(Pass::Reset) => {
            recover_from_reset(ctx).await;
            (diorama_anvil::Progress::Progressed, false)
        }
        Err(e) if crate::window::follow::is_source_lag(&e) => {
            tracing::debug!(error = %e, "venue driver waiting for the source head");
            (diorama_anvil::Progress::Stalled, false)
        }
        Err(e) => {
            tracing::warn!(error = %e, "venue driver pass failed; will retry");
            (diorama_anvil::Progress::Stalled, false)
        }
    }
}

/// A reset under the driver: re-assert the chain's identity, run the epoch
/// rule, and re-run the at-pin probes. Failures are logged, not fatal — the
/// next pass retries (the canary keeps reading "moved" until the reconcile
/// succeeds).
async fn recover_from_reset(ctx: &Ctx) {
    tracing::warn!("V was reset under the driver - reconciling (epoch rule)");
    if let Err(e) = diorama_devnet::engine::assert_chain(
        ctx,
        ctx.fork,
        ctx.evm_chain_id,
        Duration::from_secs(ctx.engine.boot_timeout_secs),
    )
    .await
    {
        tracing::warn!(error = %e, "venue chain assert failed after a reset");
    }
    match reconcile(ctx).await {
        Ok(pin) => {
            if let Err(e) = probes_at_pin(ctx, pin).await {
                tracing::warn!(error = %e, "at-pin probes failed after a reset");
            }
        }
        Err(e) => tracing::warn!(error = %e, "reconcile failed; will retry"),
    }
}

/// One steady-state pass. Returns [`Pass::Reset`] when V's chain-instance
/// canary no longer matches the pin (the epoch rule must run).
enum Pass {
    Steady { more: bool },
    Reset,
}

async fn pass(ctx: &Ctx) -> Result<Pass> {
    let head = ctx.target_rpc.block_number().await?;
    ctx.follow_metrics.set(&ctx.follow_metrics.head, head);

    // Reset detection: the bundle's detector (the pin canary — see
    // `crate::window::reset`): anything but Steady runs the epoch rule.
    if !matches!(
        ctx.mirror.reset().detect(&ctx.target_rpc).await?,
        ResetSignal::Steady
    ) {
        return Ok(Pass::Reset);
    }
    // The same instance, but is it where the engine left it? A V back from
    // its own exit dump is re-anchored at what it carries before anything
    // reads the cursors (`crate::window::restore`).
    crate::window::restore::check(ctx, head).await?;

    let cursor = ctx.plane.state.cursor()?;
    record_cursor_metrics(&ctx.follow_metrics, cursor.as_ref(), head);
    scan_and_advance(ctx, cursor.as_ref(), head).await?;
    // The read precompiles are `anvil_setCode` installs: the tx scanner cannot
    // see them, so capture their code once installed and let a same-pin re-fork
    // restore them with their storage.
    match ctx.plane.capture_fixtures_if_due(&ctx.target_rpc, 60).await {
        Ok(0) => {}
        Ok(captured) => {
            tracing::info!(
                captured,
                "fixture runtime code captured for re-fork restore"
            );
            ctx.plane.save_shadow()?;
        }
        Err(e) => tracing::warn!(error = %e, "fixture code capture failed; will retry"),
    }

    // Follow the source: compose the window since the last composed source
    // block and land the changed keys on V (COW). After the scan, so the
    // devnet's own writes are marked before the filter reads them. The
    // driver reads whether more bounded windows remain for catch-up.
    let more = crate::window::follow::step(ctx).await?.is_some_and(|stats| stats.more);

    let reapply = *ctx.plane.reapply_from.lock()?;
    if let Some(range) = ctx.plane.clear_reapply_from(head, reapply)? {
        tracing::info!(block = head, until = range.upto, "rewound range passed");
    }
    Ok(Pass::Steady { more })
}

/// V's block production (T's is the applier's), best-effort: the pool is
/// mined once per pass, so the bridge's boot txs and relay mints land without
/// waiting for a harness mine; an idle chain stays static. A fault is a warn —
/// the next pass retries.
async fn mine_pending_best_effort(ctx: &Ctx) {
    if let Err(e) = mine_pending(ctx).await {
        tracing::warn!(error = %e, "pending-tx mine failed; the next pass retries");
    }
}

/// The cursor's gauges: the cursor height and the pin-age reading (blocks
/// since the epoch's first).
fn record_cursor_metrics(
    metrics: &crate::window::metrics::WindowMetrics,
    cursor: Option<&ChainCursor>,
    head: u64,
) {
    let Some(c) = cursor else { return };
    metrics.set(&metrics.cursor, c.block);
    metrics.set(
        &metrics.pin_age_blocks,
        head.saturating_sub(c.first_block) + 1,
    );
}

/// Scan V's own blocks since `cursor` and persist the walk: the shadow
/// registry, the journal prune and the cursor advance land together (a crash
/// mid-way re-scans; the scan is idempotent). The watermark starts from the
/// persisted cursor, so blocks the devnet mined while the driver was down
/// are scanned too, and it never reaches at or below the fork pin (the
/// bridge anchors the same way): those blocks are the source's, their txs
/// are not in this chain, and tracing one fails — anvil answers an unknown
/// tx with `-32601 Method not found` (measured), which would stall the
/// watermark below the pin and livelock the driver after a rewind or a
/// re-pin.
async fn scan_and_advance(ctx: &Ctx, cursor: Option<&ChainCursor>, head: u64) -> Result<()> {
    let first = cursor.map(|c| c.block).unwrap_or(head);
    let walk = scan::scan_to(
        &ctx.plane,
        &ctx.target_rpc,
        diorama_devnet::pin::resolved_pin(&ctx.pin).unwrap_or(0),
        head,
        first,
    )
    .await?;
    if walk.walked == 0 {
        return Ok(());
    }
    ctx.record_scan(&walk);
    ctx.plane.save_shadow()?;
    // Ring the journal like the applier does on T: the rewind window is the
    // same 1024 blocks on both mirrors (files older than head - keep are
    // pruned; the venue's journal holds its own writes — the deal).
    ctx.plane.journal.prune(head);
    let block = ctx
        .target_rpc
        .block_by_number(head, diorama_anvil::Txs::Hashes)
        .await?;
    diorama_devnet::state::advance_cursor(&ctx.plane.state, &block, head)?;
    ctx.follow_metrics.set(&ctx.follow_metrics.cursor, head);
    Ok(())
}

/// V's block production: T's producer is the applier (one block per applied
/// parent block), while V's source windows land as cheatcode writes (no block
/// per window) — so the engine mines a non-empty pool,
/// once per pass. Without it the bridge's boot txs (the attester install, the
/// wrapper deploy) and its relay mints sit in the pool forever on a chain
/// nobody else mines (measured: `attester installation failed: … was not
/// mined within 120s`); with it an idle chain stays static and the harness's
/// own explicit mines are just extra (empty) blocks.
async fn mine_pending(ctx: &Ctx) -> Result<()> {
    if ctx.mirror.policies().mine != MinePolicy::PoolDrain {
        return Ok(());
    }
    let diorama_anvil::Mined::Block { pending } = ctx.target_rpc.mine_pending().await? else {
        return Ok(());
    };
    ctx.follow_metrics.inc(&ctx.follow_metrics.mined_blocks_total);
    tracing::info!(pending = %pending, "mined V's pending transactions");
    Ok(())
}

/// Reconcile the registry with V's base: check the chain-instance canary, run
/// the epoch rule when the instance changed, and anchor the cursor. Returns
/// the fork pin.
async fn reconcile(ctx: &Ctx) -> Result<Option<u64>> {
    let pin = pin_read(ctx).await?;

    // The canary tells whether this is still the chain instance the registry
    // was built against (see CANARY_ADDRESS): present and equal to the pin
    // means steady, nothing to reconcile.
    if read_canary(&ctx.target_rpc).await? == pin {
        return Ok(pin);
    }
    // The witness comes first (the cause, then the effect), through the same
    // mapping the mainnet's detector path uses. A fresh state dir is not a
    // transition: there is no instance the registry recorded, so the boot is
    // an anchor and stays silent — the mainnet's boot anchor behaves the
    // same way (the epoch rule's fresh case is the negation of `holds_state`).
    if diorama_devnet::epoch::holds_state(&ctx.plane)? {
        let signal = ResetSignal::PinMismatch {
            expected: ctx.plane.state.epoch_pin()?,
            found: pin,
        };
        diorama_devnet::spine::witness_for(signal);
    }
    run_epoch_rule(ctx, pin).await?;
    anchor_cursor(ctx, pin).await?;
    Ok(pin)
}

/// The pin read, its gauge, and the unshadow anchor. Fail-closed on the read:
/// without it the epoch decision would default to "same pin" and re-apply
/// writes across a pin change.
async fn pin_read(ctx: &Ctx) -> Result<Option<u64>> {
    let pin = ctx.target_rpc.fork_block().await?;
    ctx.follow_metrics
        .set(&ctx.follow_metrics.fork_pin, pin.unwrap_or(0));
    if let Some(p) = pin {
        // The unshadow source's anchor: V's base state is the source's state
        // at the pin.
        ctx.pin.store(p, Ordering::Relaxed);
    }
    Ok(pin)
}

/// The epoch rule (shared with the mainnet engine, `diorama-devnet::epoch`):
/// a fresh pin drops marks and values, the same pin re-applies the recorded
/// writes; the journal goes either way. The transition's logs are the shared
/// module's; the counters are V's (epoch transitions, not resets found).
async fn run_epoch_rule(ctx: &Ctx, pin: Option<u64>) -> Result<()> {
    match ctx.epoch_rule(pin).await? {
        diorama_devnet::epoch::Epoch::Steady => {}
        diorama_devnet::epoch::Epoch::Cleared => {
            ctx.follow_metrics.inc(&ctx.follow_metrics.epochs_total);
        }
        diorama_devnet::epoch::Epoch::Restored { restored } => {
            ctx.follow_metrics.inc(&ctx.follow_metrics.epochs_total);
            ctx.follow_metrics
                .add(&ctx.follow_metrics.restore_writes_total, restored as u64);
        }
    }
    Ok(())
}

/// The registry now reflects V's base: anchor the cursor at the pin (V's
/// state *is* the source's state at the pin), and let the steady-state scan
/// advance it as the devnet mines. The canary is stamped last — it witnesses
/// the base the registry was just rebuilt against.
async fn anchor_cursor(ctx: &Ctx, pin: Option<u64>) -> Result<()> {
    let watermark = if let Some(p) = pin {
        let block = ctx
            .target_rpc
            .block_by_number(p, diorama_anvil::Txs::Hashes)
            .await?;
        // Not the shared advance step: a new epoch's `first_block` *is* the
        // pin (the shared step keeps the current cursor's first block).
        ctx.plane.state.set_cursor(cursor_from(&block, p))?;
        // The follow cursor starts at the pin: V's state *is* the source's
        // state at the pin, so the next window composes pin+1 onward. The
        // hash is the source's own block hash (the continuity check compares
        // it to the next block's parent).
        let source_block = ctx
            .source_rpc
            .block_by_number(p, diorama_anvil::Txs::Hashes)
            .await?;
        ctx.plane
            .state
            .set_source_last(p, source_block.header.hash, source_block.header.timestamp)?;
        // And so does the follow's read floor: nothing on V was read from
        // the source above the pin (an earlier epoch's reads are gone with
        // its base).
        ctx.plane.state.set_source_state_block(p)?;
        p
    } else {
        tracing::warn!("anvil-v has no fork pin: epoch decisions are pin-based and cannot run");
        ctx.target_rpc.block_number().await?
    };
    ctx.plane
        .shadow_scanned_upto
        .store(watermark, Ordering::Relaxed);
    ctx.plane.save_state()?;
    if let Some(p) = pin {
        // V carries the follow's start before it carries the canary: an
        // instance that reads as reconciled always has its stamp.
        crate::window::restore::stamp(ctx, p).await?;
        write_canary(&ctx.target_rpc, p).await?;
    }
    Ok(())
}

/// Run the at-pin probes now (the admin route's entry: boot and re-pin run
/// them automatically; this is the on-demand trigger, e.g. after a hand-back).
pub(crate) async fn probes_now(ctx: &Ctx) -> Result<ProbeOutcome> {
    let pin = ctx.target_rpc.fork_block().await?;
    probes_at_pin(ctx, pin).await
}

/// Run the at-pin probes: V vs the fork source at the pin, devnet-owned
/// targets skipped and counted (COW means that state is the devnet's).
///
/// The public source serves its *latest* state for `eth_call` (measured: V's
/// fork at block N differs from the source's answer at N, while V's state IS
/// the source's state at N — the block parameter is ignored, or the retention
/// window is shorter than a re-pin interval). The comparison is therefore only
/// meaningful while the pin *is* the source's head — i.e. right after a
/// `latest` pin (boot, re-pin). An older pin is skipped and counted, never
/// alarmed: the source cannot serve it, and a mismatch would be a lie.
///
/// The run's outcome is returned (the cumulative counters are updated here —
/// an at-pin run is the only probe source on the venue side). The route
/// reports the run; `/metrics` carries the totals.
pub(crate) async fn probes_at_pin(ctx: &Ctx, pin: Option<u64>) -> Result<ProbeOutcome> {
    let skipped_all = || ProbeOutcome::skipped(ctx.engine.verifier.probes.len());
    let Some(pin) = pin else {
        tracing::warn!("at-pin probes skipped: V has no fork pin");
        return Ok(skipped_all());
    };
    let source_head = ctx.source_rpc.block_number().await?;
    if pin != source_head {
        ctx.follow_metrics.add(
            &ctx.follow_metrics.probe_skipped,
            ctx.engine.verifier.probes.len() as u64,
        );
        tracing::info!(
            pin,
            source_head,
            skipped = ctx.engine.verifier.probes.len(),
            "at-pin probes skipped: the source serves its latest state (measured); the pin is not the source head"
        );
        return Ok(skipped_all());
    }
    let probes = diorama_devnet::probes::run_at(ctx, pin).await?;
    let out = count_probes(ctx, probes, pin, source_head).await?;
    diorama_devnet::probes::report(pin, &out);
    Ok(out)
}

/// Fold one run's outcome into the counters and report it. A run that raced a
/// source advance (the chain moved mid-run, so the source's state belongs to a
/// later block than the pin) is counted skipped — a race, not a divergence.
async fn count_probes(
    ctx: &Ctx,
    probes: ProbeOutcome,
    pin: u64,
    source_head: u64,
) -> Result<ProbeOutcome> {
    if probes.failed > 0 {
        let head_now = ctx.source_rpc.block_number().await?;
        if head_now != source_head {
            ctx.follow_metrics
                .add(&ctx.follow_metrics.probe_ok, probes.ok as u64);
            ctx.follow_metrics.add(
                &ctx.follow_metrics.probe_skipped,
                (probes.failed + probes.skipped) as u64,
            );
            tracing::info!(
                pin,
                source_head,
                head_now,
                "at-pin probes raced a source advance; the run is counted skipped"
            );
            return Ok(ProbeOutcome {
                ok: probes.ok,
                skipped: probes.failed + probes.skipped,
                ..Default::default()
            });
        }
    }
    ctx.follow_metrics
        .add(&ctx.follow_metrics.probe_ok, probes.ok as u64);
    ctx.follow_metrics
        .add(&ctx.follow_metrics.probe_failed, probes.failed as u64);
    ctx.follow_metrics
        .add(&ctx.follow_metrics.probe_skipped, probes.skipped as u64);
    ctx.follow_metrics
        .set(&ctx.follow_metrics.probe_last_failed, probes.failed as u64);
    tracing::info!(
        pin,
        ok = probes.ok,
        failed = probes.failed,
        skipped = probes.skipped,
        "at-pin probes complete"
    );
    Ok(probes)
}

#[cfg(test)]
mod tests {
    use crate::fake_node::{word, Chain, FakeNode};
    use crate::window::ctx::Ctx;
    use crate::window::reset::{read_canary, read_stamp, Stamp};
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    /// D25. Law: a reconciled V carries the follow's start. The anchor at
    /// the pin sets the scan cursor, the follow cursor and the watermark to
    /// the pin and leaves V with both words: the stamp of the pin (nothing
    /// above it has landed, nothing above it was scanned) and the canary, so
    /// an instance that reads as reconciled is never unstamped.
    #[tokio::test]
    async fn the_anchor_at_the_pin_stamps_v_with_the_follows_start() {
        const PIN: u64 = 41_000_000;
        let source = FakeNode::start(Chain::of(0x50, PIN..=PIN + 50, |n| word(0xaa, n))).await;
        let mut chain = Chain::of(0x70, PIN..=PIN, |n| word(0xbb, n));
        chain.pin = Some(PIN);
        let fork = FakeNode::start(chain).await;
        let (ctx, _) = Ctx::for_law("anchor", &source.url, &fork.url);

        super::anchor_cursor(&ctx, Some(PIN)).await.unwrap();
        assert_eq!(read_stamp(&fork.rpc()).await.unwrap(), Some(Stamp { followed: PIN, scanned: PIN }));
        assert_eq!(read_canary(&fork.rpc()).await.unwrap(), Some(PIN));
        assert_eq!((ctx.plane.state.source_last_block().unwrap(), ctx.plane.shadow_scanned_upto.load(Ordering::Relaxed)), (Some(PIN), PIN));
    }

    /// Law: a boot step V does not answer in time is asked again, not fatal.
    /// Measured 26 Dec 16:08:31-16:09:01Z: the venue engine's first canary
    /// read of a still-warming anvil-v timed out (30 s) and the engine
    /// exited; three restarts before it served. Here the first canary read
    /// stalls past a 1 s client timeout; the reconcile completes on a
    /// second ask and V carries the canary.
    #[tokio::test]
    async fn a_boot_step_v_does_not_answer_in_time_is_asked_again() {
        const PIN: u64 = 41_000_000;
        let source = FakeNode::start(Chain::of(0x50, PIN..=PIN + 50, |n| word(0xaa, n))).await;
        let mut chain = Chain::of(0x70, PIN..=PIN, |n| word(0xbb, n));
        chain.pin = Some(PIN);
        chain.stall_once = Some("eth_getStorageAt");
        let fork = FakeNode::start(chain).await;
        let (ctx, _) = Ctx::for_law_timed("boot-retry", &source.url, &fork.url, Some(1));

        let logs = Captured::default();
        let subscriber = tracing_subscriber::fmt().with_writer(logs.clone()).with_ansi(false).finish();
        let pin = {
            let _guard = tracing::subscriber::set_default(subscriber);
            super::until_answered(&ctx, "reconcile", || super::reconcile(&ctx)).await.unwrap()
        };
        assert_eq!(pin, Some(PIN));
        assert_eq!(read_canary(&fork.rpc()).await.unwrap(), Some(PIN));
        // Its log: under a minute waited, the first miss and the answer only.
        let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = text.lines().filter(|line| line.contains("boot step")).collect();
        assert_eq!(lines.len(), 2, "one WARN at the first miss, one INFO at the answer: {text}");
        assert!(lines[0].contains("WARN") && lines[0].contains("step=\"reconcile\"") && lines[0].contains("deadline_secs=1200"), "{}", lines[0]);
        assert!(lines[1].contains("INFO") && lines[1].contains("boot step answered") && lines[1].contains("misses=1"), "{}", lines[1]);
    }

    /// Law (LOG-TYPES): a step unanswered for the whole 1200 s window, asked
    /// once a second (misses at 0..=1199 s), logs the first miss and one line
    /// per full minute waited after it (1 + 19 = 20), never a line per miss
    /// (1200); each summary carries the miss count and the wait.
    #[test]
    fn a_step_unanswered_for_the_window_logs_once_a_minute() {
        let mut misses = super::Misses::default();
        let lines: Vec<super::MissLine> = (0..1200u64)
            .filter_map(|s| misses.miss(Duration::from_secs(s)))
            .collect();
        assert_eq!(lines.len(), 1 + 1199 / 60, "{lines:?}");
        assert_eq!(lines[0], super::MissLine::First);
        assert_eq!(lines[1], super::MissLine::Summary { misses: 61, waited_secs: 60 });
        assert_eq!(*lines.last().unwrap(), super::MissLine::Summary { misses: 1141, waited_secs: 1140 });
        assert_eq!(misses.count, 1200);
    }

    /// The log lines a test's subscriber wrote.
    #[derive(Clone, Default)]
    struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
        type Writer = Self;
        fn make_writer(&'a self) -> Self {
            self.clone()
        }
    }

    /// Law: a boot step the node REFUSES stays fatal and is asked once: only
    /// a fault (no answer) is asked again, never the node's own answer.
    #[tokio::test]
    async fn a_boot_step_the_node_refuses_stays_fatal() {
        const PIN: u64 = 41_000_000;
        let source = FakeNode::start(Chain::of(0x50, PIN..=PIN + 50, |n| word(0xaa, n))).await;
        let mut chain = Chain::of(0x70, PIN..=PIN, |n| word(0xbb, n));
        chain.pin = Some(PIN);
        chain.refused = Some("eth_getStorageAt");
        let fork = FakeNode::start(chain).await;
        let (ctx, _) = Ctx::for_law_timed("boot-refused", &source.url, &fork.url, Some(1));

        let r = tokio::time::timeout(Duration::from_secs(10), super::until_answered(&ctx, "reconcile", || super::reconcile(&ctx))).await;
        assert!(matches!(r, Ok(Err(_))), "a refusal must be fatal at once: {:?}", r.map(|x| x.map(|_| ())));
        assert_eq!(fork.count("eth_getStorageAt"), 1);
    }

    /// Law: V's next block takes the source head's base fee once one was
    /// read, never anvil's own decayed figure, and nothing before a read.
    #[test]
    fn the_next_block_takes_the_sources_base_fee() {
        assert_eq!(super::next_base_fee(101_000_000), Some(101_000_000));
        assert_eq!(super::next_base_fee(0), None);
    }

    /// Law: a bounded catch-up window with more blocks pending sleeps not at all, so the
    /// source's advance does not idle behind the steady cadence between windows; a caught-up
    /// pass sleeps the configured cadence, and a stall sleeps the longer backoff. Mutation:
    /// sleeping `poll` after every pass serialises catch-up at one idle interval per window.
    #[test]
    fn a_pending_catch_up_window_does_not_sleep_the_idle_cadence() {
        let (poll, stalled) = (Duration::from_secs(8), Duration::from_secs(30));
        let progressed = diorama_anvil::Progress::Progressed;
        let stopped = diorama_anvil::Progress::Stalled;
        assert_eq!(super::pause_after(progressed, true, poll, stalled), Duration::ZERO);
        assert_eq!(super::pause_after(progressed, false, poll, stalled), poll);
        assert_eq!(super::pause_after(stopped, false, poll, stalled), stalled);
        assert_eq!(super::pause_after(stopped, true, poll, stalled), stalled, "a stall waits out its backoff");
    }
}
