//! Lighter's public market-data reads the sim has no tape of its own for,
//! relayed from the real venue for the followed markets, at Lighter's paths,
//! with Lighter's parameters and bodies unchanged:
//!
//! - `GET /api/v1/candles?market_id=&resolution=&start_timestamp=&end_timestamp=&count_back=`
//!   (`{"code":200,"r":"1m","c":[{t,o,h,l,c,v,V,i}...]}`)
//! - `GET /api/v1/recentTrades?market_id=&limit=` (`{"code":200,"trades":[...]}`)
//!
//! Why: a reader draws a venue's chart from the venue's own API (the consumer
//! indexes no candles), and on 2026-12-11 the sim answered 404 for both, so
//! every Lighter chart on the mirror was empty. The Hyperliquid sim relays its
//! venue's candles and trades the same way.
//!
//! The budget: Lighter allows an IP [`crate::follow::SOURCE_PER_MINUTE`]
//! unauthenticated requests a rolling minute, and the follow loop is paced to
//! the unit's `source_requests_per_minute` of them. The relay spends only the
//! rest ([`share`]: 10 at the unit's 50), so however many readers ask, the
//! follow loop's requests and the relay's together stay inside the venue's
//! budget and the follow is never starved. An answer is cached by its market,
//! resolution and window (the window's timestamps on the resolution's grid)
//! and served from the cache while younger than one period of its resolution
//! (a recent-trades answer for one relay's spacing, 60 s / the share). Past
//! the share, a stale answer is served with its true age, or, with none,
//! Lighter's 429. The age is stated as the real venue's CDN states it:
//! `X-Cache: Hit from cloudfront` and `Age` (seconds) on a cached answer,
//! `X-Cache: Miss from cloudfront` on a fresh one; the body is never touched.
use crate::error::{Error, INVALID_PARAM};
use crate::market::LighterMarket;
use axum::extract::{Query, RawQuery, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// The relay's share of the source's budget: what the follow loop leaves of
/// Lighter's per-IP minute. Pure.
#[must_use]
pub fn share(follow_per_minute: u32) -> u32 {
    crate::follow::SOURCE_PER_MINUTE.saturating_sub(follow_per_minute)
}

/// One cached answer: the venue's status and body, and when it was read.
#[derive(Debug, Clone)]
struct Cached {
    status: u16,
    body: axum::body::Bytes,
    read_ms: u64,
}

/// The relay: the real venue's base URL, the cache, and the share's rolling
/// minute of spent requests.
pub struct Relay {
    market: Arc<LighterMarket>,
    http: reqwest::Client,
    base: String,
    share: u32,
    cache: Mutex<HashMap<String, Cached>>,
    spent: Mutex<VecDeque<u64>>,
}

impl Relay {
    /// A relay to the venue at `base` for `market`'s followed markets,
    /// spending at most `share` requests a rolling minute.
    pub fn new(market: Arc<LighterMarket>, base: &str, share: u32, timeout: Duration) -> crate::Result<Self> {
        Ok(Self {
            market,
            http: reqwest::Client::builder().timeout(timeout).build()?,
            base: base.trim_end_matches('/').to_string(),
            share,
            cache: Mutex::new(HashMap::new()),
            spent: Mutex::new(VecDeque::new()),
        })
    }

    /// Whether one more request to the source fits the share at `now_ms`,
    /// and if so, spends it. Pure but for the relay's own counter.
    fn spend(&self, now_ms: u64) -> bool {
        let mut spent = self.spent.lock().unwrap_or_else(PoisonError::into_inner);
        while spent.front().is_some_and(|t| now_ms.saturating_sub(*t) >= 60_000) {
            spent.pop_front();
        }
        if spent.len() >= self.share as usize {
            return false;
        }
        spent.push_back(now_ms);
        true
    }

    /// Whether `market_id` names a followed market of the current listing.
    fn followed(&self, market_id: Option<&String>) -> bool {
        let (Some(id), Some(listing)) = (market_id.and_then(|id| id.parse::<u16>().ok()), self.market.listing()) else {
            return false;
        };
        listing
            .by_id(id)
            .is_some_and(|listed| self.market.followed().contains(&listed.detail.symbol))
    }

    /// The answer for `path?query`, cached under `key` for `period_ms`: from
    /// the cache while fresh, else from the venue within the share, else the
    /// stale answer or Lighter's 429. IO: the venue, once per miss.
    async fn answer(&self, path: &str, query: &str, key: String, period_ms: u64) -> Response {
        let now = crate::now_ms();
        let cached = self.cache.lock().unwrap_or_else(PoisonError::into_inner).get(&key).cloned();
        if let Some(hit) = cached.as_ref().filter(|c| now.saturating_sub(c.read_ms) < period_ms) {
            return served(hit, now, true);
        }
        if self.spend(now) {
            match self.http.get(format!("{}{path}?{query}", self.base)).send().await {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    if let Ok(body) = resp.bytes().await {
                        let fresh = Cached { status, body, read_ms: now };
                        if status == 200 {
                            self.cache.lock().unwrap_or_else(PoisonError::into_inner).insert(key, fresh.clone());
                        }
                        return served(&fresh, now, false);
                    }
                }
                Err(e) => tracing::warn!(error = %e, path, "lighter relay: the venue did not answer"),
            }
        }
        match cached {
            Some(stale) => served(&stale, now, true),
            None => too_many(),
        }
    }
}

/// A cached or fresh answer, its age stated as the venue's CDN states it.
fn served(cached: &Cached, now_ms: u64, hit: bool) -> Response {
    let status = StatusCode::from_u16(cached.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut resp = (status, cached.body.clone()).into_response();
    let headers = resp.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"));
    headers.insert("x-cache", HeaderValue::from_static(if hit { "Hit from cloudfront" } else { "Miss from cloudfront" }));
    if hit {
        headers.insert(header::AGE, HeaderValue::from(now_ms.saturating_sub(cached.read_ms) / 1000));
    }
    resp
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

/// `GET /api/v1/candles`, relayed for a followed market.
async fn candles(State(relay): State<Arc<Relay>>, Query(params): Query<BTreeMap<String, String>>, RawQuery(query): RawQuery) -> Response {
    if !relay.followed(params.get("market_id")) {
        return Error::rejected_with(INVALID_PARAM, "market_id").into_response();
    }
    let Some(period) = params.get("resolution").and_then(|r| period_ms(r)) else {
        return Error::rejected_with(INVALID_PARAM, "resolution").into_response();
    };
    let key = key("/api/v1/candles", &params, period);
    relay.answer("/api/v1/candles", &query.unwrap_or_default(), key, period).await
}

/// `GET /api/v1/recentTrades`, relayed for a followed market, cached for one
/// relay's spacing (60 s / the share).
async fn recent_trades(State(relay): State<Arc<Relay>>, Query(params): Query<BTreeMap<String, String>>, RawQuery(query): RawQuery) -> Response {
    if !relay.followed(params.get("market_id")) {
        return Error::rejected_with(INVALID_PARAM, "market_id").into_response();
    }
    let period = 60_000 / u64::from(relay.share.max(1));
    let key = key("/api/v1/recentTrades", &params, period);
    relay.answer("/api/v1/recentTrades", &query.unwrap_or_default(), key, period).await
}

/// The relay's routes, merged into the venue's API.
pub fn router(relay: Arc<Relay>) -> Router {
    Router::new()
        .route("/api/v1/candles", get(candles))
        .route("/api/v1/recentTrades", get(recent_trades))
        .with_state(relay)
}

#[cfg(test)]
#[path = "relay_tests.rs"]
mod tests;
