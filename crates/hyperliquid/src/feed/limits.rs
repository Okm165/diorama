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
/// histories one per 20 items. What a read can return at most, where its
/// request says, is [`weight::page_bound`].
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

    /// The most candles the venue serves at all: "Only the most recent 5000
    /// candles are available" (its info endpoint page, "Candle snapshot",
    /// read 2026-12-13).
    const CANDLES_SERVED: u64 = 5_000;

    /// The most rows of a windowed read: "Responses that take a time range
    /// will only return 500 elements or distinct blocks of data" (the same
    /// page, "Pagination").
    const WINDOW_ROWS: u64 = 500;

    /// The venue's funding interval: a rate is paid, and a `fundingHistory`
    /// row stamped, once an hour (observed 2026-12-13: rows a few
    /// milliseconds past each hour).
    const FUNDING_EVERY_MS: u64 = 3_600_000;

    /// The most items the venue's answer to the `info` request `body` of
    /// `kind` can carry, for the two market-wide histories whose request
    /// bounds its answer; `None` for every other kind (its answer's size is
    /// the venue's to choose, so what it costs is known only afterwards).
    ///
    /// A `candleSnapshot` carries at most one candle per interval of its
    /// window, both ends included (observed 2026-12-13: `endTime` includes a
    /// bar that opens at it), and never more than the venue serves; a
    /// `fundingHistory` at most one row an hour from `startTime` to `endTime`
    /// (`now_ms` when it gives none), and never more than a windowed page. A
    /// request the bound cannot be read from (no window, an interval the
    /// venue does not list) is bounded by the venue's page alone. Falsifier:
    /// an answer with more items than its bound, which the pass-through
    /// records and logs. Pure.
    #[must_use]
    pub fn page_bound(kind: &str, body: &serde_json::Value, now_ms: u64) -> Option<usize> {
        let per_window = |from: &serde_json::Value, to: Option<u64>, every_ms: Option<u64>| {
            let slots = every_ms.zip(from.as_u64()).zip(to).map(|((every, from), to)| to.saturating_sub(from) / every + 1);
            slots.unwrap_or(u64::MAX)
        };
        let rows = match kind {
            "candleSnapshot" => {
                let req = &body["req"];
                let every = req["interval"].as_str().and_then(crate::feed::candles::interval_ms);
                per_window(&req["startTime"], req["endTime"].as_u64(), every).min(CANDLES_SERVED)
            }
            "fundingHistory" => per_window(&body["startTime"], body["endTime"].as_u64().or(Some(now_ms)), Some(FUNDING_EVERY_MS)).min(WINDOW_ROWS),
            _ => return None,
        };
        usize::try_from(rows).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::weight::{extra, page_bound};
    use super::LIMITS;
    use diorama_market::meter::Meter;
    use serde_json::json;

    /// The tracked unit's follower reserve fits Hyperliquid's minute, as the
    /// boot checks it, and leaves the relays the rest: at it, a relayed read
    /// of the base weight is spaced two seconds apart (the pass-through's
    /// stated spacing).
    #[test]
    fn the_units_reserve_fits_hyperliquids_minute() {
        let unit = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/units/hyperliquid/unit.toml");
        let reserve = diorama_config::Unit::inspect(&unit).unwrap().0.venue.unwrap().source.reserve_per_minute;
        assert_eq!(LIMITS.check_reserve(reserve), Ok(()));
        let share = Meter::new(LIMITS, reserve).relay_share();
        assert_eq!(share, LIMITS.rest_per_minute - reserve);
        assert_eq!(60_000 * super::weight::HEAVY / share, 2_000, "one relay spacing at the unit's reserve");
        assert!(LIMITS.check_reserve(LIMITS.rest_per_minute + 1).is_err() && LIMITS.check_reserve(LIMITS.rest_per_minute).is_ok());
    }

    /// Law: a windowed history's request bounds its answer: one candle per
    /// interval with both ends included, one funding row an hour, each
    /// capped at the venue's page; a request the window cannot be read from
    /// is bounded by the page alone; a read with no window has no bound.
    #[test]
    fn a_windowed_history_is_bounded_by_its_request() {
        let candles = |interval: &str, from: u64, to: u64| json!({"type": "candleSnapshot", "req": {"coin": "BTC", "interval": interval, "startTime": from, "endTime": to}});
        assert_eq!(page_bound("candleSnapshot", &candles("1m", 0, 120_000), 0), Some(3), "the bars opened at 0, 60 s and 120 s");
        assert_eq!(page_bound("candleSnapshot", &candles("1m", 0, 119_999), 0), Some(2));
        assert_eq!(page_bound("candleSnapshot", &candles("1h", 0, 7_200_000), 0), Some(3));
        assert_eq!(page_bound("candleSnapshot", &candles("1m", 0, u64::MAX), 0), Some(5_000), "never more than the venue serves");
        assert_eq!(page_bound("candleSnapshot", &candles("2m", 0, 120_000), 0), Some(5_000), "an interval the venue does not list");
        assert_eq!(page_bound("candleSnapshot", &json!({"type": "candleSnapshot"}), 0), Some(5_000), "no window to read");
        assert_eq!(page_bound("candleSnapshot", &candles("1m", 120_000, 0), 0), Some(1), "an inverted window holds no more than one");

        let funding = |to: Option<u64>| json!({"type": "fundingHistory", "coin": "BTC", "startTime": 3_600_000, "endTime": to});
        assert_eq!(page_bound("fundingHistory", &funding(Some(10_800_000)), 0), Some(3));
        assert_eq!(page_bound("fundingHistory", &funding(None), 7_200_000), Some(2), "to now when it names no end");
        assert_eq!(page_bound("fundingHistory", &funding(Some(u64::MAX)), 0), Some(500), "never more than a windowed page");
        assert_eq!(page_bound("recentTrades", &json!({"type": "recentTrades", "coin": "BTC"}), 0), None);
        assert_eq!(page_bound("meta", &json!({"type": "meta"}), 0), None);
        assert_eq!((extra("candleSnapshot", 5_000), extra("fundingHistory", 500)), (83, 25), "the most either history can add");
    }
}
