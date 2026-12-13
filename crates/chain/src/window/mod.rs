//! The poll-window follower (`[engine.bundle] driver = "window"`): the fork
//! kept fresh from a public source read in windows.
//!
//! The fork starts as the source's state at the pin, and the driver
//! **follows** the source from there — the generic composer synthesizes a
//! BAL from the window's envelopes (txs, receipts, system txs), the declared
//! closures turn it into concrete keys, and the changed keys land under the
//! COW filter (devnet-owned keys are never clobbered). What the parent
//! follower supplies as a parent stream, this one supplies as poll windows;
//! the spine's seams make the two the same pipeline.
//!
//! This follower's own pieces: boot asserts, reset detection (the chain
//! instance's canary), the restart rule (a fork back from its own exit dump
//! resumes where it proves it is), the epoch rule, probes at the pin, the
//! steady-state scan, the source follow, the pool-drain miner and the named feeds (the
//! mirrored oracle words and the prints). The venues on top of a chain are
//! other units and reach it only through its `[chains]` row. Clocks: `block`
//! = the fork's height; `pin` = the fork base (a block number, not a clock —
//! the epoch key); `head` = the fork's own head; `source_head` = the follow
//! source's head (the live height the follow compares against — never the
//! fork's cursor).
mod ctx;
mod driver;
mod error;
mod feeds;
mod follow;
mod http;
mod metrics;
mod profile;
mod reset;
mod restore;
mod selftest;
pub(crate) mod service;
mod source;

pub(crate) use error::{Error, Result};


#[cfg(test)]
mod design_assertions {
    /// The Rust-for-Rustaceans pin: every public type is
    /// Send + Sync + Sized + Unpin by construction, asserted at compile time.
    fn is_normal<T: Send + Sync + Sized + Unpin>() {}

    #[test]
    fn public_types_are_normal() {
        is_normal::<crate::window::reset::PinCanary>();
        is_normal::<crate::window::profile::Wiring>();
        is_normal::<crate::window::profile::Deps>();
        is_normal::<crate::window::selftest::Targets>();
        is_normal::<crate::window::ctx::Ctx>();
        is_normal::<crate::window::metrics::WindowMetrics>();
        is_normal::<crate::window::http::StatusResponse>();
    }
}
