//! Laws of the applier's restart: what a T whose cursor does not hold can
//! prove, and where the applier resumes. The source and T are fake nodes
//! (`crate::fake_node`); the context is the tracked Ethereum unit's, its
//! state in a scratch directory.
use super::*;
use crate::fake_node::{word, Chain, FakeNode};
use alloy_primitives::B256;

/// The fork pin of every law here, and the source's head: a replay from the
/// pin would be 28,997 blocks, past the source's state window.
const PIN: u64 = 1_000;
const SOURCE_HEAD: u64 = 30_000;
/// The head T's dump kept, and the last parent block the engine applied
/// before T stopped: two blocks the dump does not have.
const DUMPED: u64 = 25_700;
const APPLIED: u64 = 25_702;

/// Source block `n`'s `prevRandao`: what the applier stamps on the T block
/// it mines in slot `n`.
fn randao(n: u64) -> B256 {
    word(0xaa, n)
}

/// The source: blocks from the pin to its head, each with its own
/// `prevRandao`.
async fn source() -> FakeNode {
    FakeNode::start(Chain::of(0x50, PIN..=SOURCE_HEAD, randao)).await
}

/// T forked at the pin with its own blocks up to `head`, the block at
/// height `n` mined in slot `slot(n)`.
async fn fork(head: u64, slot: impl Fn(u64) -> u64) -> FakeNode {
    let mut chain = Chain::of(0x70, PIN..=head, |n| randao(slot(n)));
    chain.pin = Some(PIN);
    FakeNode::start(chain).await
}

/// The applier's context over `source` and `fork`: the tracked Ethereum
/// unit, its state under a scratch directory named for the law.
fn ctx(law: &str, source: &FakeNode, fork: &FakeNode) -> Ctx {
    let unit = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/units/ethereum/unit.toml");
    let (mut cfg, _) = diorama_config::Unit::inspect(&unit).unwrap();
    let dir = std::env::temp_dir().join(format!("diorama-chain-{law}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let engine = cfg.engine.as_mut().unwrap();
    engine.state_dir = dir.clone();
    engine.journal.dir = dir.join("journal");
    let sources = diorama_config::Endpoints::parse([source.url.clone()]).unwrap();
    let ctx = Ctx::new(cfg, &sources, &fork.url).unwrap();
    ctx.plane.state.set_epoch_pin(Some(PIN)).unwrap();
    ctx
}

/// The engine's record as T's stop left it: the cursor at the last block it
/// mined (a block the dump does not have) and that parent block applied.
fn recorded_past_the_dump(ctx: &Ctx) {
    let cursor = ChainCursor { block: APPLIED, hash: word(0x71, APPLIED), first_block: PIN + 1 };
    ctx.plane.state.set_cursor(cursor).unwrap();
    ctx.plane.state.set_source_last(APPLIED, word(0x50, APPLIED), 0).unwrap();
}

fn applies(next: &Next) -> Option<u64> {
    match next {
        Next::Apply(n) => Some(*n),
        Next::AtHead { .. } | Next::Idle => None,
    }
}

fn count(metric: &std::sync::atomic::AtomicU64) -> u64 {
    metric.load(Ordering::Relaxed)
}

/// D16. Law: a restart from T's own dump resumes at the slot T's head
/// proves, with no gap pause and no replay from the pin. T stopped at
/// 25,702 and came back at its dumped head, 25,700, mined in slot 25,700:
/// the cursor's block is gone, which is a witnessed reset, but T is 24,700
/// blocks above its pin and its head carries parent 25,700's `prevRandao`.
/// The applier resumes at 25,700 (that parent's writes are applied again:
/// they are absolute), the cursor is re-anchored at T's block 25,699 with
/// the epoch's first block kept, the applied source block is 25,699, the
/// scan's watermark falls to T's head, and the next pass is an ordinary one.
#[tokio::test]
async fn a_restart_from_the_dump_resumes_at_the_slot_its_head_proves() {
    let (source, fork) = (source().await, fork(DUMPED, |n| n).await);
    let ctx = ctx("restored", &source, &fork);
    recorded_past_the_dump(&ctx);
    ctx.plane.shadow_scanned_upto.store(APPLIED, Ordering::Relaxed);

    let next = next_block(&ctx).await.unwrap();
    assert_eq!(applies(&next), Some(DUMPED), "resumed at the slot the head proves, not at the pin");
    assert!(!ctx.plane.is_gap_paused(), "4,298 blocks behind the follow head: inside the configured gap");
    let cursor = ctx.plane.state.cursor().unwrap().unwrap();
    assert_eq!((cursor.block, cursor.hash, cursor.first_block), (DUMPED - 1, word(0x70, DUMPED - 1), PIN + 1));
    assert_eq!(ctx.plane.state.source_last_block().unwrap(), Some(DUMPED - 1), "what T proves applied, not what the engine remembered");
    assert_eq!(ctx.plane.state.source_last_hash().unwrap(), Some(word(0x50, DUMPED - 1)));
    assert_eq!(ctx.plane.shadow_scanned_upto.load(Ordering::Relaxed), DUMPED, "the heights above the head are scanned again");
    assert_eq!((count(&ctx.follow_metrics.restores_total), count(&ctx.follow_metrics.epochs_total)), (1, 0), "a restore, not a rebase");
    assert_eq!(fork.count("anvil_setAutomine"), 0, "no start from the pin was announced");

    let again = next_block(&ctx).await.unwrap();
    assert_eq!(applies(&again), Some(DUMPED), "the re-anchored cursor holds: an ordinary pass");
    assert_eq!(count(&ctx.follow_metrics.restores_total), 1);
}

/// D16. Law: the state the missing rule left behind recovers the same way.
/// An engine that already dropped its cursor (it rebased a restored T and
/// has been held by the gap guard since) finds T above its pin with the
/// recorded epoch's pin, proves the slot from T's head, and resumes there on
/// its first pass, the epoch's first block set from the pin.
#[tokio::test]
async fn a_cursor_dropped_by_an_earlier_rebase_is_re_anchored_on_the_first_pass() {
    let (source, fork) = (source().await, fork(DUMPED, |n| n).await);
    let ctx = ctx("dropped", &source, &fork);
    ctx.plane.state.set_source_last(APPLIED, word(0x50, APPLIED), 0).unwrap();

    let next = next_block(&ctx).await.unwrap();
    assert_eq!(applies(&next), Some(DUMPED));
    let cursor = ctx.plane.state.cursor().unwrap().unwrap();
    assert_eq!((cursor.block, cursor.first_block), (DUMPED - 1, PIN + 1));
    assert!(!ctx.plane.is_gap_paused());
    assert_eq!(count(&ctx.follow_metrics.restores_total), 1);
}

/// D17. Law: a wiped restart still rebases from the pin. T re-forked at the
/// same pin has no block of its own (its head is the pin), so it proves no
/// slot: the epoch rule runs, the cursor is dropped and the start is the
/// pin's next block; 28,997 blocks behind the follow head is past the
/// source's state window, so the gap guard holds it. With the source 5,000
/// blocks past the pin the same start is applied.
#[tokio::test]
async fn a_wiped_restart_still_rebases_from_the_pin() {
    let (source, fork) = (source().await, fork(PIN, |n| n).await);
    let ctx = ctx("wiped", &source, &fork);
    recorded_past_the_dump(&ctx);

    let next = next_block(&ctx).await.unwrap();
    assert_eq!(applies(&next), None, "held by the gap guard");
    assert!(ctx.plane.is_gap_paused());
    assert!(ctx.plane.state.cursor().unwrap().is_none(), "the cursor is dropped");
    assert_eq!((count(&ctx.follow_metrics.epochs_total), count(&ctx.follow_metrics.restores_total)), (1, 0));

    source.chain().head = PIN + 5_000;
    let next = next_block(&ctx).await.unwrap();
    assert_eq!(applies(&next), Some(PIN + 1), "inside the window: the replay starts at the pin's next block");
}

/// Law: a start from the pin that repeats with nothing changed is announced
/// once. Held by the gap guard, three passes rebase once, set automine once
/// and search for nothing again; a T above its pin whose head proves no slot
/// (mined by hand: no parent's mark) is searched once, then not again until
/// its head moves.
#[tokio::test]
async fn a_start_from_the_pin_that_repeats_unchanged_is_announced_once() {
    let (source, fork) = (source().await, fork(PIN, |n| n).await);
    let ctx = ctx("repeated", &source, &fork);
    recorded_past_the_dump(&ctx);
    for _ in 0..3 {
        assert_eq!(applies(&next_block(&ctx).await.unwrap()), None);
    }
    assert_eq!(count(&ctx.follow_metrics.epochs_total), 1, "one rebase");
    assert_eq!(fork.count("anvil_setAutomine"), 1, "one announced start");

    let unmarked = self::fork(DUMPED, |_| 0).await;
    let ctx = self::ctx("unmarked", &source, &unmarked);
    ctx.plane.state.set_source_last(APPLIED, word(0x50, APPLIED), 0).unwrap();
    let reads = |node: &FakeNode| node.count("eth_getBlockByNumber");
    assert_eq!(applies(&next_block(&ctx).await.unwrap()), None, "nothing proven: the start is the pin, held by the gap guard");
    let searched = reads(&source);
    assert!(searched > 10_000, "the whole window was searched once: {searched}");
    for _ in 0..2 {
        assert_eq!(applies(&next_block(&ctx).await.unwrap()), None);
    }
    assert_eq!(reads(&source) - searched, 2, "later passes read the follow head only");
    assert_eq!((unmarked.count("anvil_setAutomine"), count(&ctx.follow_metrics.restores_total)), (1, 0));

    unmarked.chain().blocks.insert(DUMPED + 1, crate::fake_node::Marked { hash: word(0x70, DUMPED + 1), mix: randao(DUMPED) });
    unmarked.chain().head = DUMPED + 1;
    assert_eq!(applies(&next_block(&ctx).await.unwrap()), Some(DUMPED), "T's head moved: it is searched again, and now proves a slot");
}

/// Law: the slot is proven from T's head, wherever T's heights stand. A T
/// five blocks ahead of its parents (extra blocks in earlier slots) is at
/// height 25,705 in slot 25,700: the search starts no later than the block
/// after the last parent the engine recorded and finds it; with nothing
/// recorded it starts at T's own height. A T at its pin, or below it,
/// proves nothing and reads nothing.
#[tokio::test]
async fn the_slot_is_proven_from_the_heads_mark_not_from_its_height() {
    let source = source().await;
    let ahead = fork(DUMPED + 5, |n| n - 5).await;
    let restart = Restart { pin: PIN, head: DUMPED + 5, last: Some(APPLIED) };
    assert_eq!(proven_slot(&ahead.rpc(), &source.rpc(), restart).await.unwrap(), Some(DUMPED));
    assert_eq!(source.count("eth_getBlockByNumber"), 4, "25,703 down to 25,700");
    let unrecorded = Restart { last: None, ..restart };
    assert_eq!(proven_slot(&ahead.rpc(), &source.rpc(), unrecorded).await.unwrap(), Some(DUMPED));

    let wiped = fork(PIN, |n| n).await;
    for head in [PIN, PIN - 1] {
        assert_eq!(proven_slot(&wiped.rpc(), &source.rpc(), Restart { pin: PIN, head, last: Some(APPLIED) }).await.unwrap(), None);
    }
    assert_eq!(wiped.count("eth_getBlockByNumber"), 0, "a T at its pin is not read");
}

/// The slots searched: newest first, from the earlier of T's height and the
/// block after the last recorded parent, down to the first block above the
/// pin, and never further back than the source's state window.
#[test]
fn the_slots_searched_are_bounded_by_the_head_the_record_the_pin_and_the_window() {
    let window = diorama_config::RETH_STATE_WINDOW_BLOCKS;
    let slots = |head, last| candidates(Restart { pin: PIN, head, last }).collect::<Vec<_>>();
    assert_eq!(slots(PIN + 3, Some(PIN + 9)), [PIN + 3, PIN + 2, PIN + 1], "no later than T's height, no earlier than the pin's next block");
    assert_eq!(slots(PIN + 9, Some(PIN + 1)), [PIN + 2, PIN + 1], "no later than the block after the last recorded parent");
    assert_eq!(slots(PIN + 2, None), [PIN + 2, PIN + 1]);
    let deep = slots(PIN + 3 * window, None);
    assert_eq!((deep.len() as u64, deep[0], *deep.last().unwrap()), (window, PIN + 3 * window, PIN + 2 * window + 1), "one state window, ending at the head");
}

/// The applier at parent `at` on a healthy T, its follow anchor naming a
/// hash the source no longer has at that height, the source's finalized head
/// at `finalized`.
async fn conflicting_anchor(law: &str, at: u64, finalized: u64) -> (Ctx, FakeNode) {
    let (source, fork) = (source().await, fork(at, |n| n).await);
    source.chain().finalized = Some(finalized);
    let ctx = ctx(law, &source, &fork);
    let cursor = ChainCursor { block: at, hash: word(0x70, at), first_block: PIN + 1 };
    ctx.plane.state.set_cursor(cursor).unwrap();
    ctx.plane.state.set_source_last(at, word(0x51, at), 1_700_000_000).unwrap();
    (ctx, source)
}

/// D11. Law: the applier's reaction to a source reorg, soft or final, is one
/// reaction. The follow anchor names a hash the source no longer has at that
/// height: the reorg is counted, the anchor (block, hash and time) is
/// cleared so the next pass makes no claim, and the applier carries on with
/// the next parent block on the source's branch, neither halted nor paused.
/// An anchor above the source's finalized head (a soft reorg) and one below
/// it (a conflicting final anchor) are met alike: the rule reads no finality
/// and the devnet does not refuse (`diorama_devnet::state::reorged`).
#[tokio::test]
async fn the_applier_counts_a_reorg_clears_its_anchor_and_carries_on_soft_or_final() {
    for (law, finalized) in [("soft-reorg", DUMPED - 64), ("final-conflict", DUMPED + 64)] {
        let (ctx, source) = conflicting_anchor(law, DUMPED, finalized).await;
        let below_finality = source.rpc().block_by_tag("finalized", diorama_anvil::Txs::Hashes).await.unwrap().unwrap().header.number >= DUMPED;
        assert_eq!(below_finality, law == "final-conflict");

        let next = next_block(&ctx).await.unwrap();
        assert_eq!(applies(&next), Some(DUMPED + 1), "{law}: the next block on the source's branch");
        assert_eq!(count(&ctx.follow_metrics.reorgs_detected), 1, "{law}");
        assert_eq!((ctx.plane.state.source_last_block().unwrap(), ctx.plane.state.applied().unwrap()), (None, None), "{law}: the anchor is cleared whole");
        assert!(!ctx.plane.is_halted() && !ctx.plane.is_gap_paused(), "{law}: the follow does not refuse");
        assert_eq!(ctx.plane.state.cursor().unwrap().unwrap().hash, word(0x70, DUMPED), "{law}: the devnet's own chain is not rewritten");

        assert_eq!(applies(&next_block(&ctx).await.unwrap()), Some(DUMPED + 1));
        assert_eq!(count(&ctx.follow_metrics.reorgs_detected), 1, "{law}: with no anchor the next pass claims nothing");
    }
    let (ctx, _source) = conflicting_anchor("same-branch", DUMPED, DUMPED - 64).await;
    ctx.plane.state.set_source_last(DUMPED, word(0x50, DUMPED), 1_700_000_000).unwrap();
    assert_eq!(applies(&next_block(&ctx).await.unwrap()), Some(DUMPED + 1));
    assert_eq!(count(&ctx.follow_metrics.reorgs_detected), 0, "the anchor's own branch is no reorg");
    assert_eq!(ctx.plane.state.source_last_block().unwrap(), Some(DUMPED));
}
