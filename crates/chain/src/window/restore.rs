//! The restart rule: a V that came back from its own exit dump resumes where
//! it proves it is.
//!
//! V's pod restarts only from the dump anvil writes as it stops (`--state`,
//! no periodic dump; a run that ended without its dump is refused at boot),
//! and anvil answers its RPC while it writes that dump. What landed on V
//! after the dump was taken is gone when the pod is back: the follow windows
//! the engine composed in that time, and the blocks V mined in it. The
//! engine's own records still hold both (the follow cursor, the scan cursor
//! and watermark, the registry), and the chain-instance canary cannot tell:
//! its word is in the dump. Left alone, the follow carries on from a source
//! block V never received (a key only the lost windows wrote stays stale
//! until the source writes it again), and the heights V mines again are
//! never scanned (the devnet's writes in them are unmarked, and the next
//! window can overwrite them).
//!
//! The proof is V's own: the follow stamp ([`crate::window::reset::Stamp`]),
//! written to V after a window's last write and before the engine records
//! the window ([`stamp`]). A dump that holds a stamp holds every window up
//! to it and every block the scan had walked by then. Each pass reads it
//! ([`check`]):
//!
//! - **windows lost** (the stamp's source block is below the engine's follow
//!   cursor): the follow cursor is set back to the stamp's block, and the
//!   next windows compose from there (a window's writes are the source's
//!   latest values of the keys it touched, so composing one again is exact);
//! - **blocks lost** (V's block at the scan cursor is gone, or is another
//!   block): the reset is witnessed, the epoch rule reconciles the registry
//!   with the chain (the same pin: the devnet's recorded writes are applied
//!   again, those of the lost blocks among them; the journal of the lost
//!   blocks is dropped), and the scan cursor and watermark fall to the height
//!   the stamp names, so every height above it is scanned again.
//!
//! The two are independent: a dump taken between a pass's scan and its
//! window loses the window alone. The registry is reconciled only when
//! blocks were lost; while the scan cursor's block stands, V may hold blocks
//! the scan has not walked yet, whose writes are newer than the registry's.
//!
//! A V the engine has not stamped (an instance reconciled before the stamp
//! existed) proves nothing about the follow: it is stamped with the engine's
//! own record on the first pass, and lost blocks found before that fall back
//! to V's head, as the parent driver's reset does. A stamp ahead of the
//! engine (the engine stopped between the stamp and its own save) needs no
//! rule: the window is composed again. Falsifier: a V whose state holds a
//! stamp and not the writes of a window at or below it.
use crate::window::ctx::Ctx;
use crate::window::error::Result;
use crate::window::reset::{read_stamp, write_stamp, Stamp};
use diorama_devnet::engine::Engine as _;
use diorama_devnet::metrics::Registry as _;
use diorama_devnet::spine::ResetSignal;
use std::sync::atomic::Ordering;

/// Read what V carries and resume where it proves it is (see the module
/// docs). Called once per pass, after the canary held. IO: one storage read
/// and one block read of V; on a restart, the reads and writes of
/// [`resume`].
pub(crate) async fn check(ctx: &Ctx, head: u64) -> Result<()> {
    let stamp = read_stamp(&ctx.target_rpc).await?;
    let followed = ctx.plane.state.source_last_block()?;
    let lost = Lost {
        blocks: lost_blocks(ctx, head).await?,
        windows: carried(followed, stamp),
    };
    if lost.blocks.is_some() || lost.windows.is_some() {
        return resume(ctx, head, stamp, lost).await;
    }
    match (stamp, followed) {
        (None, Some(followed)) => self::stamp(ctx, followed).await,
        _ => Ok(()),
    }
}

/// What the engine recorded that V no longer carries.
struct Lost {
    /// The scan cursor's block is gone or is another block (the witness).
    blocks: Option<ResetSignal>,
    /// The last source block whose window V carries, when it is below the
    /// engine's follow cursor.
    windows: Option<u64>,
}

/// The source block the follow resumes after, when V carries fewer windows
/// than the engine recorded: the stamp's. `None` when V is at or ahead of
/// the record, and when either side has nothing to compare. Pure.
pub(crate) fn carried(followed: Option<u64>, stamp: Option<Stamp>) -> Option<u64> {
    let (followed, stamp) = (followed?, stamp?);
    (stamp.followed < followed).then_some(stamp.followed)
}

/// Whether V still carries the scan cursor's block: `None` when it does (or
/// there is no cursor), the witness when the block is above V's head or
/// carries another hash. IO: one block read of V.
async fn lost_blocks(ctx: &Ctx, head: u64) -> Result<Option<ResetSignal>> {
    let Some(cursor) = ctx.plane.state.cursor()? else {
        return Ok(None);
    };
    let found = if cursor.block > head {
        None
    } else {
        diorama_devnet::scan::block_hash(&ctx.target_rpc, cursor.block).await?
    };
    Ok((found != Some(cursor.hash)).then_some(ResetSignal::HashMismatch {
        block: cursor.block,
        expected: cursor.hash,
        found,
    }))
}

/// Resume a restored V. Tried only in the epoch the engine recorded: a V on
/// another base is the canary's and the epoch rule's case, never a restore.
/// IO: V's pin; for lost blocks the epoch rule's writes and one block read
/// of V; for lost windows one block read of the source; the state file.
async fn resume(ctx: &Ctx, head: u64, stamp: Option<Stamp>, lost: Lost) -> Result<()> {
    let pin = ctx.target_rpc.fork_block().await?;
    if pin.is_none() || ctx.plane.state.epoch_pin()? != pin {
        return Ok(());
    }
    let rescan_from = match lost.blocks {
        Some(signal) => Some(resume_scan(ctx, head, (stamp, pin), signal).await?),
        None => None,
    };
    if let Some(at) = lost.windows {
        let block = ctx.source_rpc.block_by_number(at, diorama_anvil::Txs::Hashes).await?;
        ctx.plane.state.set_source_last(at, block.header.hash, block.header.timestamp)?;
    }
    ctx.plane.save_state()?;
    ctx.follow_metrics.inc(&ctx.follow_metrics.restores_total);
    tracing::warn!(
        head,
        ?pin,
        carried = ?stamp,
        follow_resumes_after = ?lost.windows,
        rescan_from = ?rescan_from,
        "V came back from its own dump behind the engine's records: the engine resumes where V proves it is"
    );
    Ok(())
}

/// The lost blocks' half of [`resume`]: the witness, the registry reconciled
/// with the chain, and the scan cursor and watermark at the height the stamp
/// names (V's head for an unstamped V), never below the pin. Returns that
/// height.
async fn resume_scan(ctx: &Ctx, head: u64, (stamp, pin): (Option<Stamp>, Option<u64>), signal: ResetSignal) -> Result<u64> {
    ctx.plane.witness_reset(ctx.mirror.label(), signal);
    let at = stamp.map_or(head, |stamp| stamp.scanned.max(pin.unwrap_or(0)).min(head));
    ctx.plane.shadow_scanned_upto.fetch_min(at, Ordering::Relaxed);
    if let diorama_devnet::epoch::Epoch::Restored { restored } = ctx.epoch_rule(pin).await? {
        ctx.follow_metrics.add(&ctx.follow_metrics.restore_writes_total, restored as u64);
    }
    let anchor = ctx.target_rpc.block_by_number(at, diorama_anvil::Txs::Hashes).await?;
    diorama_devnet::state::advance_cursor(&ctx.plane.state, &anchor, at)?;
    Ok(at)
}

/// Stamp V with `followed`, the last source block whose window it now
/// carries, and the height the scan has walked to. The follow calls it after
/// a window's last write and before it records the window; the reconcile
/// calls it at the pin. IO: one storage write of V.
pub(crate) async fn stamp(ctx: &Ctx, followed: u64) -> Result<()> {
    // An unset watermark (a process that has not scanned yet) starts at the
    // scan cursor: the height the first scan resumes from.
    let scanned = match ctx.plane.shadow_scanned_upto.load(Ordering::Relaxed) {
        0 => ctx.plane.state.cursor()?.map_or(0, |cursor| cursor.block),
        mark => mark,
    };
    write_stamp(&ctx.target_rpc, Stamp { followed, scanned }).await?;
    Ok(())
}

#[cfg(test)]
#[path = "restore_tests.rs"]
mod tests;
