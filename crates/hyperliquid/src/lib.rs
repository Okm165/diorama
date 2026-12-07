//! `diorama-hyperliquid` — Hyperliquid on the shared market core: the adapter
//! a `[venue.<name>]` row with `protocol = "hyperliquid"` runs.
//!
//! - its rules as data (`rules`) and its listing reader (`instruments`);
//! - its live source: `/info` snapshots and the websocket (`feed`);
//! - its wire: `/info`, `/exchange`, `/ws` and the control API (`api`, `wire`,
//!   `render`);
//! - its verbs over the shared engine (`sim`);
//! - its chain boundary on the gateway chain: system-address credits and
//!   CoreWriter actions (`bridge`);
//! - the pool keeper's passes and the chain prints, which read its market
//!   plane in-process until the pool keeper is its own service (`arbitrage`,
//!   `print_sync`).
//!
//! The venues process (`diorama-venues`) starts it: [`service::open`] builds
//! the planes and hands back the venue's side of the price authority,
//! [`service::Opened::serve`] starts the tasks and the listeners over the
//! authority every venue of the process shares.
mod api;
mod arbitrage;
mod bridge;
mod error;
mod feed;
mod instruments;
mod print_sync;
mod render;
mod rules;
pub mod service;
mod sim;
mod wire;

pub use error::{Error, Result};

/// Wall-clock milliseconds (the wire's `time` fields and the sim clock's
/// base): the shared definition, bound once here so `crate::now_ms()` is the
/// one spelling at the call sites.
use diorama_config::boot::now_ms;

#[cfg(test)]
mod cross_venue_tests;

#[cfg(test)]
mod design_assertions {
    /// Every public type is Send + Sync + Sized + Unpin by construction,
    /// asserted at compile time.
    fn is_normal<T: Send + Sync + Sized + Unpin>() {}

    #[test]
    fn public_types_are_normal() {
        is_normal::<crate::feed::MarketFeed>();
        is_normal::<crate::feed::Overrides>();
        is_normal::<crate::feed::PriceOverride>();
        is_normal::<crate::feed::budget::Budget>();
        is_normal::<crate::feed::metrics::FeedMetrics>();
        is_normal::<crate::feed::rest::RestClient>();
        is_normal::<crate::feed::ws::WsClient>();
        is_normal::<crate::sim::Sim>();
        is_normal::<crate::sim::SimState>();
        is_normal::<crate::sim::metrics::SimMetrics>();
        is_normal::<crate::sim::DealClass>();
        is_normal::<crate::sim::AdvanceOutcome>();
        is_normal::<crate::sim::account::Account>();
        is_normal::<crate::sim::seed::AccountSeed>();
        is_normal::<crate::sim::account::Position>();
        is_normal::<crate::sim::account::Liquidation>();
        is_normal::<crate::api::ApiState>();
        is_normal::<crate::arbitrage::Arbitrageur>();
        is_normal::<crate::arbitrage::Fault>();
        is_normal::<crate::bridge::Bridge>();
        is_normal::<crate::bridge::metrics::BridgeMetrics>();
        is_normal::<crate::wire::InfoRequest>();
        is_normal::<crate::wire::ClearinghouseState>();
        is_normal::<crate::wire::MetaAndAssetCtxs>();
        is_normal::<crate::wire::L2Book>();
        is_normal::<crate::wire::SpotMeta>();
        is_normal::<crate::service::Opened>();
    }
}
