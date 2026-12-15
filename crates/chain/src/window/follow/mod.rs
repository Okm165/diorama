//! The follow step: the venue's counterpart of the mainnet applier.
//!
//! One bounded window per pass: compose the source's window BAL (the spine's
//! generic composer — the HL public API has no native BAL, so it synthesizes
//! one from the envelopes and the declared scope), COW it against the
//! devnet's own writes, land the rest on V, and record the live parity of
//! what was applied. The gap guard *bounds one window's width* — a gap past
//! the policy composes the oldest `limit` blocks and continues next pass, so
//! the follow converges on the live source instead of latching paused
//! (measured: the old latching pause froze V's chain-side state ~9.9k blocks
//! behind while the public HyperEVM moved ~60 blocks/min — only a manual
//! re-pin recovered it; that is not live following). The continuity check
//! names a source reorg.
//!
//! The parts mirror the applier's `apply/`: this module is the step and its
//! guards, [`parity`] is the measurement (the applier's drift-lens
//! counterpart), [`audit`] is the uncovered-log trail (venue-only: reth's
//! native BALs carry every write).
pub(crate) mod audit;
pub(crate) mod parity;

use crate::window::ctx::Ctx;
use crate::window::error::Result;
use alloy_rpc_types_eth::Block;
use diorama_devnet::engine::Engine as _;
use diorama_devnet::facts::Fact;
use diorama_devnet::metrics::Registry as _;
use std::time::Instant;

/// One follow window's outcome (what the fact and the gauges report) — the
/// venue's counterpart of the applier's `ApplyOutcome`, returned by [`step`]
/// so a caller that reports per-window lines (the selftest) reads the same
/// numbers the fact carries. The field names are the applier's fact
/// vocabulary (`total`/`applied`/`filtered`), so the two mirrors' facts and
/// logs read the same way.
pub(crate) struct FollowOutcome {
    /// The compose rung's name (`plan.kind.as_str()`: `poll` for the public
    /// API's touches; `bal`/`trace` if a future source serves them).
    pub(crate) source: &'static str,
    /// The composed change count, before COW (the fact's `writes`).
    pub(crate) writes: usize,
    pub(crate) applied: usize,
    pub(crate) filtered: usize,
    pub(crate) skipped_shadowed: usize,
    pub(crate) sampled: usize,
    pub(crate) sampled_ok: usize,
    /// `true` while the source still has blocks beyond this pass's bounded window: the
    /// next pass composes the next window at once, with no idle sleep between
    /// catch-up windows.
    pub(crate) more: bool,
    pub(crate) duration_ms: u64,
}

/// The catch-up state's drift line: the source head ran past the follow
/// cursor by more than one window's policy width, so the follow composes
/// bounded windows until it is current. The log's schema is per producer
/// (`kind` names the anomaly, like the applier's `source` names its diff
/// rung).
#[derive(serde::Serialize)]
struct GapCatchupEntry {
    chain: &'static str,
    kind: &'static str,
    followed: u64,
    source_head: u64,
    window_to: u64,
    gap: u64,
    /// `null` when the policy is unbounded; a zero would read as "no gap
    /// allowed", which is a different statement.
    limit: Option<u64>,
}

/// A source continuity mismatch's drift line: the block after the last
/// composed one carried a different parent hash (a reorg under the follow).
#[derive(serde::Serialize)]
struct SourceReorgEntry {
    chain: &'static str,
    kind: &'static str,
    block: u64,
    expected: String,
    found: String,
}

/// A source that does not have the next block yet is behind, not broken: the
/// public HyperEVM RPC answers `-32001 block not found` (and the typed
/// `BlockMissing` for a null result) while its head has already moved. The
/// follow loop treats that as "wait", never as a pass failure.
fn source_block_unavailable(error: &diorama_anvil::Error) -> bool {
    error.is_block_unavailable()
}

/// Whether a follow pass failed only because the source has not served the
/// next block yet. The loop treats this as a wait (DEBUG), not a pass failure
/// (WARN); the source head/followed gauges still expose the lag.
pub(crate) fn is_source_lag(error: &crate::window::Error) -> bool {
    match error {
        crate::window::Error::Rpc(error) => source_block_unavailable(error),
        crate::window::Error::Devnet(diorama_devnet::Error::Rpc(error)) => source_block_unavailable(error),
        _ => false,
    }
}

/// The next window block, or the fact that the source has not served it yet.
enum NextWindowBlock {
    Ready(Box<Option<Block>>),
    SourceBehind,
}

/// Read the continuity block only when the source has a stored hash to check
/// against; a lagging source's missing block is a wait, never a pass failure.
async fn next_window_block(ctx: &Ctx, followed: u64) -> Result<NextWindowBlock> {
    let Some(_) = ctx.plane.state.source_last_hash()? else {
        return Ok(NextWindowBlock::Ready(Box::new(None)));
    };
    match ctx
        .source_rpc
        .block_by_number(followed + 1, diorama_anvil::Txs::Hashes)
        .await
    {
        Ok(block) => Ok(NextWindowBlock::Ready(Box::new(Some(block)))),
        Err(error) if source_block_unavailable(&error) => {
            tracing::debug!(
                error = %error,
                follow = followed,
                "source block not available yet; waiting for the source head"
            );
            Ok(NextWindowBlock::SourceBehind)
        }
        Err(error) => Err(error.into()),
    }
}

/// Follow the source: compose the window since the last composed source
/// block, land the changed keys on V (COW: devnet-owned keys are skipped),
/// and record the live parity of the applied keys. One window per pass; the
/// gap guard pauses a window that is too wide (a re-pin decision, never a
/// silent partial poll).
///
/// The window's writes are the *source's* state, not the devnet's: they are
/// not journaled (a rewind restores devnet writes, never source history), and
/// a key the devnet owns is skipped until it is handed back.
pub(crate) async fn step(ctx: &Ctx) -> Result<Option<FollowOutcome>> {
    let _turn = ctx.source_turn.lock().await;
    let Some(followed) = ctx.plane.state.source_last_block()? else {
        // Not anchored yet (reconcile anchors at the pin); nothing to do.
        return Ok(None);
    };
    // The opening reads in one body: the head, and — when a stored hash
    // makes the continuity check meaningful — the first window block
    // (`followed + 1`). One body, not two: the follow's binding constraint
    // is the public endpoint's request budget.
    // Read the head first: a source that has not reached `followed + 1` is
    // simply behind, not a fault. Asking for the next block first (the old
    // `head_and_block` shape) made a lagging source return "block not
    // available" and the follow loop logged a WARN every pass.
    let source_head = ctx.source_rpc.block_number().await?;
    ctx.follow_metrics
        .set(&ctx.follow_metrics.source_head, source_head);
    ctx.plane.source_head.store(source_head, std::sync::atomic::Ordering::Relaxed);
    ctx.follow_metrics
        .set(&ctx.follow_metrics.source_followed, followed);
    if source_head <= followed {
        // The symmetric steady line: the mainnet driver logs the same
        // message per pass at its follow head.
        tracing::debug!(
            source_head,
            follow = followed,
            "chain is at the follow head"
        );
        return Ok(None);
    }
    // The continuity check needs the first window block; read it only when
    // the source has one to serve.
    let next_block = match next_window_block(ctx, followed).await? {
        NextWindowBlock::Ready(block) => *block,
        NextWindowBlock::SourceBehind => return Ok(None),
    };
    // One bounded window per pass: the policy's limit caps the window's
    // *width*, never the following itself — a gap past it composes the
    // oldest chunk and continues next pass (the chunked catch-up). Sequential
    // chunks land the same final state a single wide window would, each
    // bounded and logged.
    let limit = ctx.mirror.policies().gap;
    let to = catchup_window(followed, source_head, limit);
    note_gap(ctx, followed, source_head, to, limit)?;

    let started = Instant::now();
    continuity_check(ctx, followed, next_block.as_ref())?;
    let plan = plan_window(ctx, followed, to).await?;
    pre_land_scan(ctx).await?;
    let applied = apply_window(ctx, &plan).await?;
    echo_window(ctx, &plan.compose.logs).await?;
    let (sampled, sampled_ok) = parity::parity_step(ctx, &plan.bal).await?;
    advance_source_cursor(ctx, to).await?;
    let stats = outcome(&plan, applied, (sampled, sampled_ok), started, to < source_head);
    report_applied(ctx, followed, to, source_head, &stats);
    Ok(Some(stats))
}

/// The pass's reported numbers (the fact and the per-window log read the
/// same shape).
fn outcome(
    plan: &diorama_devnet::bal::WindowPlan,
    applied: usize,
    sampled: (usize, usize),
    started: Instant,
    more: bool,
) -> FollowOutcome {
    FollowOutcome {
        source: plan.kind.as_str(),
        writes: plan.total,
        applied,
        filtered: plan.writes.len(),
        skipped_shadowed: plan.filter.skipped_shadowed,
        sampled: sampled.0,
        sampled_ok: sampled.1,
        more,
        duration_ms: started.elapsed().as_millis() as u64,
    }
}

/// The compose's landing guard: scan V's chain up to its *current* head, so
/// the filter sees the marks of blocks mined while the window composed. The
/// compose's target reads race the producers (measured: a value transfer to
/// a watched account, mined between the pass's scan and the landing, was
/// clobbered by the window's absolute write before the next pass could mark
/// it). Cheap when nothing moved (one head read, no traces); a fault fails
/// the window — re-scanning is cheap and the marks are idempotent, while
/// landing past an unscanned block is the exact COW failure the registry
/// exists to prevent.
async fn pre_land_scan(ctx: &Ctx) -> Result<()> {
    let head = ctx.target_rpc.block_number().await?;
    let first = ctx
        .plane
        .state
        .cursor()?
        .as_ref()
        .map(|c| c.block)
        .unwrap_or(head);
    let walk = diorama_devnet::scan::scan_to(
        &ctx.plane,
        &ctx.target_rpc,
        diorama_devnet::pin::resolved_pin(&ctx.pin).unwrap_or(0),
        head,
        first,
    )
    .await?;
    if walk.walked > 0 {
        ctx.record_scan(&walk);
        diorama_devnet::scan::publish(&ctx.plane, ctx.mirror.label(), &walk);
        ctx.plane.save_shadow()?;
    }
    Ok(())
}

/// The gap guard's journal and log: a bounded window means the source ran
/// ahead (the chunked catch-up); the first live window after it says so.
fn note_gap(ctx: &Ctx, followed: u64, source_head: u64, to: u64, limit: Option<u64>) -> Result<()> {
    if to < source_head {
        if ctx.plane.gap_pause_started() {
            ctx.follow_metrics
                .inc(&ctx.follow_metrics.follow_gap_catchups_total);
            ctx.drift.append(&GapCatchupEntry {
                chain: ctx.mirror.label(),
                kind: "gap_catchup",
                followed,
                source_head,
                window_to: to,
                gap: source_head - followed,
                limit,
            })?;
            tracing::warn!(
                followed,
                source_head,
                to,
                gap = source_head - followed,
                "follow catching up: the source ran ahead; composing bounded windows"
            );
        }
    } else if ctx.plane.gap_pause_cleared() {
        tracing::info!(
            followed,
            source_head,
            "follow caught up; the source is live"
        );
    }
    Ok(())
}

/// One place for the window's gauges, fact, and log.
fn report_applied(ctx: &Ctx, from: u64, to: u64, source_head: u64, window: &FollowOutcome) {
    ctx.follow_metrics
        .inc(&ctx.follow_metrics.follow_windows_total);
    ctx.follow_metrics.add(
        &ctx.follow_metrics.follow_applied_total,
        window.applied as u64,
    );
    ctx.follow_metrics.add(
        &ctx.follow_metrics.follow_sampled_total,
        window.sampled as u64,
    );
    ctx.follow_metrics.add(
        &ctx.follow_metrics.follow_sampled_ok_total,
        window.sampled_ok as u64,
    );
    ctx.follow_metrics.add(
        &ctx.follow_metrics.follow_skipped_shadowed_total,
        window.skipped_shadowed as u64,
    );
    ctx.plane.facts.publish(Fact::BlockApplied {
        chain: ctx.mirror.label(),
        block: to,
        source: window.source,
        writes: window.writes,
        filtered: window.filtered,
        skipped_shadowed: window.skipped_shadowed,
        sampled: window.sampled,
        sampled_ok: window.sampled_ok,
        ms: window.duration_ms,
    });
    tracing::info!(
        from,
        to,
        // The compose rung, named as the mainnet's per-block line names its
        // diff rung (`source = facts.source`): the two lines are mirrors.
        source = window.source,
        // The watched-account denominator, so a quiet window's `writes = 0`
        // reads as "N accounts probed, nothing changed" — never as silence.
        watched = ctx.mirror.scope().watch().accounts.len(),
        source_head,
        lag = source_head.saturating_sub(to),
        writes = window.writes,
        applied = window.applied,
        skipped_shadowed = window.skipped_shadowed,
        sampled_ok = window.sampled_ok,
        sampled = window.sampled,
        ms = window.duration_ms,
        "source window composed onto V"
    );
}

/// The catch-up window's end: one bounded window per pass (the policy's
/// limit caps the *width*, never the following itself). `None` = unbounded.
fn catchup_window(followed: u64, source_head: u64, limit: Option<u64>) -> u64 {
    match limit {
        Some(limit) => source_head.min(followed.saturating_add(limit)),
        None => source_head,
    }
}

/// Continuity: the block after the last composed one must carry the recorded
/// hash as its parent. A mismatch is a source reorg — the window composes from
/// latest-vs-latest reads, so the applied keys are canonical, but keys only
/// the orphaned blocks touched may be stale until a later window touches them:
/// count it, say so, and let the operator re-pin (HL finality is BFT; a
/// visible alarm is the honest guard).
fn continuity_check(ctx: &Ctx, followed: u64, next: Option<&Block>) -> Result<()> {
    let Some(last_hash) = ctx.plane.state.source_last_hash()? else {
        return Ok(());
    };
    let Some(next) = next else {
        return Ok(());
    };
    if diorama_devnet::state::reorged((followed, last_hash), followed + 1, next.header.parent_hash) {
        ctx.follow_metrics.inc(&ctx.follow_metrics.source_reorg_total);
        ctx.drift.append(&SourceReorgEntry {
            chain: ctx.mirror.label(),
            kind: "source_reorg",
            block: followed + 1,
            expected: last_hash.to_string(),
            found: next.header.parent_hash.to_string(),
        })?;
        tracing::error!(
            block = followed + 1,
            expected = %last_hash,
            found = %next.header.parent_hash,
            "source continuity mismatch (reorg): the follow window recomposed from latest"
        );
    }
    Ok(())
}

/// Compose the window and land its writes on V under the COW filter, then
/// record the live parity of what was applied. The composer is the spine's
/// generic one: the venue's source has no native BAL, so it synthesizes.
/// The window's first phase, the applier's `plan_and_check_base` slot: the
/// shared pipeline half (compose → COW → flatten) for the whole window, its
/// gauges recorded and the uncovered log audited.
async fn plan_window(ctx: &Ctx, from: u64, to: u64) -> Result<diorama_devnet::bal::WindowPlan> {
    let plan = diorama_devnet::bal::Composer {
        source: ctx.mirror.follow_source().as_ref(),
        target: ctx.target.as_ref(),
        scope: ctx.mirror.scope(),
    }
    .plan(
        &ctx.plane.shadow,
        diorama_devnet::bal::Window::new(from, to),
    )
    .await?;
    record_window_metrics(&ctx.follow_metrics, &plan.compose);
    audit::record(ctx, &plan.compose.uncovered)?;
    Ok(plan)
}

/// The window's second phase, the applier's `write_and_mine` slot: land the
/// planned writes on V (chunked), counted. The floor the plan's reads raised
/// is saved first — whatever the window wrote, and even when it wrote nothing:
/// the next process's reads must not start below a head this one already read
/// (a crash between the plan and the cursor save would otherwise lose it).
async fn apply_window(ctx: &Ctx, plan: &diorama_devnet::bal::WindowPlan) -> Result<usize> {
    ctx.plane.save_state()?;
    if plan.writes.is_empty() {
        return Ok(0);
    }
    Ok(
        diorama_anvil::apply_writes(&ctx.target_rpc, &plan.writes, ctx.engine.loops.chunk_size)
            .await?,
    )
}

/// Emit on V, at their own addresses, the window's logs of the oracle
/// adapters the mirror follows (`oracle_words`): the source's events byte for
/// byte, in source order (`diorama_devnet::echo`), but a held feed's
/// (`names_held_feed`). Production consumers
/// subscribe to them (RedStone's `ValueUpdate`, measured 2026-12-13); the
/// window's storage writes alone emit nothing. Sent after the window lands
/// and before its cursor advances: a window composed again after a failure
/// echoes again (at least once), never a window landed without its events.
async fn echo_window(ctx: &Ctx, logs: &[alloy_primitives::Log]) -> Result<()> {
    let adapters: std::collections::BTreeSet<alloy_primitives::Address> =
        ctx.engine.oracle_words.iter().map(|word| word.adapter).collect();
    let held = ctx.feeds.held_feed_ids();
    let mut echoed = 0usize;
    for log in logs
        .iter()
        .filter(|log| adapters.contains(&log.address) && !names_held_feed(log, &held))
    {
        let echo = diorama_devnet::echo::Echo {
            topics: log.data.topics().to_vec(),
            data: log.data.data.clone(),
        };
        diorama_devnet::echo::emit(&ctx.target_rpc, log.address, diorama_devnet::echo::SENDER, &[echo]).await?;
        echoed += 1;
    }
    if echoed > 0 {
        tracing::debug!(echoed, "follow: the window's adapter logs echoed on V");
    }
    Ok(())
}

/// Whether `log` is a `ValueUpdate` of a feed a scenario holds (its data's
/// second word is the data-feed id): the source's price under a scripted
/// word, which V does not emit while the scenario holds it.
fn names_held_feed(log: &alloy_primitives::Log, held: &[(alloy_primitives::Address, alloy_primitives::B256)]) -> bool {
    // keccak256("ValueUpdate(uint256,bytes32,uint256)"), the adapter's
    // price event (its fixture: diorama_devnet's recorded-logs.json).
    const VALUE_UPDATE: alloy_primitives::B256 = alloy_primitives::b256!(
        "f36866d965ee70c8632ff558f5cf8d41ee9ca1d0d0bc7700786e57be60747390"
    );
    let data = &log.data.data;
    log.data.topics().first() == Some(&VALUE_UPDATE)
        && data.len() >= 64
        && held.iter().any(|(adapter, id)| *adapter == log.address && data[32..64] == id[..])
}

/// The poll's gauges: what the window's composition touched, planned and
/// changed (the uncovered-log trail is [`audit`]'s).
fn record_window_metrics(
    metrics: &crate::window::metrics::WindowMetrics,
    stats: &diorama_devnet::bal::ComposeStats,
) {
    metrics.set(&metrics.poll_touched, stats.touched as u64);
    metrics.set(&metrics.poll_planned_keys, stats.planned as u64);
    metrics.set(&metrics.poll_changed_keys, stats.changed as u64);
}

/// Advance the source cursor to `source_head` (recording the source's own
/// block hash — the continuity check's anchor) and persist the state. The
/// name says which cursor: the devnet cursor is the spine's `advance_cursor`.
///
/// V is stamped first ([`crate::window::restore::stamp`]): the window is
/// recorded only once V carries the proof that it landed. A stop between the
/// stamp and the save leaves V ahead of the record, and the window is
/// composed again; the other order would read, after any restart, as a V
/// that lost a window.
async fn advance_source_cursor(ctx: &Ctx, source_head: u64) -> Result<()> {
    let head_block = ctx
        .source_rpc
        .block_by_number(source_head, diorama_anvil::Txs::Hashes)
        .await?;
    crate::window::restore::stamp(ctx, source_head).await?;
    ctx.plane
        .state
        .set_source_last(source_head, head_block.header.hash, head_block.header.timestamp)?;
    if let Some(fee) = head_block.header.base_fee_per_gas {
        ctx.source_base_fee.store(fee, std::sync::atomic::Ordering::Relaxed);
    }
    ctx.plane.save_state()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{catchup_window, continuity_check};
    use crate::fake_node::{word, Chain, FakeNode};
    use crate::window::ctx::Ctx;
    use std::sync::atomic::Ordering;

    /// The follow's context over the tracked HyperEVM unit, its state under
    /// a scratch directory named for the law. No node is read: the check is
    /// the state's and the block's.
    fn ctx(law: &str) -> (Ctx, std::path::PathBuf) {
        Ctx::for_law(law, "http://127.0.0.1:1", "http://127.0.0.1:1")
    }

    /// D25. Law: a window is recorded only once V carries its stamp. The
    /// follow's advance to source block 5,100 stamps V with that block and
    /// the height its own blocks were scanned to, then records the window
    /// with the source's hash. When V refuses the stamp the advance fails
    /// and the record stays at the last window V carries: the engine is
    /// never ahead of the proof.
    #[tokio::test]
    async fn the_follow_stamps_v_before_it_records_a_window() {
        const TO: u64 = FOLLOWED + 100;
        const FOLLOWED: u64 = 5_000;
        let source = FakeNode::start(Chain::of(0x50, FOLLOWED..=TO + 100, |n| word(0xaa, n))).await;
        let fork = FakeNode::start(Chain::of(0x70, 1..=9_000, |n| word(0xbb, n))).await;
        let (ctx, _) = Ctx::for_law("stamp-first", &source.url, &fork.url);
        ctx.plane.state.set_source_last(FOLLOWED, word(0x50, FOLLOWED), 0).unwrap();
        ctx.plane.shadow_scanned_upto.store(8_990, Ordering::Relaxed);

        super::advance_source_cursor(&ctx, TO).await.unwrap();
        let stamp = crate::window::reset::read_stamp(&fork.rpc()).await.unwrap();
        assert_eq!(stamp, Some(crate::window::reset::Stamp { followed: TO, scanned: 8_990 }));
        assert_eq!((ctx.plane.state.source_last_block().unwrap(), ctx.plane.state.source_last_hash().unwrap()), (Some(TO), Some(word(0x50, TO))));

        fork.chain().refused = Some("anvil_setStorageAt");
        assert!(super::advance_source_cursor(&ctx, TO + 50).await.is_err(), "V refused the stamp");
        assert_eq!(ctx.plane.state.source_last_block().unwrap(), Some(TO), "the record stays at the window V carries");
        assert_eq!(crate::window::reset::read_stamp(&fork.rpc()).await.unwrap(), stamp);
    }

    /// D11. Law: the window follow's reaction to a source reorg, soft or
    /// final, is one reaction. The block after the last composed one names
    /// another parent than the recorded anchor: the mismatch is counted and
    /// written to the drift log with both hashes, the anchor is left for the
    /// window's own advance to replace (the window recomposes from latest),
    /// and nothing is halted. An anchor above the source's finalized head and
    /// one below it are met alike; the anchor's own branch is no reorg.
    #[tokio::test]
    async fn the_window_follow_counts_and_logs_a_reorg_and_recomposes_soft_or_final() {
        const FOLLOWED: u64 = 5_000;
        let source = FakeNode::start(Chain::of(0x50, FOLLOWED..=FOLLOWED + 200, |n| word(0xaa, n))).await;
        let next = source.rpc().block_by_number(FOLLOWED + 1, diorama_anvil::Txs::Hashes).await.unwrap();
        assert_eq!(next.header.parent_hash, word(0x50, FOLLOWED), "the source's branch");
        for (law, finalized) in [("soft-reorg", FOLLOWED - 64), ("final-conflict", FOLLOWED + 64)] {
            source.chain().finalized = Some(finalized);
            let (ctx, dir) = ctx(law);
            ctx.plane.state.set_source_last(FOLLOWED, word(0x51, FOLLOWED), 1_700_000_000).unwrap();
            continuity_check(&ctx, FOLLOWED, Some(&next)).unwrap();
            assert_eq!(ctx.follow_metrics.source_reorg_total.load(Ordering::Relaxed), 1, "{law}");
            let drift = std::fs::read_to_string(dir.join("drift.jsonl")).unwrap();
            let row: serde_json::Value = serde_json::from_str(drift.lines().next().unwrap()).unwrap();
            assert_eq!((row["kind"].as_str(), row["block"].as_u64()), (Some("source_reorg"), Some(FOLLOWED + 1)), "{law}: {drift}");
            assert_eq!((row["expected"].as_str(), row["found"].as_str()), (Some(word(0x51, FOLLOWED).to_string().as_str()), Some(word(0x50, FOLLOWED).to_string().as_str())), "{law}");
            assert_eq!(ctx.plane.state.source_last_block().unwrap(), Some(FOLLOWED), "{law}: the window's advance replaces the anchor");
            assert!(!ctx.plane.is_halted() && !ctx.plane.is_gap_paused(), "{law}: the follow does not refuse");
        }
        let (ctx, dir) = ctx("same-branch");
        ctx.plane.state.set_source_last(FOLLOWED, word(0x50, FOLLOWED), 1_700_000_000).unwrap();
        continuity_check(&ctx, FOLLOWED, Some(&next)).unwrap();
        continuity_check(&ctx, FOLLOWED, None).unwrap();
        assert_eq!(ctx.follow_metrics.source_reorg_total.load(Ordering::Relaxed), 0, "the anchor's own branch");
        assert!(!dir.join("drift.jsonl").exists() || std::fs::read_to_string(dir.join("drift.jsonl")).unwrap().is_empty());
    }

    /// The catch-up window: one bounded window per pass — the policy's limit
    /// caps the width, never the following itself (the latching pause it
    /// replaced froze V's chain-side state for hours; measured live).
    #[test]
    fn the_catchup_window_bounds_one_pass() {
        assert_eq!(catchup_window(0, 100, Some(32)), 32);
        assert_eq!(catchup_window(0, 32, Some(32)), 32);
        assert_eq!(catchup_window(0, 31, Some(32)), 31);
        assert_eq!(catchup_window(100, 132, Some(32)), 132);
        assert_eq!(catchup_window(100, 10_000, Some(300)), 400);
        assert_eq!(catchup_window(100, 10_000, None), 10_000);
    }
}
