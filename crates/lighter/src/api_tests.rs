//! The served API end to end, as a client of Lighter's REST API sees it: a
//! deposit, signed transactions through `sendTx`, and every read back in
//! Lighter's shapes and refusal codes. ETH is quoted at 100 ± 0.1 (two price
//! and four size decimals: Lighter's ETH market).
use crate::venue::tests::venue;
use crate::venue::Venue;
use alloy_primitives::Address;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

const ACCOUNT: u64 = 700;
const KEY: u8 = 3;

fn owner() -> Address {
    Address::repeat_byte(0xa1)
}

/// The venue with 1000 USDC deposited to `ACCOUNT`.
fn funded() -> Arc<Venue> {
    let venue = Arc::new(venue());
    venue.deposit("log:0", (ACCOUNT, owner()), 1_000_000_000).unwrap();
    venue
}

async fn get(venue: &Arc<Venue>, uri: &str) -> (StatusCode, Value) {
    let request = Request::get(uri).body(Body::empty()).unwrap();
    call(venue, request).await
}

async fn send(venue: &Arc<Venue>, tx_type: u8, tx_info: &Value) -> (StatusCode, Value) {
    let form = serde_urlencoded::to_string([("tx_type", tx_type.to_string()), ("tx_info", tx_info.to_string())]).unwrap();
    let request = Request::post("/api/v1/sendTx")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap();
    call(venue, request).await
}

async fn call(venue: &Arc<Venue>, request: Request<Body>) -> (StatusCode, Value) {
    let response = crate::api::router(venue.clone()).oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

fn expiry() -> u64 {
    crate::now_ms() + 600_000
}

/// A `CreateOrder` as lighter-go encodes it (`OrderInfo` promoted).
fn create_order(nonce: i64, (client, base, price): (i64, i64, u32), (kind, tif, reduce): (u8, u8, u8)) -> Value {
    json!({
        "AccountIndex": ACCOUNT, "ApiKeyIndex": KEY, "MarketIndex": 0, "ClientOrderIndex": client,
        "BaseAmount": base, "Price": price, "IsAsk": 0, "Type": kind, "TimeInForce": tif,
        "ReduceOnly": reduce, "TriggerPrice": 0, "OrderExpiry": 0, "ExpiredAt": expiry(),
        "Nonce": nonce, "Sig": "", "L2TxAttributes": {}
    })
}

fn withdraw(nonce: i64, amount: u64) -> Value {
    json!({
        "FromAccountIndex": ACCOUNT, "ApiKeyIndex": KEY, "AssetIndex": 3, "RouteType": 0,
        "Amount": amount, "ExpiredAt": expiry(), "Nonce": nonce, "Sig": ""
    })
}

/// A market buy of 1 ETH (IOC, slippage limit 101.00) executes at once: the
/// transaction reads executed, the order filled at the ask, the position and
/// the account's figures are Lighter's (5 % default initial fraction: 20x),
/// and the fill reads back under the order's index.
#[tokio::test]
async fn an_order_executes_and_reads_back_in_lighters_shapes() {
    let venue = funded();
    let (_, nonce) = get(&venue, "/api/v1/nextNonce?account_index=700&api_key_index=3").await;
    assert_eq!(nonce, json!({"code": 200, "nonce": 0}));
    let (status, sent) = send(&venue, 14, &create_order(0, (42, 10_000, 10_100), (1, 0, 0))).await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    let hash = sent["tx_hash"].as_str().unwrap();
    assert_eq!(hash.len(), 80, "Lighter's 40-byte hash, no 0x");
    let (_, tx) = get(&venue, &format!("/api/v1/tx?by=hash&value={hash}")).await;
    assert_eq!((tx["status"].clone(), tx["type"].clone(), tx["account_index"].clone()), (json!(2), json!(14), json!(700)));
    assert_eq!(tx["l1_address"], json!(owner().to_checksum(None)));
    let (_, orders) = get(&venue, "/api/v1/accountOrders?account_index=700&client_order_indexes=42").await;
    let order = &orders["orders"][0];
    assert_eq!(order["status"], "filled");
    assert_eq!((order["filled_base_amount"].clone(), order["filled_quote_amount"].clone()), (json!("1.0000"), json!("100.100000")));
    assert_eq!((order["side"].clone(), order["type"].clone(), order["time_in_force"].clone()), (json!("buy"), json!("market"), json!("immediate-or-cancel")));
    let (_, account) = get(&venue, "/api/v1/account?by=index&value=700").await;
    let a = &account["accounts"][0];
    assert_eq!(a["collateral"], "1000.000000");
    assert_eq!(a["total_asset_value"], "999.900000", "1000 + 1 × (100 − 100.1)");
    assert_eq!(a["cross_initial_margin_requirement"], "5.000000", "100 × 5 %");
    assert_eq!(a["cross_maintenance_margin_requirement"], "1.200000", "100 × 1.2 %");
    assert_eq!(a["available_balance"], "994.900000");
    let p = &a["positions"][0];
    assert_eq!((p["sign"].clone(), p["position"].clone(), p["avg_entry_price"].clone()), (json!(1), json!("1.0000"), json!("100.10")));
    assert_eq!(p["initial_margin_fraction"], "5.00");
    let until = crate::now_ms() / 1000 + 60;
    let (_, fills) = get(&venue, &format!("/api/v1/accountOrderFills?account_index=700&market_id=0&between_timestamps=0-{until}&limit=10")).await;
    assert_eq!(fills["fills"][0]["type"], "order");
    assert_eq!(fills["fills"][0]["order_id"], order["order_id"]);
}

/// The nonce is the API key's next: a replay is Lighter's 21104 and moves
/// nothing; an unknown account is 21100; an expired transaction 20011.
#[tokio::test]
async fn a_transaction_is_admitted_on_its_account_nonce_and_expiry() {
    let venue = funded();
    assert_eq!(send(&venue, 14, &create_order(0, (1, 10_000, 10_100), (1, 0, 0))).await.0, StatusCode::OK);
    let (status, refused) = send(&venue, 14, &create_order(0, (2, 10_000, 10_100), (1, 0, 0))).await;
    assert_eq!((status, refused["code"].clone()), (StatusCode::BAD_REQUEST, json!(21_104)));
    let mut stranger = create_order(1, (3, 10_000, 10_100), (1, 0, 0));
    stranger["AccountIndex"] = json!(701);
    assert_eq!(send(&venue, 14, &stranger).await.1["code"], 21_100);
    let mut stale = create_order(1, (4, 10_000, 10_100), (1, 0, 0));
    stale["ExpiredAt"] = json!(1);
    assert_eq!(send(&venue, 14, &stale).await.1["code"], 20_011);
    assert_eq!(get(&venue, "/api/v1/account?by=index&value=701").await.1["code"], 21_100);
    assert_eq!(send(&venue, 20, &json!({})).await.1["code"], 21_505, "UpdateLeverage is not simulated");
}

/// An order the engine refuses is the order's own canceled status inside an
/// executed transaction: the nonce is spent.
#[tokio::test]
async fn a_refused_order_is_a_canceled_order_in_an_executed_transaction() {
    let venue = funded();
    let (status, _) = send(&venue, 14, &create_order(0, (9, 10_000, 9_900), (0, 0, 1))).await;
    assert_eq!(status, StatusCode::OK);
    let (_, orders) = get(&venue, "/api/v1/accountOrders?account_index=700&client_order_indexes=9").await;
    assert!(orders["orders"][0]["status"].as_str().unwrap().starts_with("canceled"), "{orders}");
    assert_eq!(get(&venue, "/api/v1/nextNonce?account_index=700&api_key_index=3").await.1["nonce"], 1);
}

/// A good-till-time bid below the book rests (open, its remainder whole),
/// and an immediate `CancelAllOrders` cancels it.
#[tokio::test]
async fn a_resting_order_is_open_until_cancel_all() {
    let venue = funded();
    assert_eq!(send(&venue, 14, &create_order(0, (5, 10_000, 9_900), (0, 1, 0))).await.0, StatusCode::OK);
    let (_, active) = get(&venue, "/api/v1/accountActiveOrders?account_index=700&market_id=0").await;
    let order = &active["orders"][0];
    assert_eq!((order["status"].clone(), order["remaining_base_amount"].clone()), (json!("open"), json!("1.0000")));
    assert_eq!((order["base_price"].clone(), order["base_size"].clone()), (json!(9_900), json!(10_000)));
    let cancel = json!({"AccountIndex": ACCOUNT, "ApiKeyIndex": KEY, "TimeInForce": 0, "Time": 0, "ExpiredAt": expiry(), "Nonce": 1, "Sig": ""});
    assert_eq!(send(&venue, 16, &cancel).await.0, StatusCode::OK);
    let (_, active) = get(&venue, "/api/v1/accountActiveOrders?account_index=700").await;
    assert_eq!(active["orders"], json!([]));
    let (_, orders) = get(&venue, "/api/v1/accountOrders?account_index=700&client_order_indexes=5").await;
    assert_eq!(orders["orders"][0]["status"], "canceled");
}

/// A secure withdrawal is debited at once and waits for the L1 batch;
/// below 1 USDC or above what is available it is refused in Lighter's codes.
#[tokio::test]
async fn a_secure_withdrawal_waits_for_the_batch() {
    let venue = funded();
    assert_eq!(send(&venue, 13, &withdraw(0, 500_000)).await.1["code"], 21_116);
    assert_eq!(send(&venue, 13, &withdraw(0, 1_000_000_001)).await.1["code"], 21_117);
    let (status, sent) = send(&venue, 13, &withdraw(0, 100_000_000)).await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    let (_, account) = get(&venue, &format!("/api/v1/account?by=l1_address&value={}", owner())).await;
    assert_eq!(account["accounts"][0]["collateral"], "900.000000");
    let now = crate::now_ms();
    assert!(venue.due_withdrawals(now).is_empty(), "not before the batch");
    let due = venue.due_withdrawals(now + 60_001);
    assert_eq!((due[0].amount, due[0].l1_address), (100_000_000, owner()));
    assert_eq!(get(&venue, "/api/v1/withdrawalDelay").await.1, json!({"seconds": 60}));
    let (_, subs) = get(&venue, &format!("/api/v1/accountsByL1Address?l1_address={}", owner())).await;
    assert_eq!(subs["sub_accounts"][0]["index"], 700);
}

/// The served `orderBookDetails` is the source's document with the plane's
/// prices: a scenario's held price is what a client reads.
#[tokio::test]
async fn the_served_listing_carries_a_held_price() {
    use diorama_market::authority::PriceHolder;
    let venue = funded();
    venue.market.hold_at("ETH", "80".parse().unwrap(), diorama_market::hold::Hold::owned("test", 1)).unwrap();
    let (_, details) = get(&venue, "/api/v1/orderBookDetails?market_id=0").await;
    let eth = &details["order_book_details"][0];
    assert_eq!((eth["mark_price"].clone(), eth["index_price"].clone()), (json!("80.00"), json!("80.00")));
    assert_eq!(eth["min_initial_margin_fraction"], 200, "the rest is the source's own");
    let (_, book) = get(&venue, "/api/v1/orderBookOrders?market_id=0&limit=5").await;
    assert_eq!(book["bids"][0]["price"], "79.92", "the book moved with the price");
}
