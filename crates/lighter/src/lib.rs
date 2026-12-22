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
//!   [`diorama_market::market::Market`];
//! - [`stream`]: the live source: Lighter's websocket (`/stream`) through the
//!   shared follower (`diorama_follow`): every perp's mark, index and
//!   published funding rate, and the order books someone needs;
//! - [`follow`]: Lighter's REST market data: the listing of every perp, and
//!   the reconciliation of a quote or a book the stream left stale;
//! - [`serve`]: the sim's own `/stream` to its clients (`order_book`,
//!   `market_stats`, `trade`), on the session both sims share;
//! - [`state`], [`tx`], [`venue`]: the accounts Lighter keys by index, their
//!   nonces, the transactions `sendTx` executes and the orders they placed;
//! - [`trades`]: the public trade record (`GET /api/v1/trades`), a
//!   liquidation's included;
//! - [`history`]: an account's deposit and withdrawal history, from the
//!   engine's transfer ledger the account plane writes;
//! - [`tokens`]: the read-only auth tokens the venue issues and accepts;
//! - [`wire`], [`render`], [`api`]: Lighter's REST shapes as its API
//!   reference gives them (<https://docs.lighter.xyz/api>), served;
//! - [`control`]: the venue as its process's control API drives it (the
//!   core's [`diorama_market::control::VenueControl`]);
//! - [`delay`]: the secure withdrawal's delay, the real venue's
//!   `withdrawalDelay` read and kept;
//! - [`gateway`]: the Ethereum boundary on the fork — `ZkLighter.deposit`
//!   credits an account, a secure withdrawal becomes a pending balance
//!   `withdrawPendingBalance` pays after the venue's withdrawal delay
//!   (<https://github.com/elliottech/lighter-contracts>).
//!
//! What Lighter's docs leave unsaid is named in `docs/market-core.md`
//! (Lighter: what is simulated), never invented here.
pub mod api;
pub mod account_all;
pub mod enforce;
pub mod assets;
pub mod control;
#[cfg(test)]
mod api_tests;
pub mod delay;
pub mod ecgfp5;
pub mod error;
pub mod follow;
pub mod gateway;
pub mod history;
pub mod listing;
pub mod market;
pub mod poseidon;
pub mod render;
pub mod relay;
pub mod rules;
pub mod serve;
pub mod service;
pub mod signature;
pub mod state;
pub mod stream;
pub mod tokens;
pub mod trades;
pub mod tx;
pub mod venue;
pub mod wire;

pub use error::{Error, Result};

/// The venue's clock: the processes' one wall clock.
pub use diorama_config::boot::now_ms;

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
