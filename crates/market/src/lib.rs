//! `diorama-market` — the market core every simulated venue shares.
//!
//! The mirror simulates perp venues (Hyperliquid today, Lighter next) from
//! one engine; what differs between them is data and a thin adapter, not
//! code. This crate holds the part of that engine that is already
//! venue-agnostic and pure:
//!
//! - [`control`]: a venue as its own control API drives it (price holds,
//!   probes, metrics, a deal, a reset), implemented by each adapter;
//! - [`reference`]: a market's reference price, read off a venue's plane;
//! - [`engine`]: one venue's simulated accounts — the matching lane,
//!   funding, the liquidation ladder, the tick — over its market and rules;
//! - [`rules`]: a venue's rules as closed data — its margin schedule, the
//!   floor a transfer must leave, its liquidation ladder, its fees;
//! - [`instrument`]: what the engine knows about one market, and a
//!   collateral scope's listing of them;
//! - [`meter`]: one upstream IP's request budget at a venue (REST and
//!   websocket), shared by the follower and the relays;
//! - [`margin`]: maintenance tiers, the requirement of a notional, the
//!   liquidation price of a leg, the zero price of a liquidation close;
//! - [`money`]: checked arithmetic, every fault named;
//! - [`side`]: the side an order takes and the direction a position holds;
//! - [`signer`]: the replay rule a signer's nonces are held to;
//! - [`book`]: an order book as the engine reads it, and the levels the
//!   engine's own orders took;
//! - [`plane`]: one venue's price plane — the followed values with the
//!   scenario's owned values on top;
//! - [`moment`]: the mirror moment, the live values held until the followed
//!   chains have applied their time (a mirror's only; off unless named);
//! - [`premium`]: a funding rate derived from the book's premium over the
//!   index (Lighter's);
//! - [`market`]: a venue's market as the engine reads it (its plane and its
//!   listing), implemented by each venue's adapter;
//! - [`mode`]: how a position and an account are margined;
//! - [`hold`]: a held price's provenance in the price plane;
//! - [`id`]: an account's identity, whatever key its venue uses;
//! - [`scope`]: a collateral scope (one clearinghouse of an account);
//! - [`text`]: decimal text as the engine persists and serves it;
//! - [`view`]: an account's figures, venue-neutral, for each venue's wire
//!   to render.
//!
//! Nothing here does IO, reads a clock or names a venue: time is handed in,
//! and each venue's adapter (`diorama-venue` for Hyperliquid) supplies its
//! [`rules::Rules`] instance and its live source, served API and chain
//! boundary. `docs/market-core.md` names the concepts and the order of the
//! moves that bring the rest of the engine here.
pub mod book;
pub mod control;
pub mod engine;
pub mod error;
pub mod hold;
pub mod id;
pub mod instrument;
pub mod margin;
pub mod meter;
pub mod market;
pub mod mode;
pub mod moment;
pub mod money;
pub mod plane;
pub mod premium;
pub mod reference;
pub mod rules;
pub mod scope;
pub mod side;
pub mod signer;
pub mod text;
pub mod view;

pub use error::{Error, Refusal, Result};

#[cfg(test)]
mod purity {
    /// The core takes no dependency that does IO: its manifest names pure
    /// crates only (a runtime, a transport or a store is an adapter's).
    #[test]
    fn the_core_depends_on_nothing_that_does_io() {
        let manifest = include_str!("../Cargo.toml");
        let section = manifest
            .split("[dependencies]")
            .nth(1)
            .and_then(|rest| rest.split("\n[").next())
            .expect("the manifest has a dependencies section");
        let names: Vec<&str> = section
            .lines()
            .filter_map(|line| line.split_once('=').map(|(name, _)| name.trim()))
            .filter(|name| !name.is_empty() && !name.starts_with('#'))
            .collect();
        assert_eq!(
            names,
            ["alloy-primitives", "rust_decimal", "serde", "serde_json", "thiserror", "tracing"],
            "a new dependency of the core must be pure (docs/market-core.md)"
        );
    }
}

#[cfg(test)]
mod design_assertions {
    /// Every public type is Send + Sync + Sized + Unpin by construction.
    fn is_normal<T: Send + Sync + Sized + Unpin>() {}

    #[test]
    fn public_types_are_normal() {
        is_normal::<crate::Error>();
        is_normal::<crate::rules::Rules>();
        is_normal::<crate::rules::Ladder>();
        is_normal::<crate::margin::MaintenanceTier>();
        is_normal::<crate::margin::ZeroPriceLeg>();
        is_normal::<crate::side::Side>();
        is_normal::<crate::hold::Hold>();
        is_normal::<crate::hold::JournalEntry>();
        is_normal::<crate::instrument::Registry>();
        is_normal::<crate::id::AccountId>();
        is_normal::<crate::scope::Scope>();
        is_normal::<crate::plane::PricePlane>();
        is_normal::<crate::book::Book>();
    }
}
