//! A market's reference price, as a venue serves it to whoever keeps other
//! prices in step with it (`GET /control/references` of the venues' control
//! API; the pool keeper reads it). One row per market asked for, the venue
//! named nowhere: the reference is the price a pool is held to, the oracle
//! the price a chain's print follows.
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// One market's reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reference {
    /// The market, as the venue names it (`ETH`, `@166`, `xyz:SOXL`).
    pub market: String,
    /// The price a pool is held to: an asset-wide held price, else the live
    /// oracle, else the live mark — `None` when the venue has not heard the
    /// market within its staleness window (a silent venue is no reference).
    pub reference: Option<Decimal>,
    /// The asset's oracle (a perp-only hold is not the asset's): the price a
    /// chain's print follows.
    pub oracle: Option<Decimal>,
    /// Whether the venue heard the market's oracle within its staleness
    /// window: a publisher that stopped hearing its source must not vouch
    /// for the price (no heartbeat on a stale oracle).
    pub oracle_live: bool,
}
