//! `diorama-lighter` — the Lighter venue on the market core
//! (`diorama-market`): the same engine as the Hyperliquid venue, with
//! Lighter's rules, Lighter's market and Lighter's REST shapes. What differs
//! from Hyperliquid is data and this thin adapter:
//!
//! - [`rules`]: Lighter's rules as the core's data — every market margined
//!   by its own fractions, the waterfall of docs.lighter.xyz's Liquidations &
//!   LLP (<https://docs.lighter.xyz/trading/liquidations-and-llp-insurance-fund>);
//! - [`listing`]: `GET /api/v1/orderBookDetails` read as the core's
//!   instruments, and each market's funding parameters
//!   (<https://docs.lighter.xyz/api/orders/orderbookdetails>);
//! - [`market`]: the venue's market — a price plane under the core's
//!   [`diorama_market::market::Market`] and the price authority's
//!   [`diorama_market::authority::PriceHolder`];
//! - [`follow`]: the live source: Lighter's public REST market data (marks,
//!   index prices, order books) and the hourly funding rate derived from it
//!   (<https://docs.lighter.xyz/trading/funding>);
//! - [`state`], [`tx`], [`venue`]: the accounts Lighter keys by index, their
//!   nonces, the transactions `sendTx` executes and the orders they placed;
//! - [`wire`], [`render`], [`api`]: Lighter's REST shapes as its API
//!   reference gives them (<https://docs.lighter.xyz/api>), served;
//! - [`gateway`]: the Ethereum boundary on the fork — `ZkLighter.deposit`
//!   credits an account, a secure withdrawal becomes a pending balance
//!   `withdrawPendingBalance` pays after the L1 batch interval
//!   (<https://github.com/elliottech/lighter-contracts>).
//!
//! What Lighter's docs leave unsaid is named in `docs/market-core.md`
//! (Lighter: what is simulated), never invented here.
pub mod api;
#[cfg(test)]
mod api_tests;
pub mod error;
pub mod follow;
pub mod gateway;
pub mod listing;
pub mod market;
pub mod render;
pub mod rules;
pub mod service;
pub mod state;
pub mod tx;
pub mod venue;
pub mod wire;

pub use error::{Error, Result};

/// The venue's name in a request that names one (the price authority).
pub const VENUE: &str = "lighter";

/// Wall time, ms since the epoch: the venue's clock.
#[must_use]
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod design_assertions {
    /// Every public type is Send + Sync + Sized + Unpin by construction.
    fn is_normal<T: Send + Sync + Sized + Unpin>() {}

    #[test]
    fn public_types_are_normal() {
        is_normal::<crate::Error>();
        is_normal::<crate::market::LighterMarket>();
        is_normal::<crate::venue::Venue>();
        is_normal::<crate::state::LighterState>();
    }
}
