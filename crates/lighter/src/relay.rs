//! Lighter's public market-data reads the sim has no tape of its own for,
//! relayed from the real venue for the listed markets, at Lighter's paths,
//! with Lighter's parameters and bodies unchanged:
//!
//! - `GET /api/v1/candles?market_id=&resolution=&start_timestamp=&end_timestamp=&count_back=`
//!   (`{"code":200,"r":"1m","c":[{t,o,h,l,c,v,V,i}...]}`)
//! - `GET /api/v1/markPriceCandles?market_id=&resolution=&start_timestamp=&end_timestamp=&count_back=&connect_opens=`
//!   (`{"code":200,"r":"1m","c":[{t,o,h,l,c,sc}...]}`; measured 2026-12-11,
//!   the venue's answer through CloudFront as the trade candles')
//! - `GET /api/v1/recentTrades?market_id=&limit=` (`{"code":200,"trades":[...]}`)
//!
//! Why: a reader draws a venue's chart from the venue's own API (the consumer
//! indexes no candles), and on 2026-12-11 the sim answered 404 for both, so
//! every Lighter chart on the mirror was empty. The Hyperliquid sim relays its
//! venue's candles and trades the same way.
//!
//! The relay itself (the meter's relays' share, one cache, the stale answer
//! with its age, CloudFront's headers) is the one both sims share
//! (`diorama_follow::relay`): at the unit's reserve of 50, Lighter's relays
//! get 10 of the IP's 60 requests a minute. What is Lighter's here: which
//! markets are relayed, the cache key (a request's parameters, the window's
//! timestamps on the resolution's grid), how long an answer stays fresh (one
//! period of its resolution; a recent-trades answer one relay's spacing,
//! 60 s / the share), and Lighter's 429.
use crate::error::{Error, INVALID_PARAM};
use crate::market::LighterMarket;
use axum::extract::{Query, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use diorama_follow::relay::{Cache, Read};
use diorama_market::meter::Meter;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

/// The relay: the real venue's base URL, the cache, and the upstream's meter.
pub struct Relay {
    market: Arc<LighterMarket>,
    http: reqwest::Client,
    base: String,
    meter: Arc<Meter>,
    cache: Cache,
}

impl Relay {
    /// A relay to the venue at `base` for `market`'s listed markets,
    /// spending the relays' share of `meter`.
    pub fn new(market: Arc<LighterMarket>, base: &str, meter: Arc<Meter>, timeout: Duration) -> crate::Result<Self> {
        Ok(Self {
            market,
            http: reqwest::Client::builder().timeout(timeout).build()?,
            base: base.trim_end_matches('/').to_string(),
            meter,
            cache: Cache::default(),
        })
    }

    /// Whether `market_id` names a market of the current listing.
    fn listed(&self, market_id: Option<&String>) -> bool {
        let (Some(id), Some(listing)) = (market_id.and_then(|id| id.parse::<u16>().ok()), self.market.listing()) else {
            return false;
        };
        listing.by_id(id).is_some()
    }

    /// The answer for `path?query`, cached under `key` for `period_ms`
    /// (`diorama_follow::relay`). IO: the venue, once per miss the meter
    /// admits.
    async fn answer(&self, path: &str, query: &str, key: String, period_ms: u64) -> Response {
        let now = crate::now_ms();
        let url = format!("{}{path}?{query}", self.base);
        let read = Read { key, weight: 1, period_ms };
        let fetch = || async {
            match self.http.get(url).send().await {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    resp.bytes().await.ok().map(|body| (status, body))
                }
                Err(e) => {
                    tracing::warn!(error = %e, path, "lighter relay: the venue did not answer");
                    None
                }
            }
        };
        self.cache.answer(&self.meter, read, now, fetch).await.response(now, "application/json; charset=utf-8", too_many)
    }
}

/// Lighter's answer to an IP over its budget.
fn too_many() -> Response {
    let body = serde_json::json!({"code": 429, "message": "Too Many Requests"});
    (StatusCode::TOO_MANY_REQUESTS, axum::Json(body)).into_response()
}

/// A candle resolution's period in milliseconds (`1m`, `5m`, `1h`, `1d`,
/// `1w`...); `None` for one Lighter does not name. Pure.
fn period_ms(resolution: &str) -> Option<u64> {
    let (n, unit) = resolution.split_at(resolution.find(|c: char| !c.is_ascii_digit())?);
    let n: u64 = n.parse().ok().filter(|n| *n > 0)?;
    let unit = match unit {
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        "w" => 604_800_000,
        _ => return None,
    };
    Some(n * unit)
}

/// The cache key of a request: its path and parameters in order, the window's
/// timestamps on the `period_ms` grid. Pure.
fn key(path: &str, params: &BTreeMap<String, String>, period_ms: u64) -> String {
    let mut key = path.to_string();
    for (name, value) in params {
        let value = match (name.as_str(), value.parse::<u64>()) {
            ("start_timestamp" | "end_timestamp", Ok(ms)) => (ms - ms % period_ms).to_string(),
            _ => value.clone(),
        };
        let _ = write!(key, "&{name}={value}");
    }
    key
}

/// A candle history at `path` (trade or mark-price candles), relayed for a
/// listed market and cached for one period of its resolution.
async fn candle_history(relay: &Relay, path: &str, params: &BTreeMap<String, String>, query: Option<String>) -> Response {
    if !relay.listed(params.get("market_id")) {
        return Error::rejected_with(INVALID_PARAM, "market_id").into_response();
    }
    let Some(period) = params.get("resolution").and_then(|r| period_ms(r)) else {
        return Error::rejected_with(INVALID_PARAM, "resolution").into_response();
    };
    let key = key(path, params, period);
    relay.answer(path, &query.unwrap_or_default(), key, period).await
}

/// `GET /api/v1/candles`, relayed for a listed market.
async fn candles(State(relay): State<Arc<Relay>>, Query(params): Query<BTreeMap<String, String>>, RawQuery(query): RawQuery) -> Response {
    candle_history(&relay, "/api/v1/candles", &params, query).await
}

/// `GET /api/v1/markPriceCandles`, relayed for a listed market.
async fn mark_price_candles(State(relay): State<Arc<Relay>>, Query(params): Query<BTreeMap<String, String>>, RawQuery(query): RawQuery) -> Response {
    candle_history(&relay, "/api/v1/markPriceCandles", &params, query).await
}

/// `GET /api/v1/recentTrades`, relayed for a listed market, cached for one
/// relay's spacing (60 s / the share).
async fn recent_trades(State(relay): State<Arc<Relay>>, Query(params): Query<BTreeMap<String, String>>, RawQuery(query): RawQuery) -> Response {
    if !relay.listed(params.get("market_id")) {
        return Error::rejected_with(INVALID_PARAM, "market_id").into_response();
    }
    let period = 60_000 / relay.meter.relay_share().max(1);
    let key = key("/api/v1/recentTrades", &params, period);
    relay.answer("/api/v1/recentTrades", &query.unwrap_or_default(), key, period).await
}

/// The relay's routes, merged into the venue's API.
pub fn router(relay: Arc<Relay>) -> Router {
    Router::new()
        .route("/api/v1/candles", get(candles))
        .route("/api/v1/markPriceCandles", get(mark_price_candles))
        .route("/api/v1/recentTrades", get(recent_trades))
        .with_state(relay)
}

#[cfg(test)]
#[path = "relay_tests.rs"]
mod tests;
