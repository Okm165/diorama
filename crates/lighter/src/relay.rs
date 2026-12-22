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
//! - `GET /api/v1/fundings?market_id=&resolution=&start_timestamp=&end_timestamp=&count_back=`
//!   (`{"code":200,"resolution":"1h","fundings":[{timestamp,value,rate,direction}...]}`;
//!   resolution `1h` or `1d` only, Lighter's documented enum; recorded
//!   2026-12-13, `fixtures/fundings_eth_1h.json`)
//! - `GET /api/v1/funding-rates` (`{"code":200,"funding_rates":[{market_id,exchange,symbol,rate}...]}`,
//!   every venue's current rates; recorded 2026-12-13, an excerpt in
//!   `fixtures/funding_rates.json`)
//!
//! Why: a reader draws a venue's chart from the venue's own API (the consumer
//! indexes no candles), and on 2026-12-11 the sim answered 404 for both, so
//! every Lighter chart on the mirror was empty. The Hyperliquid sim relays its
//! venue's candles and trades the same way.
//!
//! The relay itself (the meter's relays' share, one cache, the stale answer
//! with its age, CloudFront's headers) is the one both sims share
//! (`diorama_follow::relay`): Lighter's relays get what the unit's follower
//! reserve (`[venue.source] reserve_per_minute`) leaves of the venue's
//! minute (`crate::follow::limits`, the unit's). What is Lighter's here: which markets
//! are relayed, which parameters a read must carry, which window the venue
//! itself refuses ([`runs_forward`]), the cache key ([`key`]: the URL the
//! read is forwarded as), how long an answer stays fresh (one period of its
//! resolution; a recent-trades answer one relay's spacing, a minute over the
//! share), and Lighter's 429.
use crate::error::{Error, INVALID_PARAM, INVALID_TIMESTAMPS};
use crate::market::LighterMarket;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use diorama_follow::relay::{Cache, Read};
use diorama_market::meter::Meter;
use reqwest::Url;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

/// A candle read's integer parameters, each required: the market, the
/// window's bounds and how many candles back. The bounds are the client's
/// native values in whatever unit it states them; the relay checks they are
/// integers and never converts, rounds or guesses their magnitude.
const WINDOW: [&str; 4] = ["market_id", "start_timestamp", "end_timestamp", "count_back"];

/// The relay: the real venue's base URL, the cache, and the upstream's meter.
pub struct Relay {
    market: Arc<LighterMarket>,
    http: reqwest::Client,
    base: Url,
    meter: Arc<Meter>,
    cache: Cache,
}

impl Relay {
    /// A relay to the venue at `base` for `market`'s listed markets,
    /// spending the relays' share of `meter`. Errors: a `base` that is not a
    /// URL.
    pub fn new(market: Arc<LighterMarket>, base: &str, meter: Arc<Meter>, timeout: Duration) -> crate::Result<Self> {
        let base = Url::parse(base.trim_end_matches('/')).map_err(|e| Error::Config { reason: format!("lighter relay: the venue's base {base}: {e}") })?;
        Ok(Self {
            market,
            http: reqwest::Client::builder().timeout(timeout).build()?,
            base,
            meter,
            cache: Cache::default(),
        })
    }

    /// Whether `params` names a market of the current listing.
    fn listed(&self, params: &BTreeMap<String, String>) -> bool {
        let (Some(id), Some(listing)) = (params.get("market_id").and_then(|id| id.parse::<u16>().ok()), self.market.listing()) else {
            return false;
        };
        listing.by_id(id).is_some()
    }

    /// The answer for the read forwarded as `url` (its own cache key, see
    /// [`key`]), fresh for `period_ms` of the sim's clock from `now_ms`
    /// (`diorama_follow::relay`). IO: the venue, once per miss the meter
    /// admits.
    async fn answer(&self, url: Url, period_ms: u64, now_ms: u64) -> Response {
        let read = Read { key: url.as_str().to_owned(), weight: 1, period_ms };
        let fetch = || async {
            match self.http.get(url).send().await {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    resp.bytes().await.ok().map(|body| (status, body))
                }
                Err(e) => {
                    tracing::warn!(error = %e, "lighter relay: the venue did not answer");
                    None
                }
            }
        };
        self.cache.answer(&self.meter, read, now_ms, fetch).await.response(now_ms, "application/json; charset=utf-8", too_many)
    }
}

/// Lighter's answer to an IP over its budget.
pub(crate) fn too_many() -> Response {
    let body = serde_json::json!({"code": 429, "message": "Too Many Requests"});
    (StatusCode::TOO_MANY_REQUESTS, axum::Json(body)).into_response()
}

/// A candle resolution's period in milliseconds (`1m`, `5m`, `1h`, `1d`,
/// `1w`...): how long the sim's cache holds an answer, never a unit of the
/// query's window. `None` for one Lighter does not name, or whose period does
/// not fit a `u64`. Pure.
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
    n.checked_mul(unit)
}

/// A read's query as the relay forwards it: each parameter named once (a
/// repeated name is ambiguous, whichever copy the venue would read), the
/// `integers` present and rewritten as canonical decimal integers (`0060` is
/// `60`), every other parameter carried as given. Errors: the name of the
/// first parameter that is repeated, absent or not an integer. Pure.
fn query(pairs: Vec<(String, String)>, integers: &[&str]) -> Result<BTreeMap<String, String>, String> {
    let mut params = BTreeMap::new();
    for (name, value) in pairs {
        if params.contains_key(&name) {
            return Err(name);
        }
        params.insert(name, value);
    }
    for name in integers {
        let value = params.get(*name).and_then(|v| v.parse::<u64>().ok()).ok_or_else(|| (*name).to_string())?;
        params.insert((*name).to_string(), value.to_string());
    }
    Ok(params)
}

/// The cache key of a read: the URL it is forwarded as, the venue's `base`,
/// its `path` and its `params` form-encoded in name order. The key's bytes
/// are exactly the request sent, so two reads share an answer only when they
/// ask the venue the same thing: the encoding escapes `&` and `=`, and names
/// are unique ([`query`]), so it is injective. The window's bounds are the
/// client's own values, never moved to a resolution's grid: rounded down to
/// the 60,000 ms of a `1m` period, the second-valued bounds a client sends
/// (1800000000, 1800000060, 1800000120) were one key, and the window
/// [1800000060, 1800000120) was answered with [1800000000, 1800000060)'s
/// candles. Order is normalized because a form query with unique names is
/// read by name, not position.
///
/// The unit of a window's bounds is the client's and stays the client's. The
/// venue reads them in seconds or in milliseconds and answers the same rows
/// either way (recorded 2026-12-13 for BTC at `1m`: `[1796947200,
/// 1796947380]` and the same instants in milliseconds, `count_back=3`, two
/// byte-identical answers, `fixtures/candles_btc_1m_seconds_window.json` and
/// `..._millis_window.json`; each row's `t` is in milliseconds whichever
/// was asked). The relay cannot tell which a client meant and does not
/// need to: each form is forwarded as written and is its own key, so the
/// two are two reads of the venue with equal answers, never one answer
/// reused across a unit the relay guessed. Pure.
fn key(base: &Url, path: &str, params: &BTreeMap<String, String>) -> Url {
    let mut url = base.clone();
    url.set_path(&format!("{}{path}", base.path().trim_end_matches('/')));
    url.query_pairs_mut().clear().extend_pairs(params);
    url
}

/// The read a client's `pairs` ask of `path`, checked: every parameter named
/// once, the market listed, the `integers` integers. Errors: Lighter's
/// invalid-param refusal naming the parameter.
fn checked(relay: &Relay, path: &str, pairs: Vec<(String, String)>, integers: &[&str]) -> Result<(Url, BTreeMap<String, String>), Error> {
    let params = query(pairs, integers).map_err(|name| Error::rejected_with(INVALID_PARAM, &name))?;
    if !relay.listed(&params) {
        return Err(Error::rejected_with(INVALID_PARAM, "market_id"));
    }
    Ok((key(&relay.base, path, &params), params))
}

/// Whether a checked candle read's window runs forward: its
/// `end_timestamp` past its `start_timestamp`. The venue refuses one that
/// does not with `22400` (`crate::error::INVALID_TIMESTAMPS`), so the relay
/// refuses it the same way, before the meter and the venue: an inverted
/// window as recorded, and an empty one (equal bounds) on the venue's own
/// wording, "end_timestamp must be greater than start_timestamp", which was
/// not itself recorded. Falsifier: the venue answering 200 to equal bounds.
/// Pure.
fn runs_forward(params: &BTreeMap<String, String>) -> bool {
    let bound = |name: &str| params.get(name).and_then(|value| value.parse::<u64>().ok());
    bound("end_timestamp") > bound("start_timestamp")
}

/// A candle history at `path` (trade or mark-price candles) at `now_ms`,
/// relayed for a listed market and cached for one period of its resolution.
/// Refused before anything is spent: a read the relay cannot state exactly
/// ([`checked`]), and a window the venue itself refuses ([`runs_forward`]).
async fn candle_history(relay: &Relay, path: &str, pairs: Vec<(String, String)>, now_ms: u64) -> Response {
    let (url, params) = match checked(relay, path, pairs, &WINDOW) {
        Ok(read) => read,
        Err(e) => return e.into_response(),
    };
    if !runs_forward(&params) {
        return Error::rejected(INVALID_TIMESTAMPS).into_response();
    }
    let Some(period) = params.get("resolution").and_then(|r| period_ms(r)) else {
        return Error::rejected_with(INVALID_PARAM, "resolution").into_response();
    };
    relay.answer(url, period, now_ms).await
}

/// `GET /api/v1/candles`, relayed for a listed market.
async fn candles(State(relay): State<Arc<Relay>>, Query(pairs): Query<Vec<(String, String)>>) -> Response {
    candle_history(&relay, "/api/v1/candles", pairs, crate::now_ms()).await
}

/// `GET /api/v1/markPriceCandles`, relayed for a listed market.
async fn mark_price_candles(State(relay): State<Arc<Relay>>, Query(pairs): Query<Vec<(String, String)>>) -> Response {
    candle_history(&relay, "/api/v1/markPriceCandles", pairs, crate::now_ms()).await
}

/// `GET /api/v1/recentTrades`, relayed for a listed market, cached for one
/// relay's spacing (60 s / the share).
async fn recent_trades(State(relay): State<Arc<Relay>>, Query(pairs): Query<Vec<(String, String)>>) -> Response {
    let url = match checked(&relay, "/api/v1/recentTrades", pairs, &["market_id"]) {
        Ok((url, _)) => url,
        Err(e) => return e.into_response(),
    };
    let period = 60_000 / relay.meter.relay_share().max(1);
    relay.answer(url, period, crate::now_ms()).await
}

/// `GET /api/v1/fundings`: a listed market's funding history, relayed and
/// cached for one period of its resolution. Lighter documents two
/// resolutions, `1h` and `1d`; any other is its `invalid param` refusal
/// (recorded 2026-12-13 for `5m`: 400, code 20001), given here before
/// anything is spent. QA found the mirror's funding routes answering 404.
async fn fundings(State(relay): State<Arc<Relay>>, Query(pairs): Query<Vec<(String, String)>>) -> Response {
    let (url, params) = match checked(&relay, "/api/v1/fundings", pairs, &WINDOW) {
        Ok(read) => read,
        Err(e) => return e.into_response(),
    };
    let period = match params.get("resolution").map(String::as_str) {
        Some(resolution @ ("1h" | "1d")) => period_ms(resolution),
        _ => None,
    };
    let Some(period) = period else {
        return Error::rejected_with(INVALID_PARAM, "resolution").into_response();
    };
    if !runs_forward(&params) {
        return Error::rejected(INVALID_TIMESTAMPS).into_response();
    }
    relay.answer(url, period, crate::now_ms()).await
}

/// `GET /api/v1/funding-rates`: every venue's current funding rates (no
/// parameters, no account), relayed and cached for one relay's spacing (60 s
/// / the share), as the recent trades are. A parameter the route does not
/// take is refused, never forwarded.
async fn funding_rates(State(relay): State<Arc<Relay>>, Query(pairs): Query<Vec<(String, String)>>) -> Response {
    if let Some((name, _)) = pairs.first() {
        return Error::rejected_with(INVALID_PARAM, name).into_response();
    }
    let mut url = key(&relay.base, "/api/v1/funding-rates", &BTreeMap::new());
    url.set_query(None);
    let period = 60_000 / relay.meter.relay_share().max(1);
    relay.answer(url, period, crate::now_ms()).await
}

/// The relay's routes, merged into the venue's API.
pub fn router(relay: Arc<Relay>) -> Router {
    Router::new()
        .route("/api/v1/candles", get(candles))
        .route("/api/v1/markPriceCandles", get(mark_price_candles))
        .route("/api/v1/recentTrades", get(recent_trades))
        .route("/api/v1/fundings", get(fundings))
        .route("/api/v1/funding-rates", get(funding_rates))
        .with_state(relay)
}

#[cfg(test)]
#[path = "relay_tests.rs"]
mod tests;
