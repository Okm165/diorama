//! Laws of the fork's restart: what a V back from its own exit dump proves,
//! and where the engine resumes. The source and V are fake nodes
//! (`crate::fake_node`); the context is the tracked HyperEVM unit's, its
//! state in a scratch directory.
use super::*;
use crate::fake_node::{word, Chain, FakeNode};
use crate::window::reset::read_stamp;
use diorama_devnet::state::ChainCursor;
use std::sync::atomic::AtomicU64;

/// The fork pin of every law here, and the source's head.
const PIN: u64 = 41_000_000;
const SOURCE_HEAD: u64 = PIN + 6_000;
/// V's own blocks: the head its dump kept, and the last block the engine
/// scanned before V stopped (40 blocks the dump does not have).
const DUMPED: u64 = PIN + 5_000;
const SCANNED: u64 = PIN + 5_040;
/// The follow: the last source block whose window the dump holds, and the
/// last one the engine recorded (42 source blocks V never kept).
const CARRIED: u64 = PIN + 5_300;
const RECORDED: u64 = PIN + 5_342;
/// The height V's blocks were scanned to when the carried window landed.
const SCANNED_THEN: u64 = PIN + 4_996;

/// The source: blocks from the pin to its head.
async fn source() -> FakeNode {
    FakeNode::start(Chain::of(0x50, PIN..=SOURCE_HEAD, |n| word(0xaa, n))).await
}

/// V forked at the pin with its own blocks up to `head`, carrying `stamp`.
async fn fork(head: u64, stamp: Option<Stamp>) -> FakeNode {
    let mut chain = Chain::of(0x70, PIN..=head, |n| word(0xbb, n));
    chain.pin = Some(PIN);
    let fork = FakeNode::start(chain).await;
    if let Some(stamp) = stamp {
        crate::window::reset::write_stamp(&fork.rpc(), stamp).await.unwrap();
    }
    fork
}

/// The follower's context over `source` and `fork`, in the epoch of the pin.
fn ctx(law: &str, source: &FakeNode, fork: &FakeNode) -> Ctx {
    let (ctx, _) = Ctx::for_law(law, &source.url, &fork.url);
    ctx.plane.state.set_epoch_pin(Some(PIN)).unwrap();
    ctx
}

/// The engine's record as V's stop left it: the scan cursor at `(block,
/// hash)` with the watermark on it, and the follow at [`RECORDED`].
fn recorded(ctx: &Ctx, (block, hash): (u64, alloy_primitives::B256)) {
    ctx.plane.state.set_cursor(ChainCursor { block, hash, first_block: PIN }).unwrap();
    ctx.plane.state.set_source_last(RECORDED, word(0x50, RECORDED), 0).unwrap();
    ctx.plane.shadow_scanned_upto.store(block, Ordering::Relaxed);
}

fn count(metric: &AtomicU64) -> u64 {
    metric.load(Ordering::Relaxed)
}

/// Where the engine stands: the follow cursor, the scan cursor and the
/// scan's watermark.
fn standing(ctx: &Ctx) -> (Option<u64>, u64, u64) {
    let cursor = ctx.plane.state.cursor().unwrap().unwrap();
    (ctx.plane.state.source_last_block().unwrap(), cursor.block, ctx.plane.shadow_scanned_upto.load(Ordering::Relaxed))
}

/// D25. Law: a V back from its exit dump resumes where it proves it is. V
/// stopped with the engine at source block 41,005,342 and V block
/// 41,005,040, and came back at its dumped head, 41,005,000, carrying the
/// stamp of the window to 41,005,300 landed when its blocks were scanned to
/// 41,004,996. The canary holds (the same instance), so nothing else says
/// it. The follow cursor is set back to 41,005,300 with the source's own
/// hash (the 42 lost blocks are composed again), the scan cursor and
/// watermark fall to 41,004,996 (every height above is scanned again, the
/// epoch's first block kept), the restore is counted and no epoch is: the
/// base did not move. The next pass finds V and the engine agreeing and
/// writes nothing.
#[tokio::test]
async fn a_restart_from_the_exit_dump_resumes_the_follow_and_the_scan_where_v_proves_they_are() {
    let stamp = Stamp { followed: CARRIED, scanned: SCANNED_THEN };
    let (source, fork) = (source().await, fork(DUMPED, Some(stamp)).await);
    let ctx = ctx("restored", &source, &fork);
    recorded(&ctx, (SCANNED, word(0x71, SCANNED)));

    check(&ctx, DUMPED).await.unwrap();
    assert_eq!(standing(&ctx), (Some(CARRIED), SCANNED_THEN, SCANNED_THEN), "what V proves, not what the engine remembered");
    assert_eq!(ctx.plane.state.source_last_hash().unwrap(), Some(word(0x50, CARRIED)), "the continuity anchor is the source's block");
    let cursor = ctx.plane.state.cursor().unwrap().unwrap();
    assert_eq!((cursor.hash, cursor.first_block), (word(0x70, SCANNED_THEN), PIN), "V's own block; the epoch's first block kept");
    assert_eq!((count(&ctx.follow_metrics.restores_total), count(&ctx.follow_metrics.epochs_total)), (1, 0), "a restore, not an epoch");
    assert_eq!(read_stamp(&fork.rpc()).await.unwrap(), Some(stamp), "V's stamp is what it carries: not rewritten");

    let writes = fork.count("anvil_setStorageAt");
    check(&ctx, DUMPED + 3).await.unwrap();
    assert_eq!(standing(&ctx), (Some(CARRIED), SCANNED_THEN, SCANNED_THEN), "the re-anchored records hold: an ordinary pass");
    assert_eq!((count(&ctx.follow_metrics.restores_total), fork.count("anvil_setStorageAt")), (1, writes));
}

/// D25. Law: the two losses are independent. A dump taken between a pass's
/// scan and its window loses the window alone: V still carries the scan
/// cursor's block, so the follow is set back to the stamp and the scan, its
/// watermark and the registry are left as they are (V may hold blocks the
/// scan has not walked, newer than the registry). A V that re-mined the
/// lost heights while the follow was idle loses its blocks alone: the
/// cursor's height carries another block, so the scan falls to the stamp's
/// height and the follow stays where both sides agree.
#[tokio::test]
async fn a_lost_window_and_lost_blocks_are_resumed_each_on_its_own() {
    let source = source().await;

    let fork_a = fork(SCANNED + 3, Some(Stamp { followed: CARRIED, scanned: SCANNED - 1 })).await;
    let window_only = ctx("window-only", &source, &fork_a);
    recorded(&window_only, (SCANNED, word(0x70, SCANNED)));
    check(&window_only, SCANNED + 3).await.unwrap();
    assert_eq!(standing(&window_only), (Some(CARRIED), SCANNED, SCANNED), "the follow alone");
    assert_eq!(count(&window_only.follow_metrics.restores_total), 1);

    let fork_b = fork(DUMPED + 60, Some(Stamp { followed: RECORDED, scanned: SCANNED_THEN })).await;
    let blocks_only = ctx("blocks-only", &source, &fork_b);
    recorded(&blocks_only, (SCANNED, word(0x71, SCANNED)));
    check(&blocks_only, DUMPED + 60).await.unwrap();
    assert_eq!(standing(&blocks_only), (Some(RECORDED), SCANNED_THEN, SCANNED_THEN), "the scan alone");
    assert_eq!(blocks_only.plane.state.source_last_hash().unwrap(), Some(word(0x50, RECORDED)));
    assert_eq!((count(&blocks_only.follow_metrics.restores_total), source.count("eth_getBlockByNumber")), (1, 1), "one source read: the lost window's anchor, in the first case");
}

/// D26. Law: nothing is resumed that V does not prove lost. A steady V the
/// engine has not stamped is stamped once with the engine's own record (an
/// unset watermark reads as the scan cursor) and is steady after; a stamp
/// ahead of the engine (the engine stopped between the stamp and its save)
/// moves nothing, and the window is the follow's to compose again; a stamp
/// naming a height above V's head is held to the head, one below the pin to
/// the pin.
#[tokio::test]
async fn a_steady_or_unstamped_v_is_left_where_it_is_and_the_stamp_is_held_to_vs_chain() {
    let (source, fork) = (source().await, fork(SCANNED, None).await);
    let ctx = ctx("steady", &source, &fork);
    recorded(&ctx, (SCANNED, word(0x70, SCANNED)));
    ctx.plane.shadow_scanned_upto.store(0, Ordering::Relaxed);

    check(&ctx, SCANNED).await.unwrap();
    assert_eq!(read_stamp(&fork.rpc()).await.unwrap(), Some(Stamp { followed: RECORDED, scanned: SCANNED }), "stamped with the engine's record");
    check(&ctx, SCANNED).await.unwrap();
    assert_eq!((fork.count("anvil_setStorageAt"), count(&ctx.follow_metrics.restores_total)), (1, 0), "stamped once; no restore");

    crate::window::reset::write_stamp(&fork.rpc(), Stamp { followed: RECORDED + 5, scanned: SCANNED }).await.unwrap();
    check(&ctx, SCANNED).await.unwrap();
    assert_eq!(standing(&ctx), (Some(RECORDED), SCANNED, 0), "a stamp ahead of the record moves nothing");
    assert_eq!(count(&ctx.follow_metrics.restores_total), 0);

    for (scanned, held) in [(SCANNED + 900, DUMPED), (PIN - 7, PIN)] {
        let restored = self::fork(DUMPED, Some(Stamp { followed: RECORDED, scanned })).await;
        let engine = self::ctx(&format!("held-{held}"), &source, &restored);
        recorded(&engine, (SCANNED, word(0x71, SCANNED)));
        check(&engine, DUMPED).await.unwrap();
        assert_eq!(standing(&engine), (Some(RECORDED), held, held), "the stamp's height, inside V's own blocks");
    }
}

/// D26. Law: a V on another base is never restored. The engine recorded
/// the epoch of another pin and V's cursor block is gone: that is the
/// canary's and the epoch rule's case, so this rule witnesses nothing,
/// moves nothing and counts nothing. An unstamped V that lost its blocks in
/// the recorded epoch proves no height: the scan falls to V's head, as the
/// parent driver's reset does, and the follow stays.
#[tokio::test]
async fn another_base_is_not_a_restore_and_an_unstamped_v_falls_to_its_head() {
    let (source, moved) = (source().await, fork(DUMPED, Some(Stamp { followed: CARRIED, scanned: SCANNED_THEN })).await);
    let elsewhere = ctx("another-base", &source, &moved);
    elsewhere.plane.state.set_epoch_pin(Some(PIN - 10)).unwrap();
    recorded(&elsewhere, (SCANNED, word(0x71, SCANNED)));
    check(&elsewhere, DUMPED).await.unwrap();
    assert_eq!(standing(&elsewhere), (Some(RECORDED), SCANNED, SCANNED), "left to the canary and the epoch rule");
    assert_eq!(count(&elsewhere.follow_metrics.restores_total), 0);

    let bare = fork(DUMPED, None).await;
    let unstamped = ctx("unstamped-lost", &source, &bare);
    recorded(&unstamped, (SCANNED, word(0x71, SCANNED)));
    check(&unstamped, DUMPED).await.unwrap();
    assert_eq!(standing(&unstamped), (Some(RECORDED), DUMPED, DUMPED), "no stamp: V's head, and the follow as recorded");
    assert_eq!(count(&unstamped.follow_metrics.restores_total), 1);
}

/// D26. Law: the windows V lost are the stamp's to say. Below the record,
/// the stamp's block is where the follow resumes; at it or ahead, nothing
/// is lost; with no record or no stamp, nothing is claimed.
#[test]
fn the_follow_resumes_at_the_stamp_only_when_it_is_below_the_record() {
    let stamp = |followed| Some(Stamp { followed, scanned: 0 });
    assert_eq!(carried(Some(RECORDED), stamp(CARRIED)), Some(CARRIED));
    assert_eq!(carried(Some(RECORDED), stamp(RECORDED)), None);
    assert_eq!(carried(Some(RECORDED), stamp(RECORDED + 1)), None);
    assert_eq!(carried(Some(RECORDED), None), None, "an unstamped V proves nothing");
    assert_eq!(carried(None, stamp(CARRIED)), None, "a follow not anchored yet has nothing to lose");
}
