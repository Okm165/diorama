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

/// Law: a pass-through read (an info type the sim relays from the venue,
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

/// Law: a relayed history read is charged as the venue charges it: its
/// type's weight up front and one more per 60 candles a `candleSnapshot`
/// returned (120 candles: 20 + 2).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_history_read_is_charged_by_what_it_returns() {
    let candles: Vec<serde_json::Value> = (0..120).map(|t| serde_json::json!({"t": t})).collect();
    let upstream = axum::Router::new().route("/info", axum::routing::post(move || {
        let candles = candles.clone();
        async move { axum::Json(candles) }
    }));
    let venue = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let venue_url = format!("http://{}", venue.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(venue, upstream).await });
    let api = crate::feed::rest::RestClient::new(&[venue_url]).unwrap();
    let feed = Arc::new(crate::feed::MarketFeed::memory(Vec::new()));
    let state = Arc::new(ApiState::new(feed.clone(), Arc::new(crate::sim::memory()), api, None, Duration::from_secs(1)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/info", listener.local_addr().unwrap());
    let router = info_router(state);
    tokio::spawn(async move { axum::serve(listener, router).await });
    let read = serde_json::json!({"type": "candleSnapshot", "req": {"coin": "BTC", "interval": "1m", "startTime": 0, "endTime": 7_200_000}});
    let status = reqwest::Client::new().post(&url).json(&read).send().await.unwrap().status();
    assert_eq!(status.as_u16(), 200);
    assert_eq!(feed.meter.rest_used(crate::now_ms()), 22, "20 up front, 2 for 120 candles");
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
