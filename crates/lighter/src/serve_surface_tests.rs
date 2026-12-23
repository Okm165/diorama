//! The served surface a consumer reads (DIO-I40): every REST route and stream
//! channel a consumer of this mirror names is routed by the venue's API, its
//! relay merged as the service merges it. The lists are read where the
//! consumers ask (23 Dec 2026): daloc's place file `config/venues/lighter.toml`
//! `[provider] routes` (named as its scope counts them: `status` is `GET /`)
//! and its stream (`endpoints/lighter/src/stream.rs`: `order_book/{id}`,
//! `market_stats/all`, `account_all`); the front end's `src/venue/info.ts`
//! (`orderBookDetails`, `orderBookOrders`, `candles`); QA's `venue_marks.py`
//! (`orderBookDetails`); and `withdrawalDelay`, the one read stating DIO-I23's
//! delay. A name leaves a list only when no consumer asks it; a deletion keeps
//! every name here. `scripts/surface-check.py` reads [`CONSUMED`] and refuses a
//! place file whose `routes` name one it lacks.
use super::*;
use axum::body::Body;
use axum::http::{Method, Request};
use tower::ServiceExt;

/// Every REST route a consumer asks.
const CONSUMED: &[&str] = &[
    "status",
    "orderBookDetails",
    "assetDetails",
    "orderBookOrders",
    "account",
    "positionFunding",
    "trades",
    "tx",
    "accountOrders",
    "accountLimits",
    "apikeys",
    "nextNonce",
    "sendTx",
    "tokens/create",
    "candles",
    "withdrawalDelay",
];

/// Every stream channel a consumer subscribes (market 0, the LLP's account).
const CHANNELS: &[&str] = &["order_book/0", "market_stats/all", "account_all/1"];

/// The routes asked with a POST.
const POSTED: &[&str] = &["sendTx", "tokens/create", "tokens/revoke"];

/// The venue's API with the relay merged, over the tests' venue.
fn served() -> (axum::Router, Arc<crate::venue::Venue>) {
    let venue = Arc::new(crate::venue::tests::venue());
    let market = Arc::new(LighterMarket::memory(vec!["ETH".to_string()]));
    let meter = Arc::new(diorama_market::meter::Meter::new(
        crate::follow::unit_limits(),
        50,
    ));
    let relay =
        crate::relay::Relay::new(market, "http://127.0.0.1:1", meter, Duration::from_secs(1))
            .unwrap();
    (
        crate::api::router(venue.clone()).merge(crate::relay::router(Arc::new(relay))),
        venue,
    )
}

/// The names of `paths` the router does not route.
async fn unrouted(router: &axum::Router, paths: &[&str]) -> Vec<String> {
    let mut missing = Vec::new();
    for route in paths {
        let uri = if *route == "status" {
            "/".to_string()
        } else {
            format!("/api/v1/{route}")
        };
        let method = if POSTED.contains(route) {
            Method::POST
        } else {
            Method::GET
        };
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .unwrap();
        let status = router.clone().oneshot(request).await.unwrap().status();
        if status == axum::http::StatusCode::NOT_FOUND
            || status == axum::http::StatusCode::METHOD_NOT_ALLOWED
        {
            missing.push(format!("{route}: {status}"));
        }
    }
    missing
}

/// Law (DIO-I40): every consumed route and channel is served.
#[tokio::test]
async fn every_consumed_route_is_served() {
    let (router, venue) = served();
    assert_eq!(unrouted(&router, CONSUMED).await, Vec::<String>::new());
    let market = Arc::new(LighterMarket::memory(vec!["ETH".to_string()]));
    market.put_listing(crate::listing::tests::listing());
    let server = StreamServer::new(market).with_venue(venue);
    for channel in CHANNELS {
        assert!(
            server.parse(channel).is_ok(),
            "{channel} is not a served channel"
        );
    }
}

/// The check is not vacuous: a route the router does not serve is reported.
#[tokio::test]
async fn an_unserved_route_is_reported() {
    let (router, _) = served();
    assert_eq!(unrouted(&router, &["noSuchRoute"]).await.len(), 1);
}

/// The routes no consumer asks (DIO-U02 b): not served.
const UNASKED: &[&str] = &[
    "accountsByL1Address",
    "accountActiveOrders",
    "accountOrderFills",
    "deposit/history",
    "withdraw/history",
    "tokens",
    "tokens/revoke",
    "markPriceCandles",
    "recentTrades",
    "fundings",
    "funding-rates",
];

/// Law (DIO-U02 b): a route no consumer asks is the router's 404.
#[tokio::test]
async fn a_route_no_consumer_asks_is_not_found() {
    let (router, _) = served();
    let missing = unrouted(&router, UNASKED).await;
    let served: Vec<&&str> = UNASKED
        .iter()
        .filter(|route| !missing.iter().any(|m| m.starts_with(&format!("{route}: "))))
        .collect();
    assert_eq!(served, Vec::<&&str>::new());
}

/// Law (DIO-U05): a channel no consumer subscribes is `30005 Invalid Channel`.
#[test]
fn a_channel_no_consumer_subscribes_is_invalid() {
    let market = Arc::new(LighterMarket::memory(vec!["ETH".to_string()]));
    market.put_listing(crate::listing::tests::listing());
    let server = StreamServer::new(market);
    for channel in ["trade/0", "market_stats/0"] {
        assert_eq!(server.parse(channel), Err(Refused::Channel), "{channel}");
    }
}
