//! Law of the Hyperliquid sim's own control routes and the unit's flag.
use super::*;
use std::time::Duration;

fn state() -> Arc<ApiState> {
    let api = crate::feed::rest::RestClient::new(&["http://127.0.0.1:1".to_string()]).unwrap();
    let feed = Arc::new(crate::feed::MarketFeed::memory(Vec::new()));
    Arc::new(ApiState::new(feed, Arc::new(crate::sim::memory()), api, None, Duration::from_secs(1)))
}

async fn status_of(router: Router, method: reqwest::Method, path: &str) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}{path}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    reqwest::Client::new().request(method, url).json(&serde_json::json!({})).send().await.unwrap().status().as_u16()
}

/// Law: the sim's own writes (an order or a cancel without a signature, the
/// clock, a scripted book or funding rate, an account fixture, an agent) are
/// served only when the unit's `[unit] controls` says so; the clock's and an
/// account fixture's reads are served either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sims_writes_are_served_only_when_the_unit_says_so() {
    use reqwest::Method;
    let zero = "0x0000000000000000000000000000000000000000";
    let writes = [
        "/control/order".to_string(),
        "/control/cancel".into(),
        "/control/advance".into(),
        "/control/set_book".into(),
        "/control/set_funding".into(),
        "/control/set_account".into(),
        "/control/agent".into(),
        format!("/control/clear_account/{zero}"),
        format!("/control/clear_fixture/{zero}"),
    ];
    for path in &writes {
        assert_eq!(status_of(control_router(state(), false), Method::POST, path).await, 404, "{path} served with controls off");
        assert_ne!(status_of(control_router(state(), true), Method::POST, path).await, 404, "{path} not served with controls on");
    }
    assert_eq!(status_of(control_router(state(), false), Method::POST, "/control/clock").await, 405, "the clock is read-only");
    assert_eq!(status_of(control_router(state(), false), Method::GET, "/control/clock").await, 200, "the clock is read");
}

/// Law (audit X4 item 11): hl_mock's account read-back, `/control/state/{address}`,
/// is not served, controls on or off: no harness reads it (daloc, the front end,
/// QA and this repo's own tests and scripts), and an account fixture is set by
/// `/control/set_account` and read where the venue serves it, `/info`. Mutation:
/// the routes kept answer the read with 200.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hl_mocks_account_read_back_is_not_served() {
    use reqwest::Method;
    let path = "/control/state/0x0000000000000000000000000000000000000000";
    for controls in [false, true] {
        for method in [Method::GET, Method::POST] {
            let status = status_of(control_router(state(), controls), method.clone(), path).await;
            assert_eq!(status, 404, "{method} {path} served with controls {controls}");
        }
    }
}

/// D03. Law: a pass-through read (an info type the sim relays from the venue,
/// here `recentTrades`) spends from the upstream IP's meter as a relay; past
/// the relays' share it answers the venue's 429 and sends nothing, so no
/// burst of readers can take the follower's reserve. A sim whose follower
/// reserves the whole minute leaves relays nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pass_through_past_the_relays_share_answers_429_and_sends_nothing() {
    let api = crate::feed::rest::RestClient::new(&["http://127.0.0.1:1".to_string()]).unwrap();
    let feed = Arc::new(crate::feed::MarketFeed::memory(Vec::new()).with_reserve(crate::feed::limits::LIMITS.rest_per_minute));
    let state = Arc::new(ApiState::new(feed.clone(), Arc::new(crate::sim::memory()), api, None, Duration::from_secs(1)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/info", listener.local_addr().unwrap());
    let router = info_router(state);
    tokio::spawn(async move { axum::serve(listener, router).await });
    let status = reqwest::Client::new().post(url).json(&serde_json::json!({"type": "recentTrades", "coin": "BTC"})).send().await.unwrap().status();
    assert_eq!(status.as_u16(), 429, "past the relays' share");
    assert_eq!(feed.meter.rest_used(crate::now_ms()), 0, "nothing was sent to the venue");
}

/// Law: a pass-through read goes through the relay both sims share: the
/// same read inside one relay spacing is one read of the venue, the second
/// answer stated as CloudFront's hit with its age; the first a miss.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repeated_pass_through_is_one_read_of_the_venue() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let reads = Arc::new(AtomicUsize::new(0));
    let counted = reads.clone();
    let upstream = axum::Router::new().route(
        "/info",
        axum::routing::post(move || {
            let counted = counted.clone();
            async move {
                counted.fetch_add(1, Ordering::Relaxed);
                axum::Json(serde_json::json!([{"coin": "BTC", "px": "1"}]))
            }
        }),
    );
    let venue = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let venue_url = format!("http://{}", venue.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(venue, upstream).await });
    let api = crate::feed::rest::RestClient::new(&[venue_url]).unwrap();
    let feed = Arc::new(crate::feed::MarketFeed::memory(Vec::new()));
    let state = Arc::new(ApiState::new(feed, Arc::new(crate::sim::memory()), api, None, Duration::from_secs(1)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/info", listener.local_addr().unwrap());
    let router = info_router(state);
    tokio::spawn(async move { axum::serve(listener, router).await });
    let client = reqwest::Client::new();
    let read = serde_json::json!({"type": "recentTrades", "coin": "BTC"});
    let first = client.post(&url).json(&read).send().await.unwrap();
    assert_eq!(first.headers()["x-cache"], "Miss from cloudfront");
    let second = client.post(&url).json(&read).send().await.unwrap();
    assert_eq!(second.headers()["x-cache"], "Hit from cloudfront");
    assert!(second.headers().contains_key("age"));
    assert_eq!(reads.load(Ordering::Relaxed), 1, "one read of the venue");
}

/// A fake venue answering every `/info` with `items` JSON objects, counting
/// its reads, and the sim's own `/info` over a feed whose relays' share of
/// the minute is `share`.
async fn relayed_venue(items: usize, share: u64) -> (String, Arc<crate::feed::MarketFeed>, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let reads = Arc::new(AtomicUsize::new(0));
    let counted = reads.clone();
    let answer: Vec<serde_json::Value> = (0..items).map(|t| serde_json::json!({"t": t})).collect();
    let upstream = axum::Router::new().route(
        "/info",
        axum::routing::post(move || {
            counted.fetch_add(1, Ordering::Relaxed);
            let answer = answer.clone();
            async move { axum::Json(answer) }
        }),
    );
    let venue = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let venue_url = format!("http://{}", venue.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(venue, upstream).await });
    let api = crate::feed::rest::RestClient::new(&[venue_url]).unwrap();
    let feed = Arc::new(crate::feed::MarketFeed::memory(Vec::new()).with_reserve(crate::feed::limits::LIMITS.rest_per_minute - share));
    let state = Arc::new(ApiState::new(feed.clone(), Arc::new(crate::sim::memory()), api, None, Duration::from_secs(1)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/info", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, info_router(state)).await });
    (url, feed, reads)
}

/// D14. Law (the venue's HTTP boundary): a relayed answer past its relay
/// spacing, with the relays' share spent, is served stale with its true age,
/// and what tells it from a hit is `Age` against the spacing (one second
/// here: 60 s x the read's weight of 20 over a share of 1,200); a venue
/// that does not answer is a 502 with nothing to serve. Neither is a fresh
/// answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_pass_through_carries_its_true_age_and_an_unreachable_venue_is_a_502() {
    use std::sync::atomic::Ordering;
    let (url, feed, reads) = relayed_venue(3, crate::feed::limits::LIMITS.rest_per_minute).await;
    let client = reqwest::Client::new();
    let read = serde_json::json!({"type": "recentTrades", "coin": "BTC"});
    let first = client.post(&url).json(&read).send().await.unwrap();
    assert_eq!(first.headers()["x-cache"], "Miss from cloudfront");
    assert!(!first.headers().contains_key("age"), "a miss has no age");
    let body = first.text().await.unwrap();
    let hit = client.post(&url).json(&read).send().await.unwrap();
    assert_eq!((hit.headers()["x-cache"].to_str().unwrap(), hit.headers()["age"].to_str().unwrap()), ("Hit from cloudfront", "0"), "inside the spacing");

    let left = feed.meter.relay_share() - feed.meter.rest_used(crate::now_ms());
    assert!(feed.meter.try_rest(left, diorama_market::meter::Class::Relay, crate::now_ms()), "the relays' share is spent");
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let stale = client.post(&url).json(&read).send().await.unwrap();
    assert_eq!(stale.status().as_u16(), 200);
    assert_eq!((stale.headers()["x-cache"].to_str().unwrap(), stale.headers()["age"].to_str().unwrap()), ("Hit from cloudfront", "1"), "past the spacing: stale, its true age");
    assert_eq!(stale.text().await.unwrap(), body, "the venue's last answer, untouched");
    assert_eq!(reads.load(Ordering::Relaxed), 1, "the venue was read once");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let down = format!("http://{}/info", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, info_router(state())).await });
    let unreachable = client.post(&down).json(&read).send().await.unwrap();
    assert_eq!(unreachable.status().as_u16(), 502);
    assert!(!unreachable.headers().contains_key("x-cache"), "nothing of the venue's to serve");
    assert_eq!(unreachable.text().await.unwrap(), "the venue did not answer");
}

/// A `candleSnapshot` of BTC at 1m over `[0, end_ms]`.
fn candle_window(end_ms: u64) -> serde_json::Value {
    serde_json::json!({"type": "candleSnapshot", "req": {"coin": "BTC", "interval": "1m", "startTime": 0, "endTime": end_ms}})
}

/// Law: a relayed history whose request bounds its answer is admitted at its
/// worst weight and charged nothing afterwards: a two-hour window of 1m
/// candles can hold 121, so it is admitted at 20 + 2, whether the venue
/// returned every candle (120) or a sparse few (10), and nothing is counted
/// as overrun. A window heavier than the relays' share has left is refused
/// the venue's 429 before it is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bounded_history_is_admitted_at_its_worst_weight_and_never_overruns() {
    use std::sync::atomic::Ordering;
    for returned in [120, 10] {
        let (url, feed, reads) = relayed_venue(returned, 600).await;
        let status = reqwest::Client::new().post(&url).json(&candle_window(7_200_000)).send().await.unwrap().status();
        assert_eq!(status.as_u16(), 200);
        assert_eq!(feed.meter.rest_used(crate::now_ms()), 22, "20 and the 2 a window of 121 candles can cost, with {returned} returned");
        assert_eq!((feed.meter.overrun(), reads.load(Ordering::Relaxed)), (0, 1));
    }
    let (url, feed, reads) = relayed_venue(2, 21).await;
    let status = reqwest::Client::new().post(&url).json(&candle_window(7_200_000)).send().await.unwrap().status();
    assert_eq!(status.as_u16(), 429, "22 does not fit a share of 21");
    assert_eq!((feed.meter.rest_used(crate::now_ms()), reads.load(Ordering::Relaxed)), (0, 0), "nothing spent, nothing sent");
    let status = reqwest::Client::new().post(&url).json(&candle_window(60_000)).send().await.unwrap().status();
    assert_eq!(status.as_u16(), 200, "a window of two candles costs the base weight, which fits");
    assert_eq!((feed.meter.rest_used(crate::now_ms()), reads.load(Ordering::Relaxed)), (20, 1));
}

/// D03. Law: a relayed read whose answer the request does not bound
/// (`recentTrades`) is admitted at its base weight and charged by its items
/// afterwards; what that carries past the relays' share is recorded, counted
/// as overrun and served in the venue's metrics, and the next relay read
/// waits. An answer larger than its request's bound is charged the same way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unbounded_answers_surcharge_past_the_share_is_counted() {
    let (url, feed, _) = relayed_venue(100, 20).await;
    let client = reqwest::Client::new();
    let status = client.post(&url).json(&serde_json::json!({"type": "recentTrades", "coin": "BTC"})).send().await.unwrap().status();
    assert_eq!(status.as_u16(), 200);
    assert_eq!(feed.meter.rest_used(crate::now_ms()), 25, "20 admitted, 5 for 100 trades recorded after the answer");
    assert_eq!(feed.meter.overrun(), 5, "all 5 are past the relays' share of 20");
    let metrics = feed.follow.render("hyperliquid", &feed.meter, crate::now_ms());
    assert!(metrics.contains("venue_follow_rest_overrun_total{venue=\"hyperliquid\"} 5"), "{metrics}");
    let status = client.post(&url).json(&serde_json::json!({"type": "recentTrades", "coin": "ETH"})).send().await.unwrap().status();
    assert_eq!(status.as_u16(), 429, "the relays wait for the minute");

    let (url, feed, _) = relayed_venue(180, 600).await;
    let status = client.post(&url).json(&candle_window(60_000)).send().await.unwrap().status();
    assert_eq!(status.as_u16(), 200);
    assert_eq!(feed.meter.rest_used(crate::now_ms()), 23, "20 admitted for a window of two; the 3 that 180 candles cost recorded");
    assert_eq!(feed.meter.overrun(), 0, "inside the relays' share: recorded, not an overrun");
}

/// Law: `candleSnapshot` and `fundingHistory` pass through keyed on the body
/// forwarded, byte for byte: two candle windows of one coin are two reads of
/// the venue with their own answers, a funding history over the same span is
/// a third, and the first window asked again is a hit on its own answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candle_and_funding_history_pass_through_keyed_on_the_body_forwarded() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let reads = Arc::new(AtomicUsize::new(0));
    let counted = reads.clone();
    let upstream = axum::Router::new().route(
        "/info",
        axum::routing::post(move |body: axum::body::Bytes| {
            let counted = counted.clone();
            async move {
                counted.fetch_add(1, Ordering::Relaxed);
                let read: serde_json::Value = serde_json::from_slice(&body).unwrap();
                axum::Json(serde_json::json!([{"echo": read}]))
            }
        }),
    );
    let venue = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let venue_url = format!("http://{}", venue.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(venue, upstream).await });
    let api = crate::feed::rest::RestClient::new(&[venue_url]).unwrap();
    let feed = Arc::new(crate::feed::MarketFeed::memory(Vec::new()));
    let state = Arc::new(ApiState::new(feed, Arc::new(crate::sim::memory()), api, None, Duration::from_secs(1)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/info", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, info_router(state)).await });
    let client = reqwest::Client::new();
    let candles = |start: u64| serde_json::json!({"type": "candleSnapshot", "req": {"coin": "BTC", "interval": "1m", "startTime": start, "endTime": start + 60_000}});
    let funding = serde_json::json!({"type": "fundingHistory", "coin": "BTC", "startTime": 1_800_000_000_000_u64, "endTime": 1_800_000_060_000_u64});
    let mut seen = Vec::new();
    for read in [candles(1_800_000_000_000), candles(1_800_000_060_000), funding, candles(1_800_000_000_000)] {
        let resp = client.post(&url).json(&read).send().await.unwrap();
        let hit = resp.headers()["x-cache"].to_str().unwrap().to_owned();
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body[0]["echo"], read, "each read is answered for its own body");
        seen.push(hit);
    }
    assert_eq!(seen, ["Miss from cloudfront", "Miss from cloudfront", "Miss from cloudfront", "Hit from cloudfront"]);
    assert_eq!(reads.load(Ordering::Relaxed), 3);
}

/// The venue's answer to `candleSnapshot` for `[start, end]` at 1m: one
/// candle a minute (close at or after the start, open at or before the end),
/// each in the venue's shape and key order.
fn venue_candles(start: u64, end: u64) -> String {
    let first = start - start % 60_000;
    let bars: Vec<String> = (first..=end)
        .step_by(60_000)
        .map(|t| format!(r#"{{"t":{t},"T":{},"s":"BTC","i":"1m","o":"1.0","c":"1.0","h":"1.0","l":"1.0","v":"0.0","n":0}}"#, t + 59_999))
        .collect();
    format!("[{}]", bars.join(","))
}

/// Law (QA F8: a burst of about 24 chart reads answered 429 for a minute):
/// 24 chart windows of one coin and interval, each reaching the present
/// from its own start, are one read of the venue; each is answered exactly
/// as the venue answers that window alone; a later window of the series is
/// answered from the mirror with its age, sending nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_burst_of_chart_windows_is_one_read_of_the_venue() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let reads = Arc::new(AtomicUsize::new(0));
    let counted = reads.clone();
    let upstream = axum::Router::new().route(
        "/info",
        axum::routing::post(move |body: axum::body::Bytes| {
            let counted = counted.clone();
            async move {
                counted.fetch_add(1, Ordering::Relaxed);
                let read: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let (start, end) = (read["req"]["startTime"].as_u64().unwrap(), read["req"]["endTime"].as_u64().unwrap());
                ([(axum::http::header::CONTENT_TYPE, "application/json")], venue_candles(start, end))
            }
        }),
    );
    let venue = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let venue_url = format!("http://{}", venue.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(venue, upstream).await });
    let api = crate::feed::rest::RestClient::new(&[venue_url]).unwrap();
    // Relays get 100 of the minute: a candle read's spacing (its series'
    // freshness) is 12 s, and the fill (a day of 1m candles, weight 45) fits.
    let feed = Arc::new(crate::feed::MarketFeed::memory(Vec::new()).with_reserve(crate::feed::limits::LIMITS.rest_per_minute - 100));
    let state = Arc::new(ApiState::new(feed.clone(), Arc::new(crate::sim::memory()), api, None, Duration::from_secs(1)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/info", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, info_router(state)).await });
    let client = reqwest::Client::new();
    let now = crate::now_ms();
    let oldest = now - 24 * 60 * 60_000;
    for i in 0..24u64 {
        let start = oldest + i * 60 * 60_000 + 7_000;
        let read = serde_json::json!({"type": "candleSnapshot", "req": {"coin": "BTC", "interval": "1m", "startTime": start, "endTime": now}});
        let resp = client.post(&url).json(&read).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 200, "window {i}");
        let body = resp.text().await.unwrap();
        let mut expected: Vec<serde_json::Value> = serde_json::from_str(&venue_candles(oldest, now + 60_000)).unwrap();
        expected.retain(|bar| bar["T"].as_u64().unwrap() >= start && bar["t"].as_u64().unwrap() <= now);
        assert_eq!(serde_json::from_str::<Vec<serde_json::Value>>(&body).unwrap(), expected, "window {i}");
    }
    assert_eq!(reads.load(Ordering::Relaxed), 1, "24 chart windows, one read of the venue");
    let later = serde_json::json!({"type": "candleSnapshot", "req": {"coin": "BTC", "interval": "1m", "startTime": now - 5 * 60_000, "endTime": now}});
    let resp = client.post(&url).json(&later).send().await.unwrap();
    assert_eq!(resp.headers()["x-cache"], "Hit from cloudfront");
    assert_eq!(reads.load(Ordering::Relaxed), 1);
    assert_eq!(feed.series.wanted(crate::now_ms()), [("BTC".to_string(), "1m".to_string())], "its stream is carried while read");
}

