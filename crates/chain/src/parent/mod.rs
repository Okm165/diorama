//! The parent-block follower (`[engine.bundle] driver = "parent"`): keep the
//! fork's watch-list state fresh from a full node's EIP-7928 BALs and expose
//! a small admin surface. One fork, one source (the full node).
//!
//! The fork starts as the node's state at the pin, and the applier
//! **applies** the parent's blocks from there — the node's native BALs (the
//! trace rung for a block that carries none), the declared watch-list turned
//! into concrete keys, the changes landed under the COW filter (devnet-owned
//! keys are never clobbered), the fork's clock aligned to the applied parent
//! block. What the window follower supplies as poll windows, this one
//! supplies as one parent block per applied block; the spine's seams make the
//! two the same pipeline.
//!
//! This follower's own pieces: boot asserts, reset detection (the cursor's
//! hash), the epoch rule, the per-block probes, the steady-state apply, the
//! shadow scan, the source-sync top-up from the consensus client, and the
//! feed bridge (the source's aggregators onto the fork's mock aggregators).
//! Clocks: `block` = the **parent height** (the applied source block);
//! `head` = the fork's head; `block_txs` = a count, not a clock; `age_ms` =
//! the feed bridge's confirmation-window age, not a clock.
mod adopt;
mod apply;
mod ctx;
mod driver;
mod error;
mod failing;
mod feed;
mod http;
mod metrics;
mod profile;
mod reserves;
mod reset;
mod selftest;
pub(crate) mod service;
mod source;
mod source_sync;

pub(crate) use error::Error;

#[cfg(test)]
mod design_assertions {
    /// The Rust-for-Rustaceans pin: every public type is
    /// Send + Sync + Sized + Unpin by construction, asserted at compile time.
    fn is_normal<T: Send + Sync + Sized + Unpin>() {}

    #[test]
    fn public_types_are_normal() {
        is_normal::<crate::parent::ctx::Ctx>();
        is_normal::<crate::parent::metrics::ParentMetrics>();
        is_normal::<crate::parent::feed::FeedBridge>();
        is_normal::<diorama_devnet::named_feeds::FeedStatus>();
        is_normal::<crate::parent::feed::FeedBridgeMetrics>();
        is_normal::<crate::parent::source_sync::beacon::BeaconClient>();
        is_normal::<crate::parent::source_sync::beacon::TopUpBody>();
        is_normal::<crate::parent::source_sync::beacon::BeaconBlock>();
        is_normal::<crate::parent::source_sync::engine_api::EngineClient>();
        is_normal::<crate::parent::source::NativeSource>();
        is_normal::<crate::parent::reset::CursorHash>();
        is_normal::<crate::parent::profile::Wiring>();
        is_normal::<crate::parent::profile::Deps>();
        is_normal::<crate::parent::selftest::Targets>();
        is_normal::<crate::parent::http::StatusResponse>();
    }
}
