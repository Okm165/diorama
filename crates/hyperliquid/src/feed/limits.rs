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

/// The per-endpoint REST weights, as the venue states them: `l2Book`,
/// `allMids`, `clearinghouseState`, `orderStatus`, `spotClearinghouseState`
/// and `exchangeStatus` weigh 2; `userRole` 60; every other documented `info`
/// request 20, and a history read more by what it returns: `candleSnapshot`
/// one per 60 candles, `recentTrades`, `fundingHistory` and the other listed
/// histories one per 20 items.
pub(crate) mod weight {
    /// `metaAndAssetCtxs`, `meta`, and every other info type.
    pub const HEAVY: u64 = 20;
    /// `l2Book`, `allMids`, `clearinghouseState`, `spotClearinghouseState`,
    /// `orderStatus`, `exchangeStatus`.
    pub const LIGHT: u64 = 2;

    /// An `info` request's base weight, by its `type`. Pure.
    #[must_use]
    pub fn base(kind: &str) -> u64 {
        match kind {
            "l2Book" | "allMids" | "clearinghouseState" | "orderStatus" | "spotClearinghouseState" | "exchangeStatus" => LIGHT,
            "userRole" => 60,
            _ => HEAVY,
        }
    }

    /// The weight an answer of `items` adds to a request of `kind`. Pure.
    #[must_use]
    pub fn extra(kind: &str, items: usize) -> u64 {
        let per = match kind {
            "candleSnapshot" => 60,
            "recentTrades" | "historicalOrders" | "userFills" | "userFillsByTime" | "fundingHistory" | "userFunding" | "nonUserFundingUpdates" | "twapHistory"
            | "userTwapSliceFills" | "userTwapSliceFillsByTime" | "delegatorHistory" | "delegatorRewards" | "validatorStats" => 20,
            _ => return 0,
        };
        u64::try_from(items / per).unwrap_or(u64::MAX)
    }
}
