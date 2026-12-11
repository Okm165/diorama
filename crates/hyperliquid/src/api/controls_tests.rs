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
