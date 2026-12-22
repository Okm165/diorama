//! Laws of the market-data relay against a fake Lighter that serves a recorded
//! answer of the real one (or a row per window it is asked for) and counts the
//! requests it is sent.
use super::*;
use axum::body::Body;
use axum::extract::RawQuery;
use axum::http::{header, HeaderValue, Request};
use std::sync::Mutex;
use tower::ServiceExt;

/// Real Lighter's answer for ETH (market 0), 1m candles, 2026-12-11
/// 08:00-08:10Z, `count_back=10`, recorded at 08:4xZ from
/// `https://mainnet.zklighter.elliot.ai/api/v1/candles`.
const CANDLES: &str = include_str!("../fixtures/candles_eth_1m.json");
const WINDOW_QUERY: &str = "market_id=0&resolution=1m&start_timestamp=1796976000000&end_timestamp=1796976600000&count_back=10";
/// The same read as the relay forwards it: its parameters in name order.
const FORWARDED: &str = "count_back=10&end_timestamp=1796976600000&market_id=0&resolution=1m&start_timestamp=1796976000000";

/// The queries a fake venue was sent, `path?query` each.
type Seen = Arc<Mutex<Vec<String>>>;

/// A fake Lighter on a local port answering both candle paths with
/// `answer(query)`: its URL and the queries it was sent.
async fn fake_lighter_with(answer: fn(&str) -> String) -> (String, Seen) {
    let seen: Seen = Arc::default();
    let route = |path: &'static str, log: Seen| {
        get(move |RawQuery(query): RawQuery| {
            let log = log.clone();
            async move {
                let query = query.unwrap_or_default();
                log.lock().unwrap().push(format!("{path}?{query}"));
                ([(header::CONTENT_TYPE, "application/json; charset=utf-8")], answer(&query))
            }
        })
    };
    let app = Router::new()
        .route("/api/v1/candles", route("/api/v1/candles", seen.clone()))
        .route("/api/v1/markPriceCandles", route("/api/v1/markPriceCandles", seen.clone()))
        .route("/api/v1/fundings", route("/api/v1/fundings", seen.clone()))
        .route("/api/v1/funding-rates", route("/api/v1/funding-rates", seen.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (url, seen)
}

/// A fake Lighter answering every candle request with the recorded answer.
async fn fake_lighter() -> (String, Seen) {
    fake_lighter_with(|_| CANDLES.to_string()).await
}

/// A fake Lighter whose one candle per answer is stamped with the window's
/// `start_timestamp`, so two windows get two different rows.
async fn fake_lighter_by_window() -> (String, Seen) {
    fake_lighter_with(|query| {
        let start = query.split('&').find_map(|p| p.strip_prefix("start_timestamp=")).unwrap_or("none");
        format!(r#"{{"code":200,"r":"1m","c":[{{"t":{start}}}]}}"#)
    })
    .await
}

/// The relay for ETH (followed, market 0) at the unit's share.
fn relay(url: &str) -> Arc<Relay> {
    let market = Arc::new(LighterMarket::memory(vec!["ETH".to_string()]));
    market.put_listing(crate::listing::tests::listing());
    let meter = Arc::new(Meter::new(crate::follow::unit_limits(), 50));
    Arc::new(Relay::new(market, url, meter, Duration::from_secs(5)).unwrap())
}

async fn get_path(relay: &Arc<Relay>, uri: &str) -> (StatusCode, axum::http::HeaderMap, String) {
    let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let response = router(relay.clone()).oneshot(request).await.unwrap();
    read(response).await
}

async fn read(response: Response) -> (StatusCode, axum::http::HeaderMap, String) {
    let (status, headers) = (response.status(), response.headers().clone());
    let body = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, headers, String::from_utf8(body.to_vec()).unwrap())
}

/// A candle read's pairs as a client writes them.
fn pairs(query: &str) -> Vec<(String, String)> {
    query.split('&').map(|p| p.split_once('=').unwrap()).map(|(n, v)| (n.to_string(), v.to_string())).collect()
}

/// A candle read of market 0 at 1m, one candle back, for `[start, end)` as
/// the client states it.
fn window(start: u64, end: u64) -> Vec<(String, String)> {
    pairs(&format!("market_id=0&resolution=1m&start_timestamp={start}&end_timestamp={end}&count_back=1"))
}

/// The sim's clock, held for a law that must not see a period pass.
const NOW_MS: u64 = 1_800_000_000_000;

/// Law: the sim's candle answer for a followed market is real Lighter's for
/// the same window, byte for byte, asked of the venue with the same
/// parameters; asked again within the resolution's period it comes from the
/// cache (`X-Cache: Hit from cloudfront`, an `Age`) without a second request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_followed_markets_candles_are_real_lighters_for_the_same_window() {
    let (url, seen) = fake_lighter().await;
    let relay = relay(&url);
    let (status, headers, body) = get_path(&relay, &format!("/api/v1/candles?{WINDOW_QUERY}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, CANDLES, "the venue's answer, unchanged");
    assert_eq!(headers["x-cache"], "Miss from cloudfront");
    assert_eq!(*seen.lock().unwrap(), vec![format!("/api/v1/candles?{FORWARDED}")], "the venue asked for the same window");
    let (_, again, body) = get_path(&relay, &format!("/api/v1/candles?{WINDOW_QUERY}")).await;
    assert_eq!((body.as_str(), &again["x-cache"]), (CANDLES, &HeaderValue::from_static("Hit from cloudfront")));
    assert!(again.contains_key(header::AGE), "a cached answer states its age");
    assert_eq!(seen.lock().unwrap().len(), 1, "served from the cache");
    let (unfollowed, _, _) = get_path(&relay, &format!("/api/v1/candles?{}", WINDOW_QUERY.replace("market_id=0", "market_id=7"))).await;
    assert_eq!(unfollowed, StatusCode::BAD_REQUEST, "a market the sim does not follow is not relayed");
}

/// The recorded answer's own clock, read independently of the relay: every
/// candle's `t` lies on the 1m grid in milliseconds inside the window the
/// recording asked for, so that window's bounds were milliseconds. The
/// relay forwards whatever unit a client states; this is the venue's.
#[test]
fn the_recorded_answers_candles_are_stamped_in_milliseconds_inside_its_window() {
    let body: serde_json::Value = serde_json::from_str(CANDLES).unwrap();
    let stamps: Vec<u64> = body["c"].as_array().unwrap().iter().map(|c| c["t"].as_u64().unwrap()).collect();
    assert_eq!(stamps.len(), 10);
    assert!(stamps.iter().all(|t| (1_796_976_000_000..1_796_976_600_000).contains(t) && t % 60_000 == 0), "{stamps:?}");
}

/// Law: two adjacent one-minute windows stated in seconds,
/// [1800000000, 1800000060) and [1800000060, 1800000120), are two reads of
/// the venue with two answers, and the first asked again at the same instant
/// is a hit on its own answer: the window is keyed exactly, never on a
/// millisecond grid that folds both onto 1800000000.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adjacent_windows_in_seconds_are_two_reads_and_a_repeat_is_a_hit() {
    let (url, seen) = fake_lighter_by_window().await;
    let relay = relay(&url);
    let (first, second) = (window(1_800_000_000, 1_800_000_060), window(1_800_000_060, 1_800_000_120));
    let (_, miss, body) = read(candle_history(&relay, "/api/v1/candles", first.clone(), NOW_MS).await).await;
    assert_eq!((miss["x-cache"].to_str().unwrap(), body.as_str()), ("Miss from cloudfront", r#"{"code":200,"r":"1m","c":[{"t":1800000000}]}"#));
    let (_, miss, body) = read(candle_history(&relay, "/api/v1/candles", second, NOW_MS).await).await;
    assert_eq!((miss["x-cache"].to_str().unwrap(), body.as_str()), ("Miss from cloudfront", r#"{"code":200,"r":"1m","c":[{"t":1800000060}]}"#));
    let (_, hit, body) = read(candle_history(&relay, "/api/v1/candles", first, NOW_MS).await).await;
    assert_eq!((hit["x-cache"].to_str().unwrap(), body.as_str()), ("Hit from cloudfront", r#"{"code":200,"r":"1m","c":[{"t":1800000000}]}"#));
    assert_eq!(seen.lock().unwrap().len(), 2, "two misses, then a hit");
}

/// Law: trade and mark-price candles of the same window are two reads (two
/// paths, two keys); the same read written in another order is the same
/// read; two windows inside one minute's bucket are two reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paths_and_same_bucket_windows_stay_distinct_and_order_does_not_matter() {
    let (url, seen) = fake_lighter_by_window().await;
    let relay = relay(&url);
    let trade = window(1_800_000_000, 1_800_000_060);
    candle_history(&relay, "/api/v1/candles", trade.clone(), NOW_MS).await;
    let (_, mark, _) = read(candle_history(&relay, "/api/v1/markPriceCandles", trade.clone(), NOW_MS).await).await;
    assert_eq!(mark["x-cache"], "Miss from cloudfront", "a mark read is not a trade read");
    let reordered: Vec<_> = trade.iter().rev().cloned().collect();
    let (_, hit, _) = read(candle_history(&relay, "/api/v1/candles", reordered, NOW_MS).await).await;
    assert_eq!(hit["x-cache"], "Hit from cloudfront", "the same parameters in another order");
    let (_, bucket, body) = read(candle_history(&relay, "/api/v1/candles", window(1_800_000_001, 1_800_000_060), NOW_MS).await).await;
    assert_eq!((bucket["x-cache"].to_str().unwrap(), body.contains("1800000001")), ("Miss from cloudfront", true), "same minute bucket, another window");
    assert_eq!(seen.lock().unwrap().len(), 3);
}

/// Law: a read the relay cannot state exactly is refused with Lighter's
/// invalid-param code and never sent: a repeated parameter (the venue may
/// read either copy), a bound or count that is not an integer, a missing
/// bound, an unknown resolution.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_malformed_or_ambiguous_window_is_refused_and_never_sent() {
    let (url, seen) = fake_lighter_by_window().await;
    let relay = relay(&url);
    let mut repeated = window(1_800_000_000, 1_800_000_060);
    repeated.push(("start_timestamp".into(), "1800000060".into()));
    let malformed = [
        repeated,
        pairs("market_id=0&resolution=1m&start_timestamp=18e8&end_timestamp=1800000060&count_back=1"),
        pairs("market_id=0&resolution=1m&start_timestamp=-1&end_timestamp=1800000060&count_back=1"),
        pairs("market_id=0&resolution=1m&end_timestamp=1800000060&count_back=1"),
        pairs("market_id=0&resolution=1m&start_timestamp=1800000000&end_timestamp=1800000060&count_back=x"),
        pairs("market_id=0&resolution=1x&start_timestamp=1800000000&end_timestamp=1800000060&count_back=1"),
    ];
    for read_pairs in malformed {
        let (status, _, body) = read(candle_history(&relay, "/api/v1/candles", read_pairs.clone(), NOW_MS).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{read_pairs:?}");
        assert!(body.contains("20001"), "{body}");
    }
    assert!(seen.lock().unwrap().is_empty(), "nothing malformed reached the venue");
}

/// The key is the URL forwarded: parameters in name order, integers
/// canonical, every other value escaped, so a value carrying `&` or `=`
/// cannot pose as another parameter.
#[test]
fn the_key_is_the_forwarded_url_and_is_injective() {
    let base = Url::parse("http://venue.test/prefix").unwrap();
    let params = query(pairs("market_id=0060&resolution=1m&start_timestamp=1800000000&end_timestamp=1800000060&count_back=1"), &WINDOW).unwrap();
    let url = key(&base, "/api/v1/candles", &params);
    assert_eq!(url.as_str(), "http://venue.test/prefix/api/v1/candles?count_back=1&end_timestamp=1800000060&market_id=60&resolution=1m&start_timestamp=1800000000");
    let smuggled = BTreeMap::from([("a".to_string(), "1&b=2".to_string())]);
    let split = BTreeMap::from([("a".to_string(), "1".to_string()), ("b".to_string(), "2".to_string())]);
    assert_ne!(key(&base, "/p", &smuggled), key(&base, "/p", &split));
    assert_eq!(query(pairs("a=1&a=1"), &[]), Err("a".to_string()), "a repeat is refused even when equal");
}

/// The resolution's period is the cache's lifetime in milliseconds, checked:
/// a period past `u64` names no resolution.
#[test]
fn a_resolutions_period_is_checked_milliseconds() {
    assert_eq!(period_ms("1m"), Some(60_000));
    assert_eq!(period_ms("4h"), Some(14_400_000));
    assert_eq!(period_ms("1d"), Some(86_400_000));
    assert_eq!(period_ms("1w"), Some(604_800_000));
    assert_eq!(period_ms("x"), None);
    assert_eq!(period_ms("0m"), None);
    assert_eq!(period_ms("30500568904943w"), None, "overflows u64 milliseconds");
    assert_eq!(period_ms("99999999999999999999m"), None);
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
    assert_eq!(sent as u64 + 50, crate::follow::unit_limits().rest_per_minute, "the relay used its share, and the follow's 50 remain");
}

/// Law: mark-price candles are relayed as the trade candles are: the venue's
/// answer at its own path with the same parameters, cached for the
/// resolution's period (a second read within it is a hit, no request), and
/// a market Lighter does not list refused without asking the venue.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mark_price_candles_are_relayed_as_the_trade_candles() {
    let (url, seen) = fake_lighter().await;
    let relay = relay(&url);
    let uri = format!("/api/v1/markPriceCandles?{WINDOW_QUERY}");
    let (status, headers, body) = get_path(&relay, &uri).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, CANDLES));
    assert_eq!(headers["x-cache"], "Miss from cloudfront");
    let (_, again, _) = get_path(&relay, &uri).await;
    assert_eq!(again["x-cache"], "Hit from cloudfront");
    let (status, _, _) = get_path(&relay, "/api/v1/markPriceCandles?market_id=999&resolution=1m&start_timestamp=0&end_timestamp=1&count_back=1").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(*seen.lock().unwrap(), [format!("/api/v1/markPriceCandles?{FORWARDED}")], "one request, at the venue's path");
}

/// D14. Law (the venue's HTTP boundary): a cached answer is a hit while
/// younger than its resolution's period and is served stale, with its true
/// age, once it is older and the relays' share admits no read; the two differ
/// only in `Age` against the period (60 s at `1m`: 59 is a hit, 61 is stale).
/// With nothing cached the same refusal is Lighter's own 429, and a venue
/// that does not answer is a 502; neither is ever a candle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_answer_carries_its_true_age_and_an_unreachable_venue_is_a_502() {
    let (url, seen) = fake_lighter_by_window().await;
    let relay = relay(&url);
    let asked = window(1_800_000_000, 1_800_000_060);
    let served = |response| async {
        let (status, headers, body) = read(response).await;
        let header = |name: &str| headers.get(name).map(|v| v.to_str().unwrap().to_owned());
        (status, header("x-cache"), header("age"), body)
    };
    let fresh = served(candle_history(&relay, "/api/v1/candles", asked.clone(), NOW_MS).await).await;
    assert_eq!((fresh.0, fresh.1.as_deref(), fresh.2.as_deref()), (StatusCode::OK, Some("Miss from cloudfront"), None), "a miss has no age");
    let hit = served(candle_history(&relay, "/api/v1/candles", asked.clone(), NOW_MS + 59_999).await).await;
    assert_eq!((hit.1.as_deref(), hit.2.as_deref(), &hit.3), (Some("Hit from cloudfront"), Some("59"), &fresh.3), "inside the period");

    let later = NOW_MS + 61_500;
    let share = relay.meter.relay_share();
    assert_eq!((0..share).filter(|_| relay.meter.try_rest(1, diorama_market::meter::Class::Relay, later)).count() as u64, share, "the relays' share is spent");
    let stale = served(candle_history(&relay, "/api/v1/candles", asked, later).await).await;
    assert_eq!((stale.0, stale.1.as_deref(), stale.2.as_deref(), &stale.3), (StatusCode::OK, Some("Hit from cloudfront"), Some("61"), &fresh.3), "past the period: the same answer, its true age");
    assert_eq!(seen.lock().unwrap().len(), 1, "the venue was read once");
    let refused = served(candle_history(&relay, "/api/v1/candles", window(1_800_000_060, 1_800_000_120), later).await).await;
    assert_eq!((refused.0, refused.2.as_deref()), (StatusCode::TOO_MANY_REQUESTS, None), "nothing cached: Lighter's own refusal");
    assert!(refused.3.contains("Too Many Requests"), "{}", refused.3);

    let unreachable = self::relay("http://127.0.0.1:1");
    let down = served(candle_history(&unreachable, "/api/v1/candles", window(1_800_000_000, 1_800_000_060), NOW_MS).await).await;
    assert_eq!((down.0, down.1.as_deref(), down.3.as_str()), (StatusCode::BAD_GATEWAY, None, "the venue did not answer"));
}

/// Real Lighter's refusal of an inverted candle window, recorded 2026-12-13.
const INVERTED: &str = include_str!("../fixtures/candles_inverted_window_400.json");
/// Real Lighter's answers for BTC (market 1), 1m candles, 2026-12-11
/// 00:00-00:03Z, `count_back=3`, recorded 2026-12-13: the window stated in
/// seconds, and the same window stated in milliseconds.
const SECONDS_WINDOW: &str = include_str!("../fixtures/candles_btc_1m_seconds_window.json");
const MILLIS_WINDOW: &str = include_str!("../fixtures/candles_btc_1m_millis_window.json");

/// Law: a window that does not run forward is refused as the venue refuses
/// it, HTTP 400 with the recorded body byte for byte, before anything is
/// spent: the venue is not asked and the meter is not charged. Inverted and
/// empty windows, in seconds and in milliseconds, on both candle paths; a
/// window one unit long runs forward and is relayed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_inverted_or_empty_window_is_refused_as_the_venue_refuses_it_spending_nothing() {
    let (url, seen) = fake_lighter_by_window().await;
    let relay = relay(&url);
    for (start, end) in [(1_800_000_060, 1_800_000_000), (1_800_000_000, 1_800_000_000), (1_800_000_060_000, 1_800_000_000_000), (1_800_000_000_000, 1_800_000_000_000)] {
        for path in ["/api/v1/candles", "/api/v1/markPriceCandles"] {
            let (status, headers, body) = read(candle_history(&relay, path, window(start, end), NOW_MS).await).await;
            assert_eq!((status, body.as_str()), (StatusCode::BAD_REQUEST, INVERTED), "{path} [{start}, {end}]");
            assert!(!headers.contains_key("x-cache"), "the relay's own refusal, not an answer of the venue's");
        }
    }
    assert!(seen.lock().unwrap().is_empty(), "nothing was sent to the venue");
    assert_eq!(relay.meter.rest_used(NOW_MS), 0, "nothing was spent");
    let (status, _, _) = read(candle_history(&relay, "/api/v1/candles", window(1_800_000_000, 1_800_000_001), NOW_MS).await).await;
    assert_eq!((status, seen.lock().unwrap().len()), (StatusCode::OK, 1), "one unit long: forward, relayed");
}

/// Law: the relay converts neither a window in seconds nor the same window
/// in milliseconds: each form is forwarded with the bounds as written (two
/// keys, two reads of the venue), and each recorded answer is served
/// unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_seconds_window_and_a_milliseconds_window_are_forwarded_as_written_and_answered_alike() {
    let (url, seen) = fake_lighter_with(|query| if query.contains("start_timestamp=1796947200000") { MILLIS_WINDOW.to_string() } else { SECONDS_WINDOW.to_string() }).await;
    let market = Arc::new(LighterMarket::memory(vec!["ETH".to_string()]));
    let mut listing = crate::listing::tests::listing();
    let mut btc = listing.markets[0].clone();
    btc.detail.symbol = "BTC".into();
    btc.detail.market_id = 1;
    listing.markets.push(btc);
    market.put_listing(listing);
    let relay = Arc::new(Relay::new(market, &url, Arc::new(Meter::new(crate::follow::unit_limits(), 50)), Duration::from_secs(5)).unwrap());
    let asked = |start: u64, end: u64| pairs(&format!("market_id=1&resolution=1m&start_timestamp={start}&end_timestamp={end}&count_back=3"));
    let (_, seconds, in_seconds) = read(candle_history(&relay, "/api/v1/candles", asked(1_796_947_200, 1_796_947_380), NOW_MS).await).await;
    let (_, millis, in_millis) = read(candle_history(&relay, "/api/v1/candles", asked(1_796_947_200_000, 1_796_947_380_000), NOW_MS).await).await;
    assert_eq!((in_seconds.as_str(), in_millis.as_str()), (SECONDS_WINDOW, MILLIS_WINDOW), "each served unchanged");
    assert_eq!((&seconds["x-cache"], &millis["x-cache"]), (&HeaderValue::from_static("Miss from cloudfront"), &HeaderValue::from_static("Miss from cloudfront")), "two keys: neither is the other's hit");
    assert_eq!(
        *seen.lock().unwrap(),
        [
            "/api/v1/candles?count_back=3&end_timestamp=1796947380&market_id=1&resolution=1m&start_timestamp=1796947200",
            "/api/v1/candles?count_back=3&end_timestamp=1796947380000&market_id=1&resolution=1m&start_timestamp=1796947200000",
        ],
        "the bounds as the client wrote them, never converted"
    );
}

/// Real Lighter's funding history for ETH (market 0) at `1h`, 2026-12-13
/// 10:00-13:00Z, `count_back=3`, and an excerpt of its funding rates (six
/// rows), recorded 2026-12-13 from `https://mainnet.zklighter.elliot.ai`.
const FUNDINGS: &str = include_str!("../fixtures/fundings_eth_1h.json");
const FUNDING_RATES: &str = include_str!("../fixtures/funding_rates.json");

/// Law (QA: the mirror's Lighter funding routes answered 404): a listed
/// market's funding history is real Lighter's for the same window, byte for
/// byte, cached for an hour at `1h`; a resolution Lighter does not document
/// (`5m`), an unlisted market and an inverted window are refused and never
/// sent; the funding rates are real Lighter's, cached, and take no
/// parameter.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listed_markets_fundings_and_the_funding_rates_are_real_lighters() {
    let (url, seen) = fake_lighter_with(|query| if query.is_empty() { FUNDING_RATES.to_string() } else { FUNDINGS.to_string() }).await;
    let relay = relay(&url);
    let read = "market_id=0&resolution=1h&start_timestamp=1797141600000&end_timestamp=1797152400000&count_back=3";
    let (status, headers, body) = get_path(&relay, &format!("/api/v1/fundings?{read}")).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, FUNDINGS));
    assert_eq!(headers["x-cache"], "Miss from cloudfront");
    let (_, again, _) = get_path(&relay, &format!("/api/v1/fundings?{read}")).await;
    assert_eq!(again["x-cache"], "Hit from cloudfront");
    for refused in [read.replace("1h", "5m"), read.replace("market_id=0", "market_id=7"), read.replace("start_timestamp=1797141600000", "start_timestamp=1797152400001")] {
        let (status, _, _) = get_path(&relay, &format!("/api/v1/fundings?{refused}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    }
    let (status, _, body) = get_path(&relay, "/api/v1/funding-rates").await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, FUNDING_RATES));
    let (_, again, _) = get_path(&relay, "/api/v1/funding-rates").await;
    assert_eq!(again["x-cache"], "Hit from cloudfront");
    let (status, _, _) = get_path(&relay, "/api/v1/funding-rates?market_id=0").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let sent = seen.lock().unwrap().clone();
    assert_eq!(
        sent,
        [
            "/api/v1/fundings?count_back=3&end_timestamp=1797152400000&market_id=0&resolution=1h&start_timestamp=1797141600000".to_string(),
            "/api/v1/funding-rates?".to_string(), // the fake logs `path?query`; the query is absent
        ],
        "one read each, at the venue's paths"
    );
}
