//! Hyperliquid's per-IP request limits and its REST weights, as the venue
//! publishes them (<https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/rate-limits-and-user-limits>,
//! read 2026-12-11). They are a protocol's facts, not a deployment's knobs:
//! the follower's reserved share of them is the unit's
//! (`[venue.source] reserve_per_minute`). Every read the sim sends the venue
//! spends from one `diorama_market::meter::Meter` built from [`LIMITS`].
use diorama_market::meter::UpstreamLimits;

/// REST: 1,200 weight a minute per IP. Websocket: at most 10 connections, 30
/// new connections a minute, 1,000 subscriptions and 2,000 messages sent a
/// minute across every connection.
pub(crate) const LIMITS: UpstreamLimits = UpstreamLimits {
    rest_per_minute: 1_200,
    ws_connections: 10,
    ws_connects_per_minute: 30,
    ws_subscriptions: 1_000,
    ws_messages_per_minute: 2_000,
};

/// The per-endpoint REST weights: `l2Book`, `allMids`, `clearinghouseState`,
/// `orderStatus`, `spotClearinghouseState` and `exchangeStatus` weigh 2; every
/// other documented `info` request 20.
pub(crate) mod weight {
    /// `metaAndAssetCtxs`, `meta`, and every other info type.
    pub const HEAVY: u64 = 20;
    /// `l2Book`, `allMids`, `clearinghouseState`, `spotClearinghouseState`,
    /// `orderStatus`, `exchangeStatus`.
    pub const LIGHT: u64 = 2;
}
