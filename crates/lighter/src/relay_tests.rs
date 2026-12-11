//! Laws of the market-data relay against a fake Lighter that serves a recorded
//! answer of the real one and counts the requests it is sent.
use super::*;
use axum::body::Body;
use axum::http::{header, HeaderValue, Request};
use std::sync::Mutex;
use tower::ServiceExt;

/// Real Lighter's answer for ETH (market 0), 1m candles, 2026-12-11
/// 08:00-08:10Z, `count_back=10`, recorded at 08:4xZ from
/// `https://mainnet.zklighter.elliot.ai/api/v1/candles`.
const CANDLES: &str = include_str!("fixtures/candles_eth_1m.json");
const WINDOW: &str = "market_id=0&resolution=1m&start_timestamp=1796976000000&end_timestamp=1796976600000&count_back=10";

/// A fake Lighter on a local port answering every candle request with the
/// recorded answer: its URL and the queries it was sent.
async fn fake_lighter() -> (String, Arc<Mutex<Vec<String>>>) {
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = seen.clone();
    let answer = |path: &'static str, log: Arc<Mutex<Vec<String>>>| {
        get(move |RawQuery(query): RawQuery| {
            let log = log.clone();
            async move {
                log.lock().unwrap().push(format!("{path}?{}", query.unwrap_or_default()));
                ([(header::CONTENT_TYPE, "application/json; charset=utf-8")], CANDLES)
            }
        })
    };
    let app = Router::new()
        .route("/api/v1/candles", answer("/api/v1/candles", log.clone()))
        .route("/api/v1/markPriceCandles", answer("/api/v1/markPriceCandles", log));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (url, seen)
}

/// The relay for ETH (followed, market 0) at the unit's share.
fn relay(url: &str) -> Arc<Relay> {
    let market = Arc::new(LighterMarket::memory(vec!["ETH".to_string()]));
    market.put_listing(crate::listing::tests::listing());
    let meter = Arc::new(Meter::new(crate::follow::LIMITS, 50));
    Arc::new(Relay::new(market, url, meter, Duration::from_secs(5)).unwrap())
}

async fn get_path(relay: &Arc<Relay>, uri: &str) -> (StatusCode, axum::http::HeaderMap, String) {
    let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let response = router(relay.clone()).oneshot(request).await.unwrap();
    let (status, headers) = (response.status(), response.headers().clone());
    let body = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, headers, String::from_utf8(body.to_vec()).unwrap())
}

/// Law: the sim's candle answer for a followed market is real Lighter's for
/// the same window, byte for byte, asked of the venue with the same
/// parameters; asked again within the resolution's period it comes from the
/// cache (`X-Cache: Hit from cloudfront`, an `Age`) without a second request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_followed_markets_candles_are_real_lighters_for_the_same_window() {
    let (url, seen) = fake_lighter().await;
    let relay = relay(&url);
    let (status, headers, body) = get_path(&relay, &format!("/api/v1/candles?{WINDOW}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, CANDLES, "the venue's answer, unchanged");
    assert_eq!(headers["x-cache"], "Miss from cloudfront");
    assert_eq!(*seen.lock().unwrap(), vec![format!("/api/v1/candles?{WINDOW}")], "the venue asked for the same window");
    let (_, again, body) = get_path(&relay, &format!("/api/v1/candles?{WINDOW}")).await;
    assert_eq!((body.as_str(), &again["x-cache"]), (CANDLES, &HeaderValue::from_static("Hit from cloudfront")));
    assert!(again.contains_key(header::AGE), "a cached answer states its age");
    assert_eq!(seen.lock().unwrap().len(), 1, "served from the cache");
    let (unfollowed, _, _) = get_path(&relay, &WINDOW.replace("market_id=0", "market_id=7").replace("market_id", "/api/v1/candles?market_id")).await;
    assert_eq!(unfollowed, StatusCode::BAD_REQUEST, "a market the sim does not follow is not relayed");
}

/// Law: a burst of candle requests never spends the follow loop's share of
/// Lighter's budget: 100 requests for distinct windows within a minute send
/// the venue at most the relays' share of the upstream's meter (60 − the
/// follower's 50 = 10), so the follower's 50 and the relays' stay inside the
/// venue's 60; past the share a request is answered from the cache or with
/// Lighter's 429, never sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_burst_of_candle_requests_never_spends_the_follows_share() {
    let (url, seen) = fake_lighter().await;
    let relay = relay(&url);
    for i in 0..100u64 {
        let start = 1_796_976_000_000 - i * 3_600_000;
        let uri = format!("/api/v1/candles?market_id=0&resolution=1m&start_timestamp={start}&end_timestamp={}&count_back=10", start + 600_000);
        let (status, _, _) = get_path(&relay, &uri).await;
        assert!(status == StatusCode::OK || status == StatusCode::TOO_MANY_REQUESTS, "{status}");
    }
    let sent = seen.lock().unwrap().len();
    assert_eq!(relay.meter.relay_share(), 10);
    assert!(sent <= 10, "the relay sent the venue {sent} requests in a minute, over its share of 10");
    assert_eq!(sent as u64 + 50, crate::follow::LIMITS.rest_per_minute, "the relay used its share, and the follow's 50 remain");
}

/// The resolution grid and the cache key: a window's timestamps on the
/// period, the other parameters as given.
#[test]
fn a_window_is_keyed_on_its_resolutions_grid() {
    assert_eq!(period_ms("1m"), Some(60_000));
    assert_eq!(period_ms("4h"), Some(14_400_000));
    assert_eq!(period_ms("1d"), Some(86_400_000));
    assert_eq!(period_ms("x"), None);
    let params = |end: u64| BTreeMap::from([("end_timestamp".to_string(), end.to_string()), ("market_id".to_string(), "0".to_string())]);
    assert_eq!(key("/c", &params(1_796_976_059_999), 60_000), key("/c", &params(1_796_976_000_001), 60_000));
    assert_ne!(key("/c", &params(1_796_976_060_000), 60_000), key("/c", &params(1_796_976_000_001), 60_000));
}

/// Law: mark-price candles are relayed as the trade candles are: the venue's
/// answer at its own path with the same parameters, cached for the
/// resolution's period (a second read within it is a hit, no request), and
/// a market Lighter does not list refused without asking the venue.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mark_price_candles_are_relayed_as_the_trade_candles() {
    let (url, seen) = fake_lighter().await;
    let relay = relay(&url);
    let uri = format!("/api/v1/markPriceCandles?{WINDOW}");
    let (status, headers, body) = get_path(&relay, &uri).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, CANDLES));
    assert_eq!(headers["x-cache"], "Miss from cloudfront");
    let (_, again, _) = get_path(&relay, &uri).await;
    assert_eq!(again["x-cache"], "Hit from cloudfront");
    let (status, _, _) = get_path(&relay, "/api/v1/markPriceCandles?market_id=999&resolution=1m&start_timestamp=0&end_timestamp=1&count_back=1").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(*seen.lock().unwrap(), [format!("/api/v1/markPriceCandles?{WINDOW}")], "one request, at the venue's path");
}
