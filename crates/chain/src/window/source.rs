//! The venue profile's source facts: what the HL public RPC can serve
//! (measured 2026-10-24), declared once and audited at boot. The two read
//! shapes are the spine's, chosen in `profile.rs`: the pin guard
//! ([`diorama_devnet::source::PinnedSource`]) for the truth at the pin, and
//! the forward read ([`diorama_devnet::source::ForwardSource`]) for the
//! follow — the pool's latest state, never from a head behind one already
//! read from.
//!
//! The truth is the fork source **at the pin**: V's base state *is* the
//! source's state at that block, and the public source cannot serve history
//! (its `eth_call` returns the *latest* state — measured: V's fork at block N
//! differs from the source's answer at N, while V's state IS the source's
//! state at N). A read is therefore only exact while the source's head is
//! still the pin; once the source has advanced, the read is *refused* with
//! the numbers rather than silently returning a newer value (the "never hand
//! back a poisoned value" rule — the spine's guard).
//!
//! The registry is **not** a substitute: its `values` are the *devnet's*
//! latest writes (what a re-fork must restore), not the source's
//! before-state. The before-state lives in the **journal** (each engine write
//! records it) — so a selective hand-back could serve a key's *oldest*
//! journal entry, gated on the ring still covering the epoch
//! (`first_block + keep > head`). That slice is planned, not built: today the
//! refusal is fail-closed, and the wholesale hand-back is the epoch itself
//! (the re-pin's re-fork restores the source's whole state — measured: the
//! pin is seconds stale on a 1s-block source, so the selective window is only
//! reliable against a scratch/slow source).
use diorama_devnet::shared::Shared;
use diorama_devnet::source::{Capabilities, Capability, ForwardSource, PinnedSource, Source};
use diorama_devnet::state::StateFile;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

/// What the venue source's set serves, as its configured rows declare it:
/// no BAL, no traces, no proofs, no websocket JSON-RPC; system transactions
/// (Core→EVM completions) through `eth_getSystemTxsByBlockNumber` where a
/// node declares `system_txs` (the official RPC, measured 2026-10-24: their
/// receipts are null there), and listed in full blocks where a node
/// declares `system_txs_in_blocks` (the archive, measured 2026-12-13); the
/// composer prefers the blocks (`diorama_devnet::bal::SystemTxs::of`). Read
/// from the rows, never fixed here: a fixed declaration hid the archive's
/// capability from the composer (measured 2026-12-13 on a local V: the
/// official node still took 168 system-tx reads in two minutes).
pub(crate) fn declared(rpc: &diorama_anvil::Rpc) -> Capabilities {
    declared_by(rpc.pool().specs().iter().flat_map(|spec| spec.roles.iter().map(String::as_str)))
}

/// [`declared`] over the set's roles. Pure.
fn declared_by<'a>(roles: impl IntoIterator<Item = &'a str>) -> Capabilities {
    let roles: Vec<&str> = roles.into_iter().collect();
    let mut capabilities = Vec::new();
    for (role, capability) in [("system_txs", Capability::SystemTxs), ("system_txs_in_blocks", Capability::SystemTxsInBlocks)] {
        if roles.contains(&role) {
            capabilities.push(capability);
        }
    }
    Capabilities::of(capabilities)
}

/// The profile's truth source: the pin-guarded decorator over the raw reads
/// (the guard refuses once the source's head has moved past the pin).
pub(crate) fn pinned(rpc: Arc<diorama_anvil::Rpc>, pin: Arc<AtomicU64>) -> Arc<dyn Source> {
    let capabilities = declared(&rpc);
    Arc::new(PinnedSource::new(rpc, pin, capabilities))
}

/// The profile's follow source: the pool's latest state, read forward (the
/// pin guard would refuse the follow's reads; the floor it reads behind is
/// the cursor's, so it survives a restart).
pub(crate) fn follow(rpc: Arc<diorama_anvil::Rpc>, state: Shared<StateFile>) -> Arc<dyn Source> {
    let capabilities = declared(&rpc);
    Arc::new(ForwardSource::new(rpc, state, capabilities))
}

#[cfg(test)]
mod tests {
    use super::{declared_by, Capabilities, Capability};

    /// Law: the source declares what its rows declare, so the composer sees
    /// the archive's blocks: the HyperEVM set (the official node's
    /// `system_txs`, the archive's `system_txs_in_blocks`) declares both,
    /// and the composer then reads the blocks; the official node alone
    /// declares the method; a set claiming neither declares neither.
    #[test]
    fn the_source_declares_what_its_rows_declare() {
        let both = declared_by(["system_txs", "system_txs_in_blocks"]);
        assert_eq!(both, Capabilities::of([Capability::SystemTxs, Capability::SystemTxsInBlocks]));
        assert_eq!(
            diorama_devnet::bal::SystemTxs::of(both.has(Capability::SystemTxsInBlocks), both.has(Capability::SystemTxs)),
            diorama_devnet::bal::SystemTxs::FromBlocks
        );
        assert_eq!(declared_by(["system_txs"]), Capabilities::of([Capability::SystemTxs]));
        assert_eq!(declared_by([]), Capabilities::of(Vec::<Capability>::new()));
    }
}
