//! The apply's two scans of T's own blocks (the prepend's, before the
//! parent's writes; the inline one, after them) share one watermark, so each
//! devnet block is traced once.

use super::journal_and_scan;
use super::prepend::mark_own_writes;
use crate::fake_node::{Chain, FakeNode};
use crate::parent::ctx::Ctx;
use std::sync::atomic::Ordering;

const PIN: u64 = 100;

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
    Ctx::new(cfg, &sources, &fork.url).unwrap()
}

/// Law (2026-12-21: every devnet block of T was traced twice, ~100 ms apart,
/// e.g. 26680676 at 18:53:37.040 and .266): the apply reads T's head before
/// its prepend mines the slot's devnet block; the prepend's scan traces that
/// block, and the inline scan after the parent's writes must not trace it
/// again from the head read before it. The watermark the two share is where
/// a scan starts (plane.rs: 'so a block is traced once').
#[tokio::test]
async fn the_applys_two_scans_trace_each_devnet_block_once() {
    let source = FakeNode::start(Chain::of(0x50, PIN..=PIN + 1, |_| alloy_primitives::B256::ZERO)).await;
    let mut chain = Chain::of(0x70, PIN..=PIN + 1, |_| alloy_primitives::B256::ZERO);
    chain.pin = Some(PIN);
    chain.txs.insert(PIN + 1);
    let fork = FakeNode::start(chain).await;
    let ctx = ctx("traced-once", &source, &fork);
    ctx.plane.shadow_scanned_upto.store(PIN, Ordering::Relaxed);
    mark_own_writes(&ctx).await.unwrap();
    assert_eq!(fork.count("debug_traceTransaction"), 1, "the prepend's scan traces the slot's devnet block");
    journal_and_scan(&ctx, PIN + 1, &[]).await.unwrap();
    assert_eq!(fork.count("debug_traceTransaction"), 1, "the inline scan does not trace it again");
    assert_eq!(ctx.plane.shadow_scanned_upto.load(Ordering::Relaxed), PIN + 1);
}
