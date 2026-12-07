//! `diorama-venue` — the HyperEVM chain unit's engine: the fork follower over
//! anvil V (until the two followers are one crate, `crates/chain`).
//!
//! V is a fork-mode anvil of HyperEVM (chain id 999): it starts as the source's
//! state at the pin, and the driver **follows** the public source from there —
//! the generic composer synthesizes a BAL from the window's envelopes (txs,
//! receipts, system txs), the declared closures turn it into concrete keys, and
//! the changed keys land on V under the same COW filter the Ethereum follower
//! uses (devnet-owned keys are never clobbered). What the Ethereum follower
//! supplies as a parent stream (one block per applied parent block, aligned
//! clocks), this one supplies as poll windows; the spine's seams make the two
//! the same pipeline.
//!
//! The substrate's half is delivered by the shared crates:
//!
//! - the devnet plane (`diorama-devnet`): the shadow registry (COW), the
//!   journal, the cursor state with `epoch_pin`, the admin surface, the
//!   chain-generic scanner, the probe runner, the declared closures;
//! - the anvil boundary (`diorama-anvil`): the typed client, the measured
//!   padding/batching rules, the trace flattening;
//! - the driver (this crate): boot asserts, reset detection, the epoch rule,
//!   probes-at-pin, the steady-state scan, and the source follow.
//!
//! The venues on top of this chain are another unit (`diorama-venues`), and
//! reach it only through its `[chains]` row. Clocks: `block` = the **V
//! height**; `pin` = V's fork base (a block number, not a clock — the epoch
//! key); `head` = the devnet chain's own head; `source_head` = the follow
//! source's head (the live HyperEVM height the follow compares against —
//! never V's cursor).
mod ctx;
mod driver;
mod error;
mod feeds;
mod follow;
mod http;
mod metrics;
mod profile;
mod reset;
mod selftest;
mod service;
mod source;

pub use error::{Error, Result};
/// The `/status` document's typed shape (the shared fields flattened beside
/// this profile's own).
pub use http::StatusResponse;
pub use service::main_entry;


#[cfg(test)]
mod design_assertions {
    /// The Rust-for-Rustaceans pin: every public type is
    /// Send + Sync + Sized + Unpin by construction, asserted at compile time.
    fn is_normal<T: Send + Sync + Sized + Unpin>() {}

    #[test]
    fn public_types_are_normal() {
        is_normal::<crate::reset::PinCanary>();
        is_normal::<crate::profile::Wiring>();
        is_normal::<crate::profile::Deps>();
        is_normal::<crate::selftest::Targets>();
        is_normal::<crate::ctx::Ctx>();
        is_normal::<crate::metrics::VenueMetrics>();
        is_normal::<crate::http::StatusResponse>();
    }
}
