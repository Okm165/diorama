//! `diorama-hyperliquid` — Hyperliquid on the shared market core: the adapter
//! a venue unit with `protocol = "hyperliquid"` runs.
//!
//! - its rules as data (`rules`) and its listing reader (`instruments`);
//! - its live source: `/info` snapshots and the websocket (`feed`);
//! - its wire: `/info`, `/exchange`, `/ws` and its own control routes (`api`,
//!   `wire`, `render`);
//! - its verbs over the shared engine (`sim`);
//! - its chain boundary on the gateway chain: system-address credits and
//!   CoreWriter actions (`bridge`);
//! - the venue as its process's control API drives it (`VenueControl`, on the
//!   API's state).
//!
//! The venue process (`diorama-venues`) starts it ([`service::start`]): the
//! planes, the tasks and the API, handing back the venue's `VenueControl` and
//! its own control routes.
mod api;
mod gateway;
mod error;
mod feed;
mod instruments;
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
        is_normal::<diorama_market::meter::Meter>();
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
        is_normal::<crate::gateway::Gateway>();
        is_normal::<crate::gateway::metrics::GatewayMetrics>();
        is_normal::<crate::wire::InfoRequest>();
        is_normal::<crate::wire::ClearinghouseState>();
        is_normal::<crate::wire::MetaAndAssetCtxs>();
        is_normal::<crate::wire::L2Book>();
        is_normal::<crate::wire::SpotMeta>();
    }
}
