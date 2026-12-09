//! The devnet's own blocks, handled before the parent's diffs land: mine the
//! pending txs in their own block (the gas-estimate safeguard), mark their
//! writes devnet-owned (the COW filter's input), and walk them with the
//! shared scanner.
use super::Slot;
use crate::parent::ctx::Ctx;
use crate::parent::error::Result;
use alloy_rpc_types_eth::Header;
use diorama_config::bundle::ClockPolicy;
use diorama_devnet::engine::Engine as _;
use std::sync::atomic::Ordering;

/// Step 0 of one apply: the prepend rule's mine, then mark the devnet's own
/// writes — the COW filter reads the marks, and the parent's diff must not
/// overwrite the devnet's state. Returns whether the slot's block was mined.
pub(super) async fn prepend_and_mark(ctx: &Ctx, n: u64, header: &Header) -> Result<Slot> {
    let slot = match ctx.mirror.policies().prepend_rounds {
        Some(rounds) => prepend_devnet_txs(ctx, (n, header), rounds).await?,
        None => Slot::Open,
    };
    mark_own_writes(ctx).await?;
    Ok(slot)
}

/// Prepend rule (plan, "Prepend rules"): mine the devnet's pending txs in
/// their own block *before* this parent's diffs land. Then the parent's block
/// on T carries only the parent's effects, and a devnet tx executes against
/// the same state its gas was estimated on (measured: anvil's auto-gas for
/// `eth_sendTransaction` came out ~5% short when the diffs landed between
/// estimate and execution, so the tx ran out of gas). Bounded loop: a tx that
/// arrives *while* this apply is writing diffs would otherwise be mined
/// together with them, executing against a state its gas was never estimated
/// on (measured: an Aave borrow estimated pre-diff came out ~5% short and
/// reverted). The block is the slot's own, in the parent's context at the
/// wall clock (`super::align_context`): with a budget of one round (the
/// unit's `prepend_rounds`) a slot has one block, as the parent chain's does,
/// and a tx arriving later waits for the next slot. Each further round is
/// one more block in the slot.
async fn prepend_devnet_txs(ctx: &Ctx, (n, header): (u64, &Header), rounds_max: u8) -> Result<Slot> {
    let target_rpc = &ctx.target_rpc;
    let mut slot = Slot::Open;
    for round in 1..=rounds_max {
        // The slot's context, set before the pool check: a pool that is
        // empty leaves it for the applied block, which sets its own again.
        if ctx.mirror.policies().clock == ClockPolicy::AlignToSource {
            super::align_context(ctx, header).await?;
        }
        let pending = match target_rpc.mine_pending().await {
            Ok(diorama_anvil::Mined::Block { pending }) => pending,
            Ok(diorama_anvil::Mined::Empty) => return Ok(slot),
            Err(e) => {
                // The prepend is a gas-estimate safeguard; a txpool fault skips
                // it (named here, bounded: the next apply tries again).
                tracing::debug!(block = n, error = %e, "prepend skipped: txpool unavailable");
                return Ok(slot);
            }
        };
        slot = Slot::Mined;
        tracing::info!(block = n, pending, round, "mined devnet txs in the slot's block, before the parent diffs");
    }
    Ok(slot)
}

/// Mark the devnet's own writes *before* the parent's are filtered. The scan
/// used to run only after `write_and_mine`, which left a hole with two shapes:
/// a devnet tx the prepend mined in *this* pass is written before the parent's
/// writes are applied with the *previous* pass's marks — deterministic
/// clobbering when the parent block wrote the same key (a pool's `slot0` is
/// written by essentially every block); and a block the harness mined
/// out-of-band waits for the shadow loop's next tick, so a parent apply
/// landing in that window clobbers it too. A scan fault holds the apply —
/// writing on stale marks is exactly the clobber this prevents.
pub(crate) async fn mark_own_writes(ctx: &Ctx) -> Result<()> {
    let watermark = ctx.plane.shadow_scanned_upto.load(Ordering::Relaxed);
    scan_own_blocks(ctx, watermark).await
}

/// Scan T's blocks from `from` up to the current head (the apply's own devnet
/// blocks included). Anchored at the pin like every scan: a re-pin mid-apply
/// must not walk the source's blocks.
pub(super) async fn scan_own_blocks(ctx: &Ctx, from: u64) -> Result<()> {
    let now = ctx.target_rpc.block_number().await?;
    let pin = ctx.target_rpc.fork_block().await?.unwrap_or(0);
    let from = diorama_devnet::scan::scan_anchor(from, pin);
    let walk = diorama_devnet::scan::scan_range(&ctx.plane, &ctx.target_rpc, from, now).await?;
    ctx.record_scan(&walk);
    Ok(())
}
