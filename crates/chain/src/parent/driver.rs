//! The applier driver: T's lifecycle from boot to the steady state.
//!
//! T is a fork-mode anvil forking chain 1 and answering its own wire id
//! (its `[chains]` row's `evm_chain_id`, the mirror rule's 900000001). The driver's jobs: the boot asserts
//! (wait, the chain identity, the epoch anchor, the capability audit), the
//! devnet applier loop (one T block per applied parent block), the shadow
//! scanner, the source-sync supervisor, and the on-demand probe run. The
//! cursor/rebase/gap/reorg rules live here; the epoch rule itself is shared
//! (`diorama_devnet::epoch`).
//!
//! **A T whose cursor does not hold is one of two chains, and they resume
//! differently.** A *wiped or re-pinned* T is the fork pin's state again:
//! the applier replays from the pin ([`rebase`]). A T that *restarted from
//! its own exit dump* (the memory watch's planned stop, a rollout) kept its
//! history, and only its last blocks are gone: anvil keeps serving while it
//! writes the dump, so the engine can mine past the dumped head and its
//! cursor then names a block the restored chain never had. That T is not at
//! its pin, and replaying from the pin is the wrong recovery for it: the
//! replay is as long as the epoch is old, and past the source's state window
//! the gap guard holds it for ever (measured 2026-12-13: a restart 24,636
//! blocks above the pin paused T for eight hours, with a new epoch as the
//! only way out). Such a T proves where it is ([`proven_slot`]) and the
//! applier resumes there ([`restored`]).
use crate::parent::apply::step;
use crate::parent::ctx::Ctx;
use crate::parent::error::Result;
use crate::parent::source_sync;
use diorama_anvil::Rpc;
use diorama_devnet::engine::Engine as _;
use diorama_devnet::metrics::Registry as _;
use diorama_devnet::spine::ResetSignal;
use diorama_devnet::state::{self, ChainCursor};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

/// A start from the pin as the applier announced it: the block it starts at
/// and T's head. A later pass that finds the same pair is the same start
/// still waiting
/// (the gap guard holds it, or the source has nothing yet): it repeats
/// neither the search for a slot T can prove nor the announcement. A start
/// that repeats with nothing changed is a state, not an event (measured
/// 2026-12-13: the same "starting chain at block" line once a second for
/// eight hours).
pub(crate) type RebasedAt = (u64, u64);

/// What is known of a T whose cursor does not hold: its fork pin, its head,
/// and the last parent block the engine recorded as applied (`None` before
/// the first, or after a reorg cleared it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Restart {
    pub pin: u64,
    pub head: u64,
    pub last: Option<u64>,
}

/// Boot: wait for T, assert the chain, anchor the epoch pin, audit the
/// declared capabilities. A boot fault is fatal (the bin exits): an applier
/// over the wrong chain or an unanchored epoch must not serve.
pub(crate) async fn boot(ctx: &Ctx) -> Result<()> {
    // The shared prefix (the same call the venue's boot reads): the chain
    // assert, then the capability audit — read-only, so the epoch anchor
    // below is still the first *write*.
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
    // The epoch pin is anchored before any writes exist (a fresh registry's
    // epoch *is* the current fork base; without the record a later same-pin
    // restart would be an unprovable epoch and the rule would have to fail
    // closed, dropping the devnet's writes).
    let t_pin = ctx.target_rpc.fork_block().await?;
    diorama_devnet::epoch::anchor(&ctx.plane, t_pin)?;
    Ok(())
}

/// The pass's next move: the parent block to apply, idle at the follow head
/// (its timestamp, seconds: the next block's due time follows from it), or
/// idle for another reason (logged at its own site: gap-paused, or the head
/// read failing).
enum Next {
    Apply(u64),
    AtHead { head_ts: u64 },
    Idle,
}

/// How long an idle pass at the follow head sleeps: until the source's next
/// block is due (the head's timestamp plus the block time), never less than
/// the loop's cadence and never more than one block time; a block that is
/// late (a missed slot) is polled at the loop's cadence. With no block time
/// configured, the loop's cadence. Measured 2026-12-13 on the running T:
/// 54.7 head polls a minute against 5 Ethereum blocks a minute. Pure.
fn pace(poll: Duration, block_time_ms: Option<u64>, head_ts_secs: u64, now_ms: u64) -> Duration {
    let Some(block_ms) = block_time_ms else {
        return poll;
    };
    let due_ms = head_ts_secs.saturating_mul(1_000).saturating_add(block_ms);
    let wait = Duration::from_millis(due_ms.saturating_sub(now_ms));
    wait.clamp(poll, Duration::from_millis(block_ms).max(poll))
}

/// The next parent block to apply, or `None`. Applies the cursor, rebase,
/// gap, and reorg rules.
async fn next_block(ctx: &Ctx) -> Result<Next> {
    let Some((follow, head_ts)) = ctx.follow_head_block().await? else {
        tracing::debug!("follow head unavailable");
        return Ok(Next::Idle);
    };
    ctx.follow_metrics
        .set(&ctx.follow_metrics.source_follow_head, follow);
    observe_source_head(ctx, follow).await;
    // Schedule a small margin behind the head: the applier mines one T block
    // per applied parent block, so the follow head *is* the devnet's cadence.
    let follow = follow.saturating_sub(ctx.chain.follow_margin_blocks);

    let head = ctx.target_rpc.block_number().await?;
    ctx.follow_metrics.set(&ctx.follow_metrics.head, head);
    // The cursor's gauges, refreshed per pass like the venue's
    // (`record_cursor_metrics`): the apply path sets them too, but a paused
    // applier (gap) would otherwise leave `diorama_cursor_block` at 0 across a
    // restart and the computed `diorama_lag_blocks` would read the whole
    // follow head (measured: 26,264,761 after a restart with the applier
    // paused, with the source's real lag ~3k).
    record_cursor_metrics(
        &ctx.follow_metrics,
        ctx.plane.state.cursor()?.as_ref(),
        head,
    );
    if let Ok(Some(fork)) = ctx.target_rpc.fork_block().await {
        ctx.plane.metrics.set(
            &ctx.follow_metrics.t_fork_age_blocks,
            head.saturating_sub(fork),
        );
    }

    let cursor = validate_cursor(ctx, head).await?;
    let (start, start_kind) = resume_point(&ctx.target_rpc, cursor.as_ref(), head).await?;
    note_start(ctx, start_kind, (head, follow, start)).await?;
    if start > follow {
        tracing::debug!(head, follow, start, "chain is at the follow head");
        return Ok(Next::AtHead { head_ts });
    }
    let gap = follow.saturating_sub(start);
    if !gap_within_limit(gap, ctx.mirror.policies().gap, start_kind) {
        // One record per pause (the venue's guard fires on the same edge).
        if ctx.plane.gap_pause_started() {
            tracing::error!(
                gap,
                start = ?start_kind,
                "sync gap too large - paused; the cursor is further behind the source than the engine may replay, and only a fresh epoch brings it back: make epoch T_PIN=<a finalized source block>"
            );
        }
        return Ok(Next::Idle);
    }
    if ctx.plane.gap_pause_cleared() {
        tracing::info!(gap, "sync gap cleared; the applier resumes");
    }
    reorg_continuity(ctx, start).await?;
    Ok(Next::Apply(start))
}

/// The source-head gauge. Following `latest`, the follow head just read is
/// the source head: no second read. Otherwise a metrics-only read: a source
/// blip must not fail the poll, and a failed read leaves the gauge at its
/// last observation (writing 0 would claim the source's head fell to
/// genesis).
async fn observe_source_head(ctx: &Ctx, follow_head: u64) {
    if ctx.follow_tag() == "latest" {
        ctx.follow_metrics.set(&ctx.follow_metrics.source_head, follow_head);
        ctx.plane.source_head.store(follow_head, std::sync::atomic::Ordering::Relaxed);
        return;
    }
    if let Ok(source_head) = ctx.source_rpc.block_number().await {
        ctx.follow_metrics
            .set(&ctx.follow_metrics.source_head, source_head);
        ctx.plane.source_head.store(source_head, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The cursor's gauges: the cursor height and the pin-age reading (blocks
/// since the epoch's first). Per pass, so a paused applier still reports the
/// real cursor; the venue's `record_cursor_metrics` is the same shape.
fn record_cursor_metrics(
    metrics: &crate::parent::metrics::ParentMetrics,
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

/// Validate the cursor against T; a mismatch is a reset: the epoch rule
/// reconciles, and the cursor is re-anchored where T proves it is (a restart
/// from its own dump) or rebased (a re-pin, a wiped state). Returns the
/// cursor the pass runs from, `None` after a rebase.
///
/// With no cursor there is nothing to invalidate, but a T above its pin may
/// still prove a slot: a cursor an earlier rebase dropped (the state this
/// rule's absence left behind) is re-anchored the same way.
async fn validate_cursor(ctx: &Ctx, head: u64) -> Result<Option<ChainCursor>> {
    let Some(c) = ctx.plane.state.cursor()? else {
        return restored(ctx, head).await;
    };
    match ctx.mirror.reset().detect(&ctx.target_rpc).await? {
        ResetSignal::Steady => Ok(Some(c)),
        signal => on_reset(ctx, head, signal).await,
    }
}

/// A witnessed reset: say what was seen, publish the witness, then resume
/// where T proves it is, or rebase. All three witnesses converge here (the
/// detector's answer decides the fact). Whichever chain T now is, the blocks
/// above its head are gone: the shadow scan's watermark falls to the head,
/// so what is mined at those heights again is scanned again (left above, the
/// devnet's writes in the re-mined blocks were never marked and the next
/// parent diff could overwrite them).
async fn on_reset(ctx: &Ctx, head: u64, signal: ResetSignal) -> Result<Option<ChainCursor>> {
    if matches!(
        ctx.plane.witness_reset(ctx.mirror.label(), signal),
        diorama_devnet::plane::Witnessed::Steady
    ) {
        return Ok(None);
    }
    ctx.plane.shadow_scanned_upto.fetch_min(head, Ordering::Relaxed);
    if let Some(cursor) = restored(ctx, head).await? {
        return Ok(Some(cursor));
    }
    rebase(ctx, head).await?;
    Ok(None)
}

/// The cursor of a T that restarted from its own dump, re-anchored at the
/// slot its head proves; `None` when T proves none (the caller's start is
/// then the pin). Tried only in the epoch the engine recorded (another base
/// is the epoch rule's case, never a restore), and once per start: a start
/// from the pin already announced for this pin and head was searched.
async fn restored(ctx: &Ctx, head: u64) -> Result<Option<ChainCursor>> {
    let Some(pin) = ctx.target_rpc.fork_block().await? else {
        return Ok(None);
    };
    if *rebased_at(ctx) == Some((pin + 1, head)) || ctx.plane.state.epoch_pin()? != Some(pin) {
        return Ok(None);
    }
    let restart = Restart {
        pin,
        head,
        last: ctx.plane.state.source_last_block()?,
    };
    match proven_slot(&ctx.target_rpc, &ctx.source_rpc, restart).await? {
        Some(slot) => resume_at(ctx, restart, slot).await.map(Some),
        None => Ok(None),
    }
}

/// The parent block whose slot T's head block was mined in, when T can
/// prove one: the slot the applier resumes at. `None` for a T at or below
/// its pin (it has no block of its own: wiped or re-pinned), and for a head
/// that carries no parent's mark.
///
/// The proof. Every block the applier mines on T is mined in its parent
/// block's context, the parent's `prevRandao` among it (`apply::align_context`,
/// anvil's `anvil_setNextBlockPrevRandao`): a value each source block has
/// of its own. So T's head carrying parent `n`'s `prevRandao` was mined
/// while the applier was in slot `n`, which it enters only after it has
/// applied every parent block before `n`. Parent `n` itself may be on T in
/// full, in part or not at all (the slot's block can be the prepend's,
/// mined before the diffs land, and a dump can fall between two writes), so
/// the applier resumes *at* `n`: its writes are absolute post-values, and
/// applying them again is exact.
///
/// The slots searched, newest first ([`candidates`]). A head the harness
/// mined by hand carries no parent's mark and proves nothing; the start is
/// then the pin, as before this rule. Falsifier: a T block the applier
/// mined whose `mixHash` is not its parent block's.
pub(crate) async fn proven_slot(target: &Rpc, source: &Rpc, restart: Restart) -> Result<Option<u64>> {
    if restart.head <= restart.pin {
        return Ok(None);
    }
    let mark = target.block_by_number(restart.head, diorama_anvil::Txs::Hashes).await?.header.mix_hash;
    for slot in candidates(restart) {
        let parent = source.block_by_number_opt(slot, diorama_anvil::Txs::Hashes).await?;
        if parent.is_some_and(|parent| parent.header.mix_hash == mark) {
            return Ok(Some(slot));
        }
    }
    Ok(None)
}

/// The slots T's head can belong to, newest first. No later than T's own
/// height (the applier never works on a parent more than one above T's
/// head, `apply::apply_entry`, so a slot's block is at or above its parent's
/// height) nor than the block after the last parent the engine recorded;
/// no earlier than the first block above the pin, nor further back than the
/// source can replay from (its state window: an older slot could not be
/// resumed at anyway). Pure.
pub(crate) fn candidates(restart: Restart) -> impl Iterator<Item = u64> {
    let newest = restart.last.map_or(restart.head, |last| restart.head.min(last.saturating_add(1)));
    let oldest = (restart.pin + 1).max(newest.saturating_sub(diorama_config::RETH_STATE_WINDOW_BLOCKS - 1));
    (oldest..=newest).rev()
}

/// Resume a restored T at `slot`: the epoch rule reconciles the registry
/// with the chain (the same pin: the devnet's recorded writes are applied
/// again, those of the blocks the dump lost among them; the journal of the
/// lost blocks is dropped), then the engine's two records of where T is are
/// set to what T proves: the cursor at T's block below the slot, the applied
/// source block at the parent below it. From there the pass is a cursor's
/// own next block, under the configured gap like any other.
async fn resume_at(ctx: &Ctx, restart: Restart, slot: u64) -> Result<ChainCursor> {
    ctx.epoch_rule(Some(restart.pin)).await?;
    let applied = ctx.source_rpc.block_by_number(slot - 1, diorama_anvil::Txs::Hashes).await?.header;
    ctx.plane.state.set_source_last(slot - 1, applied.hash, applied.timestamp)?;
    let anchor = ctx.target_rpc.block_by_number(slot - 1, diorama_anvil::Txs::Hashes).await?;
    let cursor = state::advance_cursor(&ctx.plane.state, &anchor, restart.pin + 1)?;
    ctx.follow_metrics.inc(&ctx.follow_metrics.restores_total);
    tracing::warn!(
        head = restart.head,
        pin = restart.pin,
        slot,
        recorded = ?restart.last,
        "T came back from its own dump: its head proves the slot, and the applier resumes there (nothing is replayed from the pin)"
    );
    Ok(cursor)
}

/// The start from the pin the applier last announced.
fn rebased_at(ctx: &Ctx) -> std::sync::MutexGuard<'_, Option<RebasedAt>> {
    ctx.rebased_at.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Note where the pass starts. A start from the pin is announced once: the
/// watched accounts are all about to be replayed
/// ([`crate::parent::adopt::cover_all`]), automine is put back off
/// ([`on_rebase`]) and the start is logged; a pass that finds the same start
/// and head again (the gap guard holds the replay) does none of it again. A
/// start from a cursor forgets the announcement.
async fn note_start(ctx: &Ctx, kind: state::Start, (head, follow, start): (u64, u64, u64)) -> Result<()> {
    if kind != state::Start::Rebased {
        *rebased_at(ctx) = None;
        return Ok(());
    }
    let at: RebasedAt = (start, head);
    if *rebased_at(ctx) == Some(at) {
        return Ok(());
    }
    crate::parent::adopt::cover_all(ctx)?;
    on_rebase(&ctx.target_rpc, head, follow, start).await?;
    *rebased_at(ctx) = Some(at);
    Ok(())
}

/// The invalid cursor's consequences, one step per effect: T's epoch rule (a
/// fresh pin drops marks and values, the same pin re-applies the recorded
/// writes), the reset counter, and the persisted cursor's drop (`first_block`
/// is an epoch marker; the next processed block sets a fresh one, or
/// `diorama_pin_age_blocks` counts across epochs).
async fn rebase(ctx: &Ctx, head: u64) -> Result<()> {
    let pin = ctx.target_rpc.fork_block().await?;
    ctx.follow_metrics.inc(&ctx.follow_metrics.epochs_total);
    ctx.epoch_rule(pin).await?;
    ctx.plane.state.clear_cursor()?;
    ctx.plane.save_state()?;
    ctx.plane.publish_epoch_changed(ctx.mirror.label(), pin);
    tracing::info!(head, ?pin, "chain rebased; the epoch rule ran");
    Ok(())
}

/// The block to resume from, plus whether this is a rebase. A reset chain
/// (re-pin / wiped state): T's state is exactly the fork pin's state, so the
/// applier resumes from the pin. Using T's own height + 1 would be wrong - T
/// mines one block per applied parent block (plus one per journal rewind), so
/// its height is not a parent height and `head + 1` can land past the follow
/// head, stalling T forever (measured). Fail-closed on the pin read: a fault
/// here must not silently pick that stalled path.
async fn resume_point(
    target_rpc: &Rpc,
    cursor: Option<&ChainCursor>,
    head: u64,
) -> Result<(u64, state::Start)> {
    let reset_pin = if cursor.is_none() {
        target_rpc.fork_block().await?
    } else {
        None
    };
    Ok(match reset_pin {
        Some(pin) => (pin + 1, state::Start::Rebased),
        None => state::next_block(cursor, head),
    })
}

/// A rebase means an anvil restart (re-pin, OOM) happened, which resets
/// automine to its default (on). Re-assert it: otherwise each raw tx mines its
/// own block and the engine's mine(1) produces empty blocks. (The epoch
/// decision - clear vs restore - lives with the reset handling above, where
/// the fork pin is compared before anything is written.)
async fn on_rebase(rpc: &diorama_anvil::Rpc, head: u64, follow: u64, start: u64) -> Result<()> {
    if let Err(e) = rpc.anvil_set_automine(diorama_anvil::Automine::Off).await {
        tracing::warn!(error = %e, "could not re-assert automine=false");
    }
    tracing::info!(head, follow, start, "starting chain at block");
    Ok(())
}

/// Two regimes: normal operation pauses at the profile's gap
/// (`max_gap_blocks`; 300 = the "> 300 -> pause and re-sync" rule), while a
/// *rebased* cursor (a fresh pin after a restart/re-fork) is allowed to replay
/// its whole pin window - bounded by reth's state window (10,064), the plan's
/// own limit.
fn gap_within_limit(gap: u64, limit: Option<u64>, start_kind: state::Start) -> bool {
    let limit = if start_kind == state::Start::Rebased {
        diorama_config::RETH_STATE_WINDOW_BLOCKS
    } else {
        match limit {
            Some(limit) => limit,
            None => return true,
        }
    };
    gap <= limit
}

/// Upstream reorg continuity: the parent hash of `start` must follow the last
/// processed block. On a mismatch the counter moves, the continuity marker is
/// cleared (so the next pass proceeds from the new branch), and the applier
/// continues: its writes are absolute post-values, so keys mainnet writes
/// again re-converge; orphan-only keys stay until their next mainnet write
/// (the tradeoff a single-Anvil mirror accepts, and the reason
/// `diorama_reorgs_detected_total` is an alarm).
async fn reorg_continuity(ctx: &Ctx, start: u64) -> Result<()> {
    let (Some(last_hash), Some(last_block)) = (
        ctx.plane.state.source_last_hash()?,
        ctx.plane.state.source_last_block()?,
    ) else {
        return Ok(());
    };
    if start > 1 && start - 1 == last_block {
        if let Some(prev) = diorama_devnet::scan::block_hash(&ctx.source_rpc, start - 1).await? {
            if diorama_devnet::state::reorged((last_block, last_hash), start, prev) {
                ctx.follow_metrics
                    .inc(&ctx.follow_metrics.reorgs_detected);
                tracing::warn!(
                    block = start - 1,
                    "source reorg detected; applied diffs self-heal on the new branch"
                );
                ctx.plane.state.clear_source_last()?;
                ctx.plane.save_state()?;
            }
        }
    }
    Ok(())
}

pub(crate) async fn apply_loop(ctx: Arc<Ctx>) {
    let poll = ctx.engine.loops.poll();
    let status_interval = ctx.engine.loops.status_log_interval_ms;
    let mut last_status = 0u64;
    let via = diorama_devnet::engine::source_set(&ctx.source_rpc.urls());
    let mut adoption = None;
    let mut failing = crate::parent::failing::Failing::default();
    loop {
        // The follow's heartbeat (the configured cadence, the same shape on
        // both mirrors): the steady DEBUG line only speaks for an idle chain.
        diorama_devnet::engine::FollowStatus {
            via: &via,
            source_head: ctx
                .follow_metrics
                .source_head
                .load(std::sync::atomic::Ordering::Relaxed),
            followed: ctx
                .follow_metrics
                .cursor
                .load(std::sync::atomic::Ordering::Relaxed),
            applied: ctx
                .follow_metrics
                .blocks_applied
                .load(std::sync::atomic::Ordering::Relaxed),
            guard: diorama_devnet::engine::GapGuard::of(
                ctx.plane
                    .gap_paused
                    .load(std::sync::atomic::Ordering::Relaxed),
            ),
        }
        .log_if_due(ctx.mirror.label(), &mut last_status, status_interval);
        if diorama_devnet::engine::halt_gate(&*ctx, poll).await {
            continue;
        }
        match next_block(&ctx).await {
            Ok(Next::Apply(n)) => apply(&ctx, n, &mut failing, poll).await,
            Ok(Next::AtHead { head_ts }) => idle(&ctx, &mut adoption, at_head_wait(&ctx, poll, head_ts)).await,
            Ok(Next::Idle) => idle(&ctx, &mut adoption, poll).await,
            Err(e) => {
                tracing::warn!(error = %e, "apply loop poll failed");
                tokio::time::sleep(poll).await;
            }
        }
    }
}

/// One block's step, said by [`crate::parent::failing`]: a failure that the
/// next steps clear is a WARN and an end line; one that lasts is an ERROR.
async fn apply(ctx: &Ctx, n: u64, failing: &mut crate::parent::failing::Failing, poll: Duration) {
    use crate::parent::failing::Say;
    match step(ctx, n).await {
        Ok(_) => {
            if let Some(c) = failing.applied(std::time::Instant::now()) {
                let lasted_ms = u64::try_from(c.lasted.as_millis()).unwrap_or(u64::MAX);
                tracing::info!(block = c.block, attempts = c.attempts, lasted_ms, "diff apply recovered");
            }
            wake_feed_if_near_head(ctx, n);
        }
        Err(e) => {
            match failing.failed(n, std::time::Instant::now()) {
                Say::Warn => tracing::warn!(block = n, error = %e, "diff apply failed (will retry)"),
                Say::Quiet => tracing::debug!(block = n, error = %e, "diff apply failed (will retry)"),
                Say::Stuck { attempts, failing } => {
                    let failing_ms = u64::try_from(failing.as_millis()).unwrap_or(u64::MAX);
                    tracing::error!(block = n, attempts, failing_ms, error = %e, "diff apply still failing");
                }
            }
            tokio::time::sleep(poll).await;
        }
    }
}

/// The sleep of an idle pass at the follow head ([`pace`], on the wall clock).
fn at_head_wait(ctx: &Ctx, poll: Duration, head_ts: u64) -> Duration {
    pace(poll, ctx.chain.block_time_ms, head_ts, diorama_config::boot::now_ms())
}

/// Nothing to apply. The applier's spare time is the adoption's: a watched
/// account the cursor's history does not cover is folded a block per pass
/// (`crate::parent::adopt`); with nothing pending the pass sleeps.
async fn idle(ctx: &Ctx, adoption: &mut Option<crate::parent::adopt::InFlight>, poll: Duration) {
    match crate::parent::adopt::step(ctx, adoption).await {
        Ok(crate::parent::adopt::Progress::Worked) => {}
        Ok(crate::parent::adopt::Progress::Idle) => tokio::time::sleep(poll).await,
        Err(e) => {
            tracing::warn!(error = %e, "adoption pass failed (will retry)");
            tokio::time::sleep(poll).await;
        }
    }
}

/// The source block landed on T: its feeds can have moved, and the bridge must
/// read them now rather than on a timer. During catch-up (the cursor far behind
/// the source head) waking per block would turn a 100k-block replay into 900k
/// source reads; the bridge's interval remains the net there.
fn wake_feed_if_near_head(ctx: &Ctx, applied: u64) {
    let source_head = ctx
        .follow_metrics
        .source_head
        .load(std::sync::atomic::Ordering::Relaxed);
    if applied.saturating_add(2) >= source_head {
        ctx.feed_wake.notify_one();
    }
}

/// Supervises the top-up loop. A panicking top-up task is invisible from the
/// outside (reth simply stops advancing), so restart it and say so loudly.
///
/// No halt gate on purpose: the top-up is read-only catch-up for reth — a
/// paused mirror must not let the source's head fall behind the applier.
pub(crate) async fn source_sync_supervisor(ctx: Arc<Ctx>) {
    let restart_delay = Duration::from_millis(ctx.engine.source_sync.error_backoff_ms);
    loop {
        match tokio::spawn(source_sync::source_sync_loop(ctx.clone())).await {
            Ok(()) => tracing::warn!("top-up loop exited; restarting"),
            Err(e) => tracing::error!(error = %e, "top-up loop panicked; restarting"),
        }
        tokio::time::sleep(restart_delay).await;
    }
}

/// Watch T's own blocks: every devnet transaction's writes become shadowed
/// (copy-on-write) so parent diffs never overwrite them.
///
/// No halt gate on purpose: while the engine is paused the harness mines T by
/// hand (OPERATIONS), and those writes must still be marked — the marks are
/// exactly what keeps the next parent diffs (after resume) from clobbering
/// them.
pub(crate) async fn shadow_loop(ctx: Arc<Ctx>) {
    let poll = ctx.engine.loops.poll();
    loop {
        tokio::time::sleep(poll).await;
        if let Err(e) = scan_once(&ctx).await {
            tracing::warn!(error = %e, "shadow scan failed; will retry from the last clean block");
        }
        // A save fault is logged, not swallowed: the marks are in memory and
        // the next pass retries the write (bounded: one warn per poll).
        if let Err(e) = ctx.plane.save_shadow() {
            tracing::warn!(error = %e, "shadow registry save failed");
        }
        // Fixture code arrives through `anvil_setCode`, invisible to the tx
        // scanner. Capture it once installed so a same-pin re-fork restores the
        // whole fixture, not just its recorded storage (the measured 2026-11-10
        // chain-1 guard/price-target loss).
        match ctx.plane.capture_fixtures_if_due(&ctx.target_rpc, 60).await {
            Ok(0) => {}
            Ok(captured) => {
                tracing::info!(
                    captured,
                    "fixture runtime code captured for re-fork restore"
                );
                if let Err(e) = ctx.plane.save_shadow() {
                    tracing::warn!(error = %e, "shadow registry save after fixture capture failed");
                }
            }
            Err(e) => tracing::warn!(error = %e, "fixture code capture failed; will retry"),
        }
    }
}

/// One shadow-scan pass: read the head and pin, walk the unscanned blocks,
/// record the walk's metrics, and publish the fact. The loop above is a sleep
/// plus this call.
async fn scan_once(ctx: &Ctx) -> Result<()> {
    let t_head = ctx.target_rpc.block_number().await?;
    // Never scan at or below T's fork base: after a re-pin those blocks
    // are the source's own (anvil forwards pre-pin ranges upstream), and
    // marking their writes devnet-owned would shadow mainnet's real state
    // (measured: 311 real txs scanned as devnet writes right after a
    // re-pin). The venue driver clamps its scan the same way.
    let pin = ctx.target_rpc.fork_block().await?.unwrap_or(0);
    // A fresh mark starts at the head: do not scan pre-existing history
    // (the registry was persisted; T does not advance while the engine is
    // down). The applier's inline scan shares this high-water mark, so its
    // blocks are not re-traced.
    let walk =
        diorama_devnet::scan::scan_to(&ctx.plane, &ctx.target_rpc, pin, t_head, t_head).await?;
    ctx.record_scan(&walk);
    diorama_devnet::scan::publish(&ctx.plane, ctx.mirror.label(), &walk);
    Ok(())
}

/// Run the configured probes now: T at the applied cursor vs reth at the
/// cursor — the same assertion the applier makes per block, on demand. The
/// per-block path owns the `diorama_t_convergence_*` counters; this run reports
/// its own outcome and leaves them alone. The venue's `/admin/probes` is the
/// same verb over its at-pin probe set.
pub(crate) async fn probes_now(ctx: &Ctx) -> Result<diorama_devnet::probes::ProbeOutcome> {
    let Some(cursor) = ctx.plane.state.cursor()? else {
        tracing::warn!("on-demand probes skipped: no cursor yet");
        return Ok(diorama_devnet::probes::ProbeOutcome::skipped(
            ctx.engine.verifier.probes.len(),
        ));
    };
    let probes = diorama_devnet::probes::run_at(ctx, cursor.block).await?;
    diorama_devnet::probes::report(&ctx.plane, ctx.mirror.label(), cursor.block, &probes);
    Ok(probes)
}

#[cfg(test)]
#[path = "driver_tests.rs"]
mod restart_tests;

#[cfg(test)]
mod tests {
    use super::{gap_within_limit, pace, state};
    use std::time::Duration;

    /// Law (the master's measurement, 2026-12-13: 54.7 head polls a minute
    /// against 5 blocks): at the follow head the applier sleeps until the
    /// next block is due, so a 12 s chain is read about once a block; a late
    /// block is polled at the loop's cadence; a sleep never exceeds a block
    /// time; with no block time the loop's cadence is unchanged.
    #[test]
    fn at_the_head_the_follow_sleeps_until_the_next_block_is_due() {
        let poll = Duration::from_secs(1);
        let head = 1_797_160_000; // seconds
        let at = |offset_ms: u64| head * 1_000 + offset_ms;
        assert_eq!(pace(poll, Some(12_000), head, at(500)), Duration::from_millis(11_500));
        assert_eq!(pace(poll, Some(12_000), head, at(11_600)), poll, "never under the cadence");
        assert_eq!(pace(poll, Some(12_000), head, at(30_000)), poll, "a late block: the cadence");
        assert_eq!(pace(poll, Some(12_000), head, head * 1_000 - 60_000), Duration::from_secs(12), "a clock behind: one block time at most");
        assert_eq!(pace(poll, None, head, at(500)), poll);
        let polls_a_minute = (0..5)
            .map(|block| {
                let mut reads = 0;
                let mut now = at(block * 12_000 + 300);
                while now < at((block + 1) * 12_000 + 300) {
                    reads += 1;
                    now += pace(poll, Some(12_000), head + block * 12, now).as_millis() as u64;
                }
                reads
            })
            .sum::<u64>();
        assert!(polls_a_minute <= 10, "{polls_a_minute} reads for 5 blocks");
    }

    /// The gap guard: a configured limit applies, a rebased cursor gets the
    /// plan's 10,064-block replay bound instead, and no limit means no guard
    /// (the venue's `gap_within_limit` test pins its own column).
    #[test]
    fn the_gap_guard_honors_its_limit() {
        assert!(gap_within_limit(0, Some(32), state::Start::Contiguous));
        assert!(gap_within_limit(32, Some(32), state::Start::Contiguous));
        assert!(!gap_within_limit(33, Some(32), state::Start::Contiguous));
        assert!(gap_within_limit(10_064, None, state::Start::Rebased));
        assert!(!gap_within_limit(10_065, None, state::Start::Rebased));
        assert!(gap_within_limit(u64::MAX, None, state::Start::Contiguous));
    }
}
