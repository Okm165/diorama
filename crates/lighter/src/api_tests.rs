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
use rust_decimal::Decimal;
use std::sync::Arc;
use tower::ServiceExt;

const ACCOUNT: u64 = 700;
const KEY: u8 = 3;

fn owner() -> Address {
    Address::repeat_byte(0xa1)
}

/// The venue with 1000 USDC deposited to `ACCOUNT`, and no API key registered.
fn deposited() -> Arc<Venue> {
    let venue = Arc::new(venue());
    venue.deposit("log:0", (ACCOUNT, owner()), 1_000_000_000).unwrap();
    venue
}

/// The 33-byte compressed key every test registers: lighter-go's vectors'
/// API key, a point on secp256k1 as Lighter requires.
fn public() -> Vec<u8> {
    crate::signature::tests::vector_key().to_vec()
}

/// The address Lighter shows for [`public`]: keccak256("LIGHTER_L2_ECDSA_V1"
/// ‖ x ‖ y)[12..], worked out apart from this crate from Lighter's page
/// (<https://docs.lighter.xyz/developers/integration-guides/ecdsa-api-keys>,
/// "How the API shows ECDSA keys").
fn address() -> alloy_primitives::Address {
    "0xc24157b7e7dd1a2a6a49bef84b2fc85b96835e34".parse().unwrap()
}

/// A `ChangeECDSAPubKey` as lighter-go encodes it: the key installed at the
/// account's index, signed by the key and by the owner (neither checked).
fn register(nonce: i64, public: &[u8]) -> Value {
    json!({
        "AccountIndex": ACCOUNT, "ApiKeyIndex": KEY, "PubKey": public, "ExpiredAt": expiry(),
        "Nonce": nonce, "Sig": "", "L1Sig": "", "L2TxAttributes": {}
    })
}

/// The venue with 1000 USDC deposited and the test key registered at its
/// first nonce: every test's transactions on that key start at nonce 1.
fn funded() -> Arc<Venue> {
    funded_with(1_000_000_000)
}

/// The venue with `units` of USDC deposited and the test key registered.
fn funded_with(units: u128) -> Arc<Venue> {
    let venue = Arc::new(venue());
    venue.deposit("log:0", (ACCOUNT, owner()), units).unwrap();
    venue
        .send_tx(54, &register(0, &public()).to_string())
        .expect("the key registers");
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
    assert_eq!(nonce, json!({"code": 200, "nonce": 1}), "the registration spent the first");
    let (status, sent) = send(&venue, 14, &create_order(1, (42, 10_000, 10_100), (1, 0, 0))).await;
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
    assert_eq!(send(&venue, 14, &create_order(1, (1, 10_000, 10_100), (1, 0, 0))).await.0, StatusCode::OK);
    let (status, refused) = send(&venue, 14, &create_order(1, (2, 10_000, 10_100), (1, 0, 0))).await;
    assert_eq!((status, refused["code"].clone()), (StatusCode::BAD_REQUEST, json!(21_104)));
    let mut stranger = create_order(2, (3, 10_000, 10_100), (1, 0, 0));
    stranger["AccountIndex"] = json!(701);
    assert_eq!(send(&venue, 14, &stranger).await.1["code"], 21_100);
    let mut stale = create_order(2, (4, 10_000, 10_100), (1, 0, 0));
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
    let (status, _) = send(&venue, 14, &create_order(1, (9, 10_000, 9_900), (0, 0, 1))).await;
    assert_eq!(status, StatusCode::OK);
    let (_, orders) = get(&venue, "/api/v1/accountOrders?account_index=700&client_order_indexes=9").await;
    assert!(orders["orders"][0]["status"].as_str().unwrap().starts_with("canceled"), "{orders}");
    assert_eq!(get(&venue, "/api/v1/nextNonce?account_index=700&api_key_index=3").await.1["nonce"], 2);
}

/// The next nonce of the test's API key.
async fn next_nonce(venue: &Arc<Venue>) -> Value {
    get(venue, "/api/v1/nextNonce?account_index=700&api_key_index=3").await.1["nonce"].clone()
}

/// ETH's minimums (0.0020 ETH, 10 USDC) hold an order that may rest: a
/// good-till-time bid below either is Lighter's 21706 at the API and spends
/// no nonce. A taker is not held to them, and there is no $10 minimum: an
/// IOC worth $5 fills.
#[tokio::test]
async fn a_resting_order_is_held_to_the_markets_minimums_and_a_taker_is_not() {
    let venue = funded();
    let refused = |base| create_order(1, (1, base, 9_900), (0, 1, 0));
    assert_eq!(send(&venue, 14, &refused(10)).await.1["code"], 21_706, "0.0010 ETH < 0.0020");
    assert_eq!(send(&venue, 14, &refused(500)).await.1["code"], 21_706, "0.05 × 99 = 4.95 USDC < 10");
    assert_eq!(next_nonce(&venue).await, 1);
    let (status, sent) = send(&venue, 14, &create_order(1, (2, 500, 10_100), (0, 0, 0))).await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    let (_, orders) = get(&venue, "/api/v1/accountOrders?account_index=700&client_order_indexes=2").await;
    assert_eq!(orders["orders"][0]["status"], "filled", "{orders}");
    assert_eq!(send(&venue, 14, &create_order(2, (3, 1_100, 9_900), (0, 1, 0))).await.0, StatusCode::OK, "10.89 USDC rests");
}

/// The fat-finger band around ETH at 100 (99.9 / 100.1): a limit bid above
/// `min(100, 100.1) × 1.05 = 105` or a limit ask below `max(100, 99.9) ×
/// 0.95 = 95` is Lighter's 21733 at the API and spends no nonce; the band's
/// edges trade, and a market order's worst price is not held to it.
#[tokio::test]
async fn a_limit_order_outside_the_fat_finger_band_is_refused() {
    let venue = funded();
    let ask = |nonce, client, price| {
        let mut order = create_order(nonce, (client, 10_000, price), (0, 0, 0));
        order["IsAsk"] = json!(1);
        order
    };
    assert_eq!(send(&venue, 14, &create_order(1, (1, 10_000, 10_501), (0, 0, 0))).await.1["code"], 21_733);
    assert_eq!(send(&venue, 14, &ask(1, 2, 9_499)).await.1["code"], 21_733);
    assert_eq!(next_nonce(&venue).await, 1);
    assert_eq!(send(&venue, 14, &create_order(1, (3, 10_000, 10_500), (0, 0, 0))).await.0, StatusCode::OK);
    assert_eq!(send(&venue, 14, &ask(2, 4, 9_500)).await.0, StatusCode::OK);
    assert_eq!(send(&venue, 14, &create_order(3, (5, 10_000, 11_000), (1, 0, 0))).await.0, StatusCode::OK);
    let (_, orders) = get(&venue, "/api/v1/accountOrders?account_index=700&client_order_indexes=3,4,5").await;
    let statuses: Vec<&str> = orders["orders"].as_array().unwrap().iter().map(|o| o["status"].as_str().unwrap()).collect();
    assert_eq!(statuses, ["filled"; 3], "{orders}");
}

/// Decision 255: a key the venue does not show cannot sign (`21108`), and
/// `ChangeECDSAPubKey` installs it — the transaction spends the key's first
/// nonce, `apikeys` then shows the key as Lighter shows an ECDSA key, its
/// address (never its point), and an order at the next nonce signs with it.
#[tokio::test]
async fn a_key_is_registered_before_it_can_sign() {
    let venue = deposited();
    let (status, refused) = send(&venue, 14, &create_order(0, (1, 10_000, 10_100), (1, 0, 0))).await;
    assert_eq!(
        (status, refused["code"].clone()),
        (StatusCode::BAD_REQUEST, json!(21_108)),
        "a key never registered"
    );
    let (_, keys) = get(&venue, "/api/v1/apikeys?account_index=700&api_key_index=255").await;
    assert_eq!(keys["api_keys"], json!([]));
    let (status, sent) = send(&venue, 54, &register(0, &public())).await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    let (_, keys) = get(&venue, "/api/v1/apikeys?account_index=700&api_key_index=255").await;
    assert_eq!(
        (
            keys["api_keys"][0]["api_key_index"].clone(),
            keys["api_keys"][0]["public_key"].clone(),
            keys["api_keys"][0]["key_type"].clone(),
        ),
        (json!(3), json!(address().to_checksum(None)), json!(1))
    );
    assert_eq!(next_nonce(&venue).await, 1);
    let (status, sent) = send(&venue, 14, &create_order(1, (2, 10_000, 10_100), (1, 0, 0))).await;
    assert_eq!(status, StatusCode::OK, "{sent}");
}

/// A good-till-time bid below the book rests (open, its remainder whole),
/// and an immediate `CancelAllOrders` cancels it.
#[tokio::test]
async fn a_resting_order_is_open_until_cancel_all() {
    let venue = funded();
    assert_eq!(send(&venue, 14, &create_order(1, (5, 10_000, 9_900), (0, 1, 0))).await.0, StatusCode::OK);
    let (_, active) = get(&venue, "/api/v1/accountActiveOrders?account_index=700&market_id=0").await;
    let order = &active["orders"][0];
    assert_eq!((order["status"].clone(), order["remaining_base_amount"].clone()), (json!("open"), json!("1.0000")));
    assert_eq!((order["base_price"].clone(), order["base_size"].clone()), (json!(9_900), json!(10_000)));
    let cancel = json!({"AccountIndex": ACCOUNT, "ApiKeyIndex": KEY, "TimeInForce": 0, "Time": 0, "ExpiredAt": expiry(), "Nonce": 2, "Sig": ""});
    assert_eq!(send(&venue, 16, &cancel).await.0, StatusCode::OK);
    let (_, active) = get(&venue, "/api/v1/accountActiveOrders?account_index=700").await;
    assert_eq!(active["orders"], json!([]));
    let (_, orders) = get(&venue, "/api/v1/accountOrders?account_index=700&client_order_indexes=5").await;
    assert_eq!(orders["orders"].as_array().unwrap().len(), 1, "one row, no second record");
    assert_eq!(orders["orders"][0]["status"], "canceled");
}

/// A secure withdrawal is debited at once and waits for the L1 batch;
/// below 1 USDC or above what is available it is refused in Lighter's codes.
#[tokio::test]
async fn a_secure_withdrawal_waits_for_the_batch() {
    let venue = funded();
    assert_eq!(send(&venue, 13, &withdraw(1, 500_000)).await.1["code"], 21_116);
    assert_eq!(send(&venue, 13, &withdraw(1, 1_000_000_001)).await.1["code"], 21_117);
    let (status, sent) = send(&venue, 13, &withdraw(1, 100_000_000)).await;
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

/// Law: a secure withdrawal waits the real venue's delay, read from its
/// recorded `withdrawalDelay` answer, and the mirror serves that delay: not
/// claimable a second before it, claimable from it on.
#[tokio::test]
async fn a_withdrawal_waits_the_real_venues_delay() {
    let venue = funded();
    let seconds = crate::delay::parse(br#"{"seconds":1537}"#).unwrap();
    venue.read_withdrawal_delay(seconds, crate::now_ms()).unwrap();
    assert_eq!(get(&venue, "/api/v1/withdrawalDelay").await.1, json!({"seconds": 1537}));
    let requested = crate::now_ms();
    let (status, sent) = send(&venue, 13, &withdraw(1, 100_000_000)).await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    let queued = venue.read_state(|s| s.withdrawals[0].clone());
    assert!(queued.claimable_at_ms >= requested + 1_537_000, "{queued:?}");
    assert!(venue.due_withdrawals(requested + 1_536_000).is_empty(), "not before the venue's delay");
    assert_eq!(venue.due_withdrawals(queued.claimable_at_ms).len(), 1);
}

/// The served `orderBookDetails` is the source's document with the plane's
/// prices: a scenario's held price is what a client reads.
#[tokio::test]
async fn the_served_listing_carries_a_held_price() {
    let venue = funded();
    venue.market.hold_moved("ETH", "80".parse().unwrap(), diorama_market::hold::Hold::owned("test", 1)).unwrap();
    let (_, details) = get(&venue, "/api/v1/orderBookDetails?market_id=0").await;
    let eth = &details["order_book_details"][0];
    assert_eq!((eth["mark_price"].clone(), eth["index_price"].clone()), (json!("80.00"), json!("80.00")));
    assert_eq!(eth["min_initial_margin_fraction"], 200, "the rest is the source's own");
    let (_, book) = get(&venue, "/api/v1/orderBookOrders?market_id=0&limit=5").await;
    assert_eq!(book["bids"][0]["price"], "79.92", "the book moved with the price");
}

/// Law: the served `assetDetails` is the source's own documents, every
/// asset's terms as the venue states them, with the plane's index price
/// where the plane quotes the asset at the asset's own decimals (a held ETH
/// at 80 is `"80.000000"`), the source's otherwise; one asset asked is that
/// one, and an asset the venue has not is refused. Mutation: the route not
/// served, or the market's two price decimals used for the asset's six.
#[tokio::test]
async fn the_served_asset_details_are_the_sources_at_the_planes_price() {
    let venue = funded();
    venue.market.put_assets(crate::assets::tests::assets(), crate::now_ms());
    venue.market.hold_moved("ETH", "80".parse().unwrap(), diorama_market::hold::Hold::owned("test", 1)).unwrap();
    let (status, all) = get(&venue, "/api/v1/assetDetails").await;
    assert_eq!((status, all["asset_details"].as_array().map(Vec::len)), (StatusCode::OK, Some(13)), "{all}");
    let (_, one) = get(&venue, "/api/v1/assetDetails?asset_id=1").await;
    let eth = &one["asset_details"][0];
    assert_eq!(one["asset_details"].as_array().map(Vec::len), Some(1));
    assert_eq!((eth["symbol"].clone(), eth["index_price"].clone()), (json!("ETH"), json!("80.000000")));
    let terms = ["loan_to_value", "liquidation_threshold", "liquidation_factor", "liquidation_fee", "user_supply_cap"];
    let stated = ["0.8000", "0.9000", "0.9500", "0.020000", "6000.00000000"];
    assert_eq!(terms.map(|k| eth[k].clone()), stated.map(|v| json!(v)));
    let (_, usdc) = get(&venue, "/api/v1/assetDetails?asset_id=3").await;
    assert_eq!(usdc["asset_details"][0]["index_price"], "1.000000", "unquoted by the plane: the source's own");
    let (status, _) = get(&venue, "/api/v1/assetDetails?asset_id=99").await;
    assert_ne!(status, StatusCode::OK, "no such asset");
}

/// Every served resting order states an expiry in the future, about 28 days
/// past the venue's clock, as the venue's own do: a consumer that reads only
/// resting orders sees the book, never an order that lapsed at the epoch.
/// Mutation: `order_expiry: 0`.
#[tokio::test]
async fn a_served_resting_order_expires_in_the_future() {
    let venue = funded();
    let before = i64::try_from(crate::now_ms()).unwrap();
    let (_, book) = get(&venue, "/api/v1/orderBookOrders?market_id=0&limit=5").await;
    let orders: Vec<&Value> = ["bids", "asks"].iter().flat_map(|side| book[side].as_array().unwrap()).collect();
    assert!(!orders.is_empty(), "{book}");
    for order in orders {
        let expiry = order["order_expiry"].as_i64().unwrap();
        assert!(expiry >= before + 27 * 86_400_000 && expiry <= before + 29 * 86_400_000, "{order}");
    }
}

/// A pre-liquidated account (its value between the initial and maintenance
/// requirements) may only trade so that no position grows and its value to
/// maintenance ratio does not fall. 10 USDC, 1 ETH bought at 100.1, the mark
/// at 94: value 3.9 is below the initial 4.7 and above the maintenance 1.128.
async fn pre_liquidated() -> Arc<Venue> {
    let venue = funded_with(10_000_000);
    let (status, sent) = send(&venue, 14, &create_order(1, (1, 10_000, 10_100), (1, 0, 0))).await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    crate::venue::tests::quote(&venue.market, "94");
    venue
}

/// One sell of 0.5 ETH at `price` (an ask, IOC).
fn sell(nonce: i64, client: i64, price: u32) -> Value {
    let mut order = create_order(nonce, (client, 5_000, price), (0, 0, 0));
    order["IsAsk"] = json!(1);
    order
}

/// Lighter's pre-liquidation (`21111`): a growing order is refused and spends
/// no nonce; an order that shrinks the position but realizes a loss larger
/// than the maintenance it frees is refused; the same sell at the bid lifts the
/// ratio and executes.
#[tokio::test]
async fn pre_liquidation_refuses_growth_and_a_falling_ratio_but_allows_a_safe_reduction() {
    let venue = pre_liquidated().await;
    // Buy 0.1 ETH at 95: the position would grow — 21111, no nonce spent.
    let (status, refused) = send(&venue, 14, &create_order(2, (2, 1_000, 9_500), (0, 0, 0))).await;
    assert_eq!((status, refused["code"].clone()), (StatusCode::BAD_REQUEST, json!(21_111)));
    assert_eq!(next_nonce(&venue).await, 2, "the refusal spends no nonce");
    // Sell 0.5 ETH at 89.30 (the fat-finger lower edge): the realized loss
    // takes the value to 1.55 while the maintenance falls to 0.564 — the
    // ratio 2.75 is below 3.46, so the trade is refused.
    let (status, refused) = send(&venue, 14, &sell(2, 3, 8_930)).await;
    assert_eq!((status, refused["code"].clone()), (StatusCode::BAD_REQUEST, json!(21_111)));
    assert_eq!(next_nonce(&venue).await, 2);

    // The same sell at the bid, 93.90: the ratio rises from 3.46 to 6.83.
    let venue = pre_liquidated().await;
    let (status, sent) = send(&venue, 14, &sell(2, 4, 9_390)).await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    let (_, orders) = get(&venue, "/api/v1/accountOrders?account_index=700&client_order_indexes=4").await;
    assert_eq!(orders["orders"][0]["status"], "filled");
    let (_, account) = get(&venue, "/api/v1/account?by=index&value=700").await;
    assert_eq!(account["accounts"][0]["positions"][0]["position"], "0.5000");
    assert_eq!(next_nonce(&venue).await, 3);
}

/// The served margin requirement follows the mark — the same view the order
/// admission reads: a 1 ETH long opened at 100.1 (mark 100) reads the initial
/// 100 × 5 % = 5.00, and the mark at 120 reads 120 × 5 % = 6.00.
#[tokio::test]
async fn the_served_margin_requirement_follows_the_mark() {
    let venue = funded();
    let (status, sent) = send(&venue, 14, &create_order(1, (1, 10_000, 10_100), (1, 0, 0))).await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    let (_, account) = get(&venue, "/api/v1/account?by=index&value=700").await;
    let a = &account["accounts"][0];
    assert_eq!(a["cross_initial_margin_requirement"], "5.000000");
    assert_eq!(a["available_balance"], "994.900000");
    crate::venue::tests::quote(&venue.market, "120");
    let (_, account) = get(&venue, "/api/v1/account?by=index&value=700").await;
    let a = &account["accounts"][0];
    assert_eq!(a["total_asset_value"], "1019.900000", "1000 + 1 × (120 − 100.1)");
    assert_eq!(a["cross_initial_margin_requirement"], "6.000000", "120 × 5 %");
    assert_eq!(a["cross_maintenance_margin_requirement"], "1.440000", "120 × 1.2 %");
    assert_eq!(a["available_balance"], "1013.900000", "1019.9 − 6");
}

/// Each refusal the engine names reads back as its own Lighter status, by
/// kind and never by the reason's text: a reduce-only order on a flat
/// account, a post-only bid that would take the 100.10 ask, an IOC bid below
/// the ask with nothing to take, and a market buy 1000 USDC cannot margin.
#[tokio::test]
async fn each_engine_refusal_reads_back_as_its_lighter_status() {
    let venue = funded();
    let cases = [
        // (client, base, price), (type, time in force, reduce only), status
        ((51, 10_000, 9_900), (0, 1, 1), "canceled-reduce-only"),
        ((52, 10_000, 10_050), (0, 2, 0), "canceled-post-only"),
        ((53, 10_000, 9_900), (0, 0, 0), "canceled-not-enough-liquidity"),
        ((54, 10_000_000, 10_100), (1, 0, 0), "canceled-margin-not-allowed"),
    ];
    for (nonce, (order, kind, status)) in (1..).zip(cases) {
        let (code, sent) = send(&venue, 14, &create_order(nonce, order, kind)).await;
        assert_eq!(code, StatusCode::OK, "a refused order is an executed transaction: {sent}");
        let uri = format!("/api/v1/accountOrders?account_index=700&client_order_indexes={}", order.0);
        let (_, orders) = get(&venue, &uri).await;
        assert_eq!(orders["orders"][0]["status"], status, "client order {}", order.0);
    }
}

/// A venue that verifies signatures, its account 700 owned by the vectors'
/// owner and funded with 1000 USDC.
fn verified() -> Arc<Venue> {
    let venue = Arc::new(crate::venue::tests::venue_with(crate::venue::Signatures::verified()));
    let owner: Address = crate::signature::tests::vectors()["owner"].as_str().unwrap().parse().unwrap();
    venue.deposit("log:0", (ACCOUNT, owner), 1_000_000_000).unwrap();
    venue
}

/// lighter-go's signed transaction `name` (`fixtures/lighter-go.json`).
fn signed(name: &str) -> Value {
    let vectors = crate::signature::tests::vectors();
    let tx = vectors["transactions"].as_array().unwrap().iter().find(|t| t["name"] == name).unwrap().clone();
    serde_json::from_str(tx["tx_info"].as_str().unwrap()).unwrap()
}

/// `tx` signed by another secp256k1 key than the one registered (its own
/// hash, as a client of the wrong key would sign it).
fn signed_by_another_key(mut tx: Value) -> Value {
    use base64::Engine as _;
    use k256::ecdsa::signature::hazmat::PrehashSigner as _;
    let order: crate::tx::CreateOrder = serde_json::from_value(tx.clone()).unwrap();
    let hash = order.signed_hash(304).unwrap();
    let mut preimage = b"\x19Ethereum Signed Message:\n40".to_vec();
    preimage.extend_from_slice(&hash);
    let digest = alloy_primitives::keccak256(preimage);
    let other = k256::ecdsa::SigningKey::from_slice(&[0x33; 32]).unwrap();
    let signature: k256::ecdsa::Signature = other.sign_prehash(digest.as_slice()).unwrap();
    tx["Sig"] = json!(base64::engine::general_purpose::STANDARD.encode(signature.to_bytes()));
    tx
}

/// Lighter's page on ECDSA keys: a type-54 registration's transaction shows
/// its `PubKey` in `info` as an empty string, and the key's address in
/// `event_info.x`; the revoked key (0x02 and 32 zero bytes) is shown as it
/// is, in hex.
#[tokio::test]
async fn an_ecdsa_registrations_answer_hides_the_key_and_names_its_address() {
    let venue = deposited();
    let (status, sent) = send(&venue, 54, &register(0, &public())).await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    let hash = sent["tx_hash"].as_str().unwrap();
    let (_, tx) = get(&venue, &format!("/api/v1/tx?by=hash&value={hash}")).await;
    let info: Value = serde_json::from_str(tx["info"].as_str().unwrap()).unwrap();
    let event: Value = serde_json::from_str(tx["event_info"].as_str().unwrap()).unwrap();
    assert_eq!((info["PubKey"].clone(), info["AccountIndex"].clone()), (json!(""), json!(ACCOUNT)), "{info}");
    assert_eq!(event["x"], json!(address().to_checksum(None)), "{event}");
    let mut revoked = [0u8; 33];
    revoked[0] = 2;
    assert_eq!(crate::signature::ApiKey::Ecdsa(revoked).shown(), alloy_primitives::hex::encode(revoked));
}

/// With verification on, lighter-go's own key registration (the key's
/// signature and the owner's L1 signature) and its own signed market order
/// pass end to end. An order signed by another key is Lighter's `21120` and
/// spends no nonce; the same order unsigned is too; a registration whose L1
/// signature is not the owner's is `21504`.
#[tokio::test]
async fn lighter_gos_signatures_pass_and_another_keys_are_refused() {
    let venue = verified();
    let mut forged = signed("change_ecdsa_pub_key");
    forged["L1Sig"] = json!(format!("0x{}", "11".repeat(65)));
    let (status, refused) = send(&venue, 54, &forged).await;
    assert_eq!((status, refused["code"].clone()), (StatusCode::BAD_REQUEST, json!(21504)), "{refused}");
    let (status, sent) = send(&venue, 54, &signed("change_ecdsa_pub_key")).await;
    assert_eq!(status, StatusCode::OK, "lighter-go's registration: {sent}");

    let (status, refused) = send(&venue, 14, &signed_by_another_key(signed("create_order"))).await;
    assert_eq!((status, refused["code"].clone()), (StatusCode::BAD_REQUEST, json!(21120)), "{refused}");
    let mut unsigned = signed("create_order");
    unsigned["Sig"] = json!("");
    let (_, refused) = send(&venue, 14, &unsigned).await;
    assert_eq!(refused["code"], json!(21120), "{refused}");
    let (_, nonce) = get(&venue, "/api/v1/nextNonce?account_index=700&api_key_index=3").await;
    assert_eq!(nonce["nonce"], json!(1), "a refused signature spends no nonce");

    let (status, sent) = send(&venue, 14, &signed("create_order")).await;
    assert_eq!(status, StatusCode::OK, "lighter-go's order: {sent}");
    let position = venue.sim.account(diorama_market::id::AccountId::Index(ACCOUNT)).unwrap().unwrap();
    assert_eq!(position.positions["ETH"].szi, Decimal::ONE, "the order filled");
}

/// With verification on, the private reads take Lighter's auth token: none,
/// another account's, or one signed by an unregistered key index is `20013`;
/// lighter-go's own token reads the account's orders.
#[tokio::test]
async fn a_private_read_needs_the_accounts_auth_token() {
    let venue = verified();
    send(&venue, 54, &signed("change_ecdsa_pub_key")).await;
    let token = crate::signature::tests::vectors()["auth_token"].as_str().unwrap().to_string();
    let read = |auth: Option<String>, uri: &'static str| {
        let venue = venue.clone();
        async move {
            let mut request = Request::get(uri);
            if let Some(auth) = auth {
                request = request.header("authorization", auth);
            }
            call(&venue, request.body(Body::empty()).unwrap()).await
        }
    };
    let orders = "/api/v1/accountOrders?account_index=700&client_order_indexes=42";
    let (status, refused) = read(None, orders).await;
    assert_eq!((status, refused["code"].clone()), (StatusCode::BAD_REQUEST, json!(20013)), "{refused}");
    let (_, refused) = read(Some(token.replace(":3:", ":4:")), orders).await;
    assert_eq!(refused["code"], json!(20013), "key index 4 holds no key: {refused}");
    let (_, refused) = read(Some(token.clone()), "/api/v1/accountActiveOrders?account_index=701").await;
    assert_eq!(refused["code"], json!(20013), "another account: {refused}");
    let (status, served) = read(Some(token), orders).await;
    assert_eq!((status, served["code"].clone()), (StatusCode::OK, json!(200)), "{served}");
}

/// An account's limits as Lighter serves them (`GET /api/v1/accountLimits`,
/// lighter-python `AccountApi.account_limits` and `models/account_limits.py`):
/// a private read behind the account's auth token, as `accountOrders` is,
/// with every field the SDK's model requires. Every account here is
/// Lighter's Standard tier (`feeTiers`: `standard`, 0 maker and 0 taker
/// ticks), whose rates are the ones this simulator charges (`rules::rules`,
/// none), so a client that reads a trade's omitted fee rate by the current
/// tick reads the fee it was charged (DALOC's R8 reads it beside every
/// fill's trades). An unknown account is `21100`.
#[tokio::test]
async fn an_accounts_limits_state_the_standard_tier_it_is_charged_at() {
    let venue = verified();
    send(&venue, 54, &signed("change_ecdsa_pub_key")).await;
    let token = crate::signature::tests::vectors()["auth_token"].as_str().unwrap().to_string();
    let read = |auth: Option<String>, uri: &'static str| {
        let venue = venue.clone();
        async move {
            let mut request = Request::get(uri);
            if let Some(auth) = auth {
                request = request.header("authorization", auth);
            }
            call(&venue, request.body(Body::empty()).unwrap()).await
        }
    };
    let limits = "/api/v1/accountLimits?account_index=700";
    let (status, refused) = read(None, limits).await;
    assert_eq!((status, refused["code"].clone()), (StatusCode::BAD_REQUEST, json!(20013)), "{refused}");
    let (status, served) = read(Some(token), limits).await;
    assert_eq!(status, StatusCode::OK, "{served}");
    let tier = [
        ("code", json!(200)),
        ("user_tier", json!("standard")),
        ("user_tier_name", json!("standard")),
        ("current_maker_fee_tick", json!(0)),
        ("current_taker_fee_tick", json!(0)),
    ];
    for (field, stated) in tier {
        assert_eq!(served[field], stated, "{field}: {served}");
    }
    let required = [
        "max_llp_percentage", "can_create_public_pool", "max_llp_amount", "effective_lit_stakes", "leased_lit",
        "bo_user_tier_name", "bo_fee_rate",
    ];
    for field in required {
        assert!(served.get(field).is_some_and(|v| !v.is_null()), "{field}: {served}");
    }
    let (_, unknown) = get(&deposited(), "/api/v1/accountLimits?account_index=9").await;
    assert_eq!(unknown["code"], json!(21100), "{unknown}");
}

/// lighter-go's Schnorr transaction `name` as JSON.
fn schnorr_signed(name: &str) -> Value {
    serde_json::from_str(&crate::signature::tests::schnorr_tx(name).0).unwrap()
}

/// Lighter mainnet's scheme end to end, verification on: lighter-go's
/// `ChangePubKey` (type 8; the Schnorr key's signature and the owner's L1
/// one) registers the key, served as `key_type` 0; its signed market order
/// executes and the transaction is known by its 40-byte signed hash; a
/// signature of another hash is `21120` and spends no nonce; a
/// registration with a foreign L1 signature is `21504`; the Schnorr auth
/// token reads the account's orders.
#[tokio::test]
async fn lighter_mainnets_schnorr_keys_sign_and_are_verified() {
    let venue = verified();
    let mut forged = schnorr_signed("change_pub_key");
    forged["L1Sig"] = json!(format!("0x{}", "11".repeat(65)));
    let (_, refused) = send(&venue, 8, &forged).await;
    assert_eq!(refused["code"], json!(21504), "{refused}");
    let (status, sent) = send(&venue, 8, &schnorr_signed("change_pub_key")).await;
    assert_eq!(status, StatusCode::OK, "lighter-go's ChangePubKey: {sent}");
    let (_, keys) = get(&venue, "/api/v1/apikeys?account_index=700&api_key_index=3").await;
    assert_eq!(keys["api_keys"][0]["key_type"], json!(0), "{keys}");

    let mut other = schnorr_signed("create_order");
    other["Sig"] = schnorr_signed("withdraw")["Sig"].clone();
    let (_, refused) = send(&venue, 14, &other).await;
    assert_eq!(refused["code"], json!(21120), "{refused}");
    let (_, nonce) = get(&venue, "/api/v1/nextNonce?account_index=700&api_key_index=3").await;
    assert_eq!(nonce["nonce"], json!(1), "a refused signature spends no nonce");

    let (status, sent) = send(&venue, 14, &schnorr_signed("create_order")).await;
    assert_eq!(status, StatusCode::OK, "lighter-go's Schnorr order: {sent}");
    let signed_hash = crate::signature::tests::schnorr_tx("create_order").1;
    assert_eq!(sent["tx_hash"], json!(signed_hash), "known by its signed hash");
    let (_, tx) = get(&venue, &format!("/api/v1/tx?by=hash&value={signed_hash}")).await;
    assert_eq!(tx["type"], json!(14), "{tx}");

    let token = crate::signature::tests::schnorr_vectors()["auth_token"]["token"].as_str().unwrap().to_string();
    let request = Request::get("/api/v1/accountOrders?account_index=700&client_order_indexes=42")
        .header("authorization", token)
        .body(Body::empty())
        .unwrap();
    let (status, orders) = call(&venue, request).await;
    assert_eq!((status, orders["orders"][0]["status"].clone()), (StatusCode::OK, json!("filled")), "{orders}");
}

/// The root answers Lighter mainnet's status document: `status` 200, its
/// `network_id`, and the venue's clock as unix seconds, the shape a client
/// reads Lighter's time from (it was 404, and a client confirming against
/// the venue's clock failed every step).
#[tokio::test]
async fn the_root_answers_lighters_status_document() {
    let venue = Arc::new(venue());
    let before = crate::now_ms() / 1000;
    let (status, body) = get(&venue, "/").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!((body["status"].clone(), body["network_id"].clone()), (json!(200), json!(1)));
    let timestamp = body["timestamp"].as_u64().expect("unix seconds");
    assert!(timestamp >= before && timestamp <= crate::now_ms() / 1000, "{body}");
    let keys: Vec<&String> = body.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["network_id", "status", "timestamp"]);
}


/// The engine's funding payments are Lighter's `positionFunding`: a 1 ETH
/// long at 100 paying 0.01 % over three hour boundaries reads back as three
/// payments, each served once, newest first, two to a page with
/// `next_cursor` and the last page short with none, in the fields a client
/// reads (`market_id`, `timestamp` in seconds, `change` what the account
/// received); `start_timestamp` (ms) and `side` filter; a limit out of 1-100
/// is 20001 and an unknown account 21100, as on mainnet.
#[tokio::test]
async fn the_engines_funding_payments_are_served_once_newest_first_and_paged() {
    use diorama_market::market::Market as _;
    let venue = funded();
    let (status, sent) = send(&venue, 14, &create_order(1, (42, 10_000, 10_100), (1, 0, 0))).await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    // the venue publishes 0.01 % an hour; the first pass stamps the account's
    // funding baseline, the next pays every boundary since, three hours on
    let now = crate::now_ms();
    let quote = diorama_market::plane::Quote { mark: Decimal::from(100), oracle: Decimal::from(100), funding: "0.0001".parse().unwrap() };
    venue.market.plane().put_quote("ETH", quote, now);
    venue.sim.accrue_all(&*venue.market, now).unwrap();
    venue.sim.accrue_all(&*venue.market, now + 3 * 3_600_000).unwrap();
    let paid = venue.sim.user_fundings(diorama_market::id::AccountId::Index(ACCOUNT), 0).unwrap();
    assert_eq!(paid.len(), 3, "three hour boundaries: {paid:?}");

    let base = "/api/v1/positionFunding?account_index=700";
    let (status, first) = get(&venue, &format!("{base}&limit=2")).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let page = first["position_fundings"].as_array().unwrap();
    let times: Vec<u64> = page.iter().map(|p| p["timestamp"].as_u64().unwrap()).collect();
    assert_eq!(times, vec![paid[2].time / 1000, paid[1].time / 1000], "newest first, in seconds");
    let newest = &page[0];
    assert_eq!(
        (newest["market_id"].clone(), newest["change"].clone(), newest["rate"].clone()),
        (json!(0), json!("-0.010000"), json!("0.000100")),
        "1 × 100 × 0.01 %, paid by the long"
    );
    assert_eq!((newest["position_size"].clone(), newest["position_side"].clone()), (json!("1.0000"), json!("long")));
    assert_eq!(newest["discount"], "0.000000");
    let cursor = first["next_cursor"].as_str().expect("a full page names the next");
    let (_, second) = get(&venue, &format!("{base}&limit=2&cursor={cursor}")).await;
    let last = second["position_fundings"].as_array().unwrap();
    assert_eq!(last.len(), 1, "{second}");
    assert_eq!(last[0]["timestamp"].as_u64(), Some(paid[0].time / 1000));
    assert!(second.get("next_cursor").is_none(), "a short last page names none: {second}");
    let mut ids: Vec<u64> = page.iter().chain(last).map(|p| p["funding_id"].as_u64().unwrap()).collect();
    ids.dedup();
    assert_eq!(ids.len(), 3, "each payment once across the pages");

    let (_, since) = get(&venue, &format!("{base}&limit=100&start_timestamp={}", paid[1].time)).await;
    assert_eq!(since["position_fundings"].as_array().unwrap().len(), 2, "start_timestamp is inclusive, in ms");
    let (_, shorts) = get(&venue, &format!("{base}&limit=100&side=short")).await;
    assert_eq!(shorts["position_fundings"], json!([]), "the account is long");
    for limit in ["0", "101"] {
        let (status, refused) = get(&venue, &format!("{base}&limit={limit}")).await;
        assert_eq!((status, refused["code"].clone()), (StatusCode::BAD_REQUEST, json!(20_001)), "limit {limit}");
    }
    let (status, unknown) = get(&venue, "/api/v1/positionFunding?account_index=999&limit=5").await;
    assert_eq!((status, unknown["code"].clone()), (StatusCode::BAD_REQUEST, json!(21_100)));
}

/// The venue's recorded `trades` rows (`fixtures/trades.json`).
fn recorded_trades() -> Value {
    serde_json::from_str(include_str!("../fixtures/trades.json")).expect("the recorded trades")
}

/// `Trade`'s documented fields and the ones it requires (docs.lighter.xyz,
/// "trades").
const TRADE_FIELDS: [&str; 51] = [
    "trade_id", "tx_hash", "type", "market_id", "size", "price", "usd_amount", "ask_id", "bid_id", "ask_account_id",
    "bid_account_id", "is_maker_ask", "block_height", "timestamp", "taker_fee", "taker_position_size_before",
    "taker_entry_quote_before", "taker_initial_margin_fraction_before", "taker_position_sign_changed", "maker_fee",
    "maker_position_size_before", "maker_entry_quote_before", "maker_initial_margin_fraction_before",
    "maker_position_sign_changed", "transaction_time", "bid_account_pnl", "ask_account_pnl", "ask_client_id",
    "bid_client_id", "ask_client_id_str", "bid_client_id_str", "ask_id_str", "bid_id_str", "trade_id_str",
    "integrator_maker_fee", "integrator_maker_fee_collector_index", "integrator_taker_fee",
    "integrator_taker_fee_collector_index", "taker_allocated_margin_usdc_before",
    "taker_allocated_margin_usdc_after", "maker_allocated_margin_usdc_before", "maker_allocated_margin_usdc_after",
    "bid_order_version", "ask_order_version", "market_symbol", "market_kind", "code", "message", "next_cursor",
    "trades", "type",
];
const TRADE_REQUIRED: [&str; 24] = [
    "trade_id", "trade_id_str", "tx_hash", "type", "market_id", "market_symbol", "size", "price", "usd_amount",
    "ask_id", "bid_id", "ask_client_id", "ask_client_id_str", "bid_client_id", "bid_client_id_str", "ask_account_id",
    "bid_account_id", "is_maker_ask", "block_height", "timestamp", "transaction_time", "ask_order_version",
    "bid_order_version", "market_kind",
];

/// A served row has the venue's shape: every key documented, every required
/// key present, and each value of the kind the recorded rows carry.
fn venue_shaped(row: &Value) {
    let recorded = recorded_trades();
    let fields = row.as_object().expect("a trade is an object");
    for key in fields.keys() {
        assert!(TRADE_FIELDS.contains(&key.as_str()), "`{key}` is not a field of the venue's Trade");
    }
    for key in TRADE_REQUIRED {
        assert!(fields.contains_key(key), "the venue requires `{key}`: {row}");
    }
    for sample in [&recorded["trade"], &recorded["liquidation"]] {
        for (key, value) in fields {
            if let Some(theirs) = sample.get(key) {
                let kind = |v: &Value| (v.is_string(), v.is_boolean(), v.is_number());
                assert_eq!(kind(value), kind(theirs), "`{key}`: {value} against the venue's {theirs}");
            }
        }
    }
}

/// Law: the public trade record shows what was done to an account, in the
/// venue's shape. 10 USDC, 1 ETH bought at 100.1 (an order: `trade`, the
/// account on the bid, its client index and its `sendTx` hash); the mark
/// falls to 85, the account is under water and the LLP takes the position
/// over (a `liquidation`: the account on the ask, the LLP on the bid).
/// `type=liquidation` selects the one, newest first, without an auth token.
#[tokio::test]
async fn the_trade_record_shows_an_order_and_a_liquidation_in_the_venues_shape() {
    let venue = funded_with(10_000_000);
    venue.seed_llp(1_000_000).unwrap();
    let (status, sent) = send(&venue, 14, &create_order(1, (7, 10_000, 10_100), (1, 0, 0))).await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    crate::venue::tests::quote(&venue.market, "85");
    venue.tick().unwrap();
    let (status, page) = get(&venue, "/api/v1/trades?account_index=700&sort_by=timestamp&limit=10").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let rows = page["trades"].as_array().expect("trades");
    assert_eq!(rows.len(), 2, "{page}");
    let (liquidation, order) = (&rows[0], &rows[1]);
    assert_eq!((liquidation["type"].as_str(), liquidation["ask_account_id"].as_u64()), (Some("liquidation"), Some(ACCOUNT)));
    assert_eq!((liquidation["bid_account_id"].as_u64(), liquidation["size"].as_str()), (Some(venue.settings.llp), Some("1.0000")));
    assert_eq!((order["type"].as_str(), order["bid_account_id"].as_u64(), order["bid_client_id"].as_i64()), (Some("trade"), Some(ACCOUNT), Some(7)));
    assert_eq!(order["tx_hash"], sent["tx_hash"], "the order's own transaction");
    assert_eq!((order["is_maker_ask"].as_bool(), order["taker_position_size_before"].as_str()), (Some(true), Some("0.0000")));
    for row in rows {
        venue_shaped(row);
    }
    let (_, liquidations) = get(&venue, "/api/v1/trades?account_index=700&sort_by=trade_id&limit=10&type=liquidation").await;
    assert_eq!(liquidations["trades"].as_array().map(Vec::len), Some(1), "{liquidations}");
}

/// Law: the trade record's refusals are the venue's (recorded 2026-12-09):
/// no `sort_by`, or a `limit` over 100, is `20001 invalid param `; an account
/// the venue does not hold is `21100 account not found: <index>`.
#[tokio::test]
async fn the_trade_records_refusals_are_the_venues() {
    let venue = funded();
    let (status, body) = get(&venue, "/api/v1/trades?account_index=700&limit=2").await;
    assert_eq!((status, body), (StatusCode::BAD_REQUEST, json!({"code": 20001, "message": "invalid param "})));
    let (_, body) = get(&venue, "/api/v1/trades?account_index=700&sort_by=timestamp&limit=101").await;
    assert_eq!(body, json!({"code": 20001, "message": "invalid param "}));
    let (_, body) = get(&venue, "/api/v1/trades?account_index=999999999999&sort_by=timestamp&limit=2").await;
    assert_eq!(body, json!({"code": 21100, "message": "account not found: 999999999999"}));
}


/// The printed collateral and every printed funding `change` of `ACCOUNT`,
/// as a client reads them: the account, and `positionFunding` page by page.
async fn printed_funding(venue: &Arc<Venue>) -> (Decimal, Vec<Decimal>) {
    let (_, account) = get(venue, "/api/v1/account?by=index&value=700").await;
    let collateral = account["accounts"][0]["collateral"].as_str().expect("collateral").parse().expect("decimal");
    let (mut changes, mut cursor) = (Vec::new(), String::new());
    loop {
        let (_, page) = get(venue, &format!("/api/v1/positionFunding?account_index=700&limit=100{cursor}")).await;
        let rows = page["position_fundings"].as_array().expect("rows");
        changes.extend(rows.iter().map(|row| row["change"].as_str().expect("change").parse::<Decimal>().expect("decimal")));
        match page["next_cursor"].as_str() {
            Some(next) => cursor = format!("&cursor={next}"),
            None => return (collateral, changes),
        }
    }
}

/// Law: what Lighter prints of funding adds up, to the micro. Over 120
/// funding hours, each with a random position (side, and a size on the
/// market's 4 decimals up to 5 ETH), a random oracle price (2 decimals, 50
/// to 5,000) and a random rate (6 decimals, up to ±0.0300 %), the printed
/// funding `change`s sum exactly to the change of the printed collateral:
/// the balance is held in whole base units (Lighter's USDC, 6 decimals,
/// tick size 1) and each change is the balance's own difference, so a
/// reconciler never meets a micro the venue would not produce.
#[tokio::test]
async fn printed_funding_changes_sum_to_the_printed_collateral_change() {
    use diorama_market::engine::account::Position;
    use diorama_market::id::AccountId;
    use diorama_market::market::Market as _;
    use diorama_market::mode::MarginMode;
    const HOURS: u64 = 120;
    let venue = deposited();
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut draw = move |below: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        i64::try_from(seed % below).expect("small")
    };
    let start = (crate::now_ms() / 3_600_000 + 1) * 3_600_000;
    let quote = |px: Decimal, rate: Decimal| diorama_market::plane::Quote { mark: px, oracle: px, funding: rate };
    venue.market.plane().put_quote("ETH", quote(Decimal::from(100), Decimal::ZERO), start);
    venue.sim.accrue_all(&*venue.market, start).unwrap();
    let (before, none) = printed_funding(&venue).await;
    assert!(none.is_empty());
    for hour in 1..=HOURS {
        let size = Decimal::new(draw(50_000) + 1, 4) * if draw(2) == 0 { Decimal::ONE } else { Decimal::NEGATIVE_ONE };
        let position = Position { szi: size, entry_px: Decimal::from(100), leverage: MarginMode::Cross, leverage_value: 10, margin_used: Decimal::ZERO, isolated_margin: Decimal::ZERO, funding_all_time: Decimal::ZERO, funding_since_open: Decimal::ZERO, funding_since_change: Decimal::ZERO };
        venue.sim.with_account(AccountId::Index(ACCOUNT), |a| { a.positions.insert("ETH".into(), position); Ok(()) }).unwrap();
        let (px, rate) = (Decimal::new(draw(495_001) + 5_000, 2), Decimal::new(draw(601) - 300, 6));
        venue.market.plane().put_quote("ETH", quote(px, rate), start + hour * 3_600_000 - 1_000);
        venue.sim.accrue_all(&*venue.market, start + hour * 3_600_000).unwrap();
    }
    let (after, changes) = printed_funding(&venue).await;
    assert!(changes.len() >= 100, "most hours pay: {}", changes.len());
    let paid: Decimal = changes.iter().sum();
    assert_eq!(paid, after - before, "{} hours: Σ change {paid} against collateral {before} → {after}", changes.len());
}

/// A venue persisting in `dir` (keyless, ETH quoted at 100).
fn persisted(dir: &std::path::Path) -> Arc<Venue> {
    let market = Arc::new(crate::market::LighterMarket::memory(vec!["ETH".to_string()]));
    market.put_listing(crate::listing::tests::listing());
    crate::venue::tests::quote(&market, "100");
    let settings = crate::venue::tests::settings(crate::venue::Signatures::unverified());
    Arc::new(Venue::load(dir, market, settings).unwrap())
}

/// A fresh directory for one test's files.
fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("diorama-lighter-{name}-{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// An L1 transaction hash made of one byte.
fn l1(byte: u8) -> String {
    format!("0x{}", format!("{byte:02x}").repeat(32))
}

/// The account's deposit and withdrawal history, as a client reads them.
async fn histories(venue: &Arc<Venue>) -> (Value, Value) {
    let deposits = get(venue, &format!("/api/v1/deposit/history?account_index={ACCOUNT}&l1_address={}", owner())).await.1;
    let withdraws = get(venue, &format!("/api/v1/withdraw/history?account_index={ACCOUNT}")).await.1;
    (deposits, withdraws)
}

/// Law: each deposit and withdrawal the sim executed appears once in its
/// history, in order (newest first), and the same after a restart: a log
/// credited twice is one deposit, a secure withdrawal is `pending` under the
/// transaction that requested it.
#[tokio::test]
async fn each_deposit_and_withdrawal_appears_once_in_its_history_in_order_across_a_restart() {
    let dir = scratch("history");
    let venue = persisted(&dir);
    venue.deposit(&format!("{}:0", l1(1)), (ACCOUNT, owner()), 1_000_000_000).unwrap();
    venue.send_tx(54, &register(0, &public()).to_string()).unwrap();
    venue.deposit(&format!("{}:3", l1(2)), (ACCOUNT, owner()), 500_000_000).unwrap();
    assert_eq!(venue.deposit(&format!("{}:3", l1(2)), (ACCOUNT, owner()), 500_000_000).unwrap(), None, "a log credits once");
    let (status, sent) = send(&venue, 13, &withdraw(1, 100_000_000)).await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    venue.deposit(&format!("{}:0", l1(3)), (ACCOUNT, owner()), 5_000_000).unwrap();
    let (deposits, withdraws) = histories(&venue).await;
    let field = |v: &Value, list: &str, name: &str| v[list].as_array().unwrap().iter().map(|i| i[name].clone()).collect::<Vec<_>>();
    assert_eq!(field(&deposits, "deposits", "amount"), [json!("5"), json!("500"), json!("1000")], "newest first: {deposits}");
    assert_eq!(field(&deposits, "deposits", "l1_tx_hash"), [json!(l1(3)), json!(l1(2)), json!(l1(1))]);
    assert_eq!(field(&deposits, "deposits", "status"), vec![json!("completed"); 3]);
    assert_eq!(deposits["cursor"], "", "one page");
    assert_eq!(field(&withdraws, "withdraws", "l2_tx_hash"), [sent["tx_hash"].clone()]);
    assert_eq!(
        (withdraws["withdraws"][0]["amount"].clone(), withdraws["withdraws"][0]["status"].clone(), withdraws["withdraws"][0]["type"].clone()),
        (json!("100"), json!("pending"), json!("secure"))
    );
    venue.sim.save().unwrap();
    drop(venue);
    let resumed = persisted(&dir);
    assert_eq!(histories(&resumed).await, (deposits, withdraws), "the same history after a restart");
    std::fs::remove_dir_all(&dir).ok();
}

/// Law: moves made before the history existed get their rows once: a
/// withdrawal at the venue's start, from its transaction; a deposit when the
/// gateway reads its log back (never one this venue did not credit); a
/// second start adds nothing.
#[tokio::test]
async fn a_history_from_before_its_rows_is_backfilled_once() {
    let dir = scratch("backfill");
    let venue = persisted(&dir);
    let id = format!("{}:0", l1(1));
    venue.deposit(&id, (ACCOUNT, owner()), 1_000_000_000).unwrap();
    venue.send_tx(54, &register(0, &public()).to_string()).unwrap();
    let (_, sent) = send(&venue, 13, &withdraw(1, 100_000_000)).await;
    venue.sim.with_state(|s| { s.transfer_ledger.clear(); Ok(()) }).unwrap();
    venue.sim.save().unwrap();
    drop(venue);
    let resumed = persisted(&dir);
    let (deposits, withdraws) = histories(&resumed).await;
    assert_eq!(withdraws["withdraws"].as_array().unwrap().len(), 1, "{withdraws}");
    assert_eq!(withdraws["withdraws"][0]["l2_tx_hash"], sent["tx_hash"]);
    assert!(deposits["deposits"].as_array().unwrap().is_empty(), "a deposit waits for its log");
    assert!(resumed.backfill_deposit(&id, ACCOUNT, 1_000_000_000, 7_000).unwrap());
    assert!(!resumed.backfill_deposit(&id, ACCOUNT, 1_000_000_000, 7_000).unwrap(), "once");
    assert!(!resumed.backfill_deposit(&format!("{}:9", l1(9)), ACCOUNT, 1, 1).unwrap(), "never credited here");
    let (deposits, _) = histories(&resumed).await;
    assert_eq!((deposits["deposits"][0]["amount"].clone(), deposits["deposits"][0]["timestamp"].clone()), (json!("1000"), json!(7)));
    resumed.sim.save().unwrap();
    drop(resumed);
    let again = persisted(&dir);
    assert_eq!(histories(&again).await.1["withdraws"].as_array().unwrap().len(), 1, "a second start adds nothing");
    std::fs::remove_dir_all(&dir).ok();
}

/// A form post with `auth` in the `authorization` header.
async fn post_form(venue: &Arc<Venue>, uri: &str, auth: &str, form: &[(&str, String)]) -> (StatusCode, Value) {
    let body = serde_urlencoded::to_string(form).unwrap();
    let request = Request::post(uri)
        .header("authorization", auth)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    call(venue, request).await
}

/// A read with `auth` in the `authorization` header.
async fn read_with(venue: &Arc<Venue>, auth: &str, uri: &str) -> (StatusCode, Value) {
    call(venue, Request::get(uri).header("authorization", auth).body(Body::empty()).unwrap()).await
}

/// Law: an API key's token creates a read-only token (`ro:{account}:single:…`,
/// `read.*`, a life of 5 minutes to 10 years); it reads the account's
/// histories and private reads, signs nothing (it cannot create a token),
/// and reads nothing once revoked; a token of the right shape the venue did
/// not issue reads nothing.
#[tokio::test]
async fn a_read_only_token_reads_its_account_and_signs_nothing() {
    let venue = verified();
    send(&venue, 54, &signed("change_ecdsa_pub_key")).await;
    let key = crate::signature::tests::vectors()["auth_token"].as_str().unwrap().to_string();
    let owner = crate::signature::tests::vectors()["owner"].as_str().unwrap().to_string();
    let now = crate::now_ms() / 1000;
    let form = |expiry: u64| vec![("name", "dash".to_string()), ("account_index", "700".to_string()), ("expiry", expiry.to_string()), ("sub_account_access", "false".to_string())];
    let (_, refused) = post_form(&venue, "/api/v1/tokens/create", &key, &form(now + 60)).await;
    assert_eq!(refused["code"], json!(20001), "a minute is too short a life: {refused}");
    let (status, made) = post_form(&venue, "/api/v1/tokens/create", &key, &form(now + 3_600)).await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let ro = made["api_token"].as_str().unwrap().to_string();
    assert!(ro.starts_with(&format!("ro:700:single:{}:", now + 3_600)), "{ro}");
    assert_eq!(made["scopes"], "read.*");
    for uri in [
        "/api/v1/withdraw/history?account_index=700".to_string(),
        format!("/api/v1/deposit/history?account_index=700&l1_address={owner}"),
        "/api/v1/accountOrders?account_index=700&client_order_indexes=42".to_string(),
    ] {
        let (status, served) = read_with(&venue, &ro, &uri).await;
        assert_eq!((status, served["code"].clone()), (StatusCode::OK, json!(200)), "{uri}: {served}");
    }
    let (_, refused) = post_form(&venue, "/api/v1/tokens/create", &ro, &form(now + 3_600)).await;
    assert_eq!(refused["code"], json!(20013), "a read-only token signs nothing: {refused}");
    let (_, listed) = read_with(&venue, &key, "/api/v1/tokens?account_index=700").await;
    assert_eq!(listed["api_tokens"].as_array().unwrap().len(), 1, "{listed}");
    let forged = format!("ro:700:single:{}:{}", now + 3_600, "0".repeat(32));
    assert_eq!(read_with(&venue, &forged, "/api/v1/withdraw/history?account_index=700").await.1["code"], json!(20013));
    let (_, revoked) = post_form(&venue, "/api/v1/tokens/revoke", &key, &[("token_id", "1".to_string()), ("account_index", "700".to_string())]).await;
    assert_eq!(revoked, json!({"code": 200, "token_id": 1, "revoked": true}));
    assert_eq!(read_with(&venue, &ro, "/api/v1/withdraw/history?account_index=700").await.1["code"], json!(20013), "revoked");
}

/// Law: a feed that is down is said in the data, never by leaving the
/// network. With ETH last observed 40 s ago (the venue's own outage,
/// 2026-12-13 13:01-13:11Z), the readiness probe's question (`/healthz`, the
/// state serves) still answers yes, the startup gate's (`/readyz`, the plane
/// serves) names the stale market, and an order on the stale book is
/// answered, 200, as Lighter answers an order its engine refuses: a canceled
/// order inside an executed transaction.
#[tokio::test]
async fn a_stale_feed_is_answered_in_the_data_and_the_venue_stays_up() {
    use diorama_market::control::VenueControl;
    use diorama_market::market::Market;
    let venue = funded();
    let then = crate::now_ms() - 40_000;
    let book = venue.market.plane().book("ETH", then).expect("the quoted book");
    venue.market.plane().put_book(book, then);
    let quote = diorama_market::plane::Quote { mark: Decimal::from(100), oracle: Decimal::from(100), funding: Decimal::ZERO };
    venue.market.plane().put_quote("ETH", quote, then);

    assert!(VenueControl::live(venue.as_ref()).is_ok(), "the readiness probe's question: the state serves");
    let gate = VenueControl::ready(venue.as_ref()).unwrap_err().to_string();
    assert!(gate.contains("ETH"), "the startup gate names the stale market: {gate}");

    let (status, sent) = send(&venue, 14, &create_order(1, (5, 10_000, 10_100), (0, 0, 0))).await;
    assert_eq!(status, StatusCode::OK, "an answer, never a refused connection: {sent}");
    let (_, orders) = get(&venue, "/api/v1/accountOrders?account_index=700&client_order_indexes=5").await;
    assert!(orders["orders"][0]["status"].as_str().unwrap().starts_with("canceled"), "{orders}");
}

/// Law (LIGHTER's E1 via ORCH, 22 Dec 2026: the mirror serves `account_all`
/// as the venue does; RISK: it must push EVERY change): a subscription is
/// answered by its snapshot (`subscribed/account_all`, the account's assets
/// and no position yet), then nothing while nothing changes; a fill is TWO
/// updates, as the venue splits them (SIM's captures, 22 Dec 2026: the LLP's
/// 53,106 updates and two accounts' 23:00Z funding never mix kinds): first
/// the state (the opened position, with `transaction_time`), then the trade
/// under its market (no `transaction_time`, `positions` empty, `assets`
/// null); funding paid over three hour boundaries is one funding-only update
/// carrying the three payments under the market, without `transaction_time`;
/// a mark move is a state update of the position alone (`assets` null, no
/// trade, no funding); an account the venue does not know is `30005 Invalid
/// Channel`. Mutations: without the channel every subscription is `30005`;
/// one merged update per tick carries the trade beside the position.
#[tokio::test]
async fn account_all_sends_a_snapshot_then_every_change() {
    use diorama_follow::serve::Served as _;
    use diorama_market::market::Market as _;
    let venue = funded();
    let server = crate::serve::StreamServer::new(venue.market.clone()).with_venue(venue.clone());
    let mut subs = Vec::new();
    let unknown = server.request(r#"{"type":"subscribe","channel":"account_all/999"}"#, &mut subs);
    assert_eq!(unknown.map(|t| serde_json::from_str::<Value>(&t).unwrap()), Some(json!({"error": {"code": 30005, "message": "Invalid Channel"}})));
    assert_eq!(server.request(r#"{"type":"subscribe","channel":"account_all/700"}"#, &mut subs), None, "the snapshot answers");
    let frames = |subs: &mut Vec<crate::serve::Live>| -> Vec<Value> {
        server.pushes(&mut subs[0], crate::now_ms()).iter().map(|t| serde_json::from_str(t).unwrap()).collect()
    };
    let snap = frames(&mut subs);
    assert_eq!(snap.len(), 1);
    assert_eq!((snap[0]["type"].clone(), snap[0]["channel"].clone(), snap[0]["account"].clone()), (json!("subscribed/account_all"), json!("account_all:700"), json!(700)));
    assert_eq!((snap[0]["positions"].clone(), snap[0]["trades"].clone(), snap[0]["funding_histories"].clone()), (json!({}), json!({}), json!({})));
    assert_eq!(snap[0]["assets"]["3"]["symbol"], "USDC");
    assert!(frames(&mut subs).is_empty(), "nothing changed, nothing sent");

    let (status, sent) = send(&venue, 14, &create_order(1, (42, 10_000, 10_100), (1, 0, 0))).await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    let fill = frames(&mut subs);
    assert_eq!(fill.len(), 2, "the state, then the trade: {fill:?}");
    assert!(fill.iter().all(|f| f["type"] == "update/account_all"));
    assert_eq!(fill[0]["positions"]["0"]["position"], "1.0000");
    assert!(fill[0]["transaction_time"].is_u64(), "a state update is stamped: {}", fill[0]);
    assert_eq!((fill[0]["trades"].clone(), fill[0]["funding_histories"].clone()), (json!({}), json!({})));
    assert_eq!(fill[1]["trades"]["0"].as_array().map(Vec::len), Some(1), "{}", fill[1]);
    assert_eq!(fill[1]["trades"]["0"][0]["bid_account_id"], json!(700));
    assert_eq!((fill[1]["positions"].clone(), fill[1]["assets"].clone()), (json!({}), Value::Null));
    assert!(fill[1].get("transaction_time").is_none(), "a trades update is not stamped: {}", fill[1]);
    assert!(frames(&mut subs).is_empty(), "each change once");

    let now = crate::now_ms();
    let quote = diorama_market::plane::Quote { mark: Decimal::from(100), oracle: Decimal::from(100), funding: "0.0001".parse().unwrap() };
    venue.market.plane().put_quote("ETH", quote, now);
    venue.sim.accrue_all(&*venue.market, now).unwrap();
    venue.sim.accrue_all(&*venue.market, now + 3 * 3_600_000).unwrap();
    let funded = frames(&mut subs);
    // The payment also moves the position's funding total, so the mirror sends
    // a state update beside it; whether the venue does is not yet measured
    // (the 23:00Z capture's positions were equity perps after hours).
    let funded: Vec<Value> = funded.into_iter().filter(|f| f["funding_histories"] != json!({})).collect();
    assert_eq!(funded.len(), 1, "{funded:?}");
    assert_eq!(funded[0]["funding_histories"]["0"].as_array().map(Vec::len), Some(3), "{}", funded[0]);
    assert_eq!(funded[0]["funding_histories"]["0"][0]["position_side"], "long");
    assert_eq!((funded[0]["trades"].clone(), funded[0]["positions"].clone(), funded[0]["assets"].clone()), (json!({}), json!({}), Value::Null));
    assert!(funded[0].get("transaction_time").is_none(), "a funding update is not stamped: {}", funded[0]);
    assert!(frames(&mut subs).is_empty(), "each payment once");

    let moved = diorama_market::plane::Quote { mark: Decimal::from(110), oracle: Decimal::from(110), funding: "0.0001".parse().unwrap() };
    venue.market.plane().put_quote("ETH", moved, crate::now_ms());
    let marked = frames(&mut subs);
    assert_eq!(marked.len(), 1, "{marked:?}");
    assert_ne!(marked[0]["positions"]["0"]["unrealized_pnl"], fill[0]["positions"]["0"]["unrealized_pnl"], "the mark moved the position's figures");
    assert!(marked[0]["transaction_time"].is_u64());
    assert_eq!((marked[0]["trades"].clone(), marked[0]["funding_histories"].clone()), (json!({}), json!({})));
}

/// Law (ORCH 22 Dec 2026, the lighter enforcer: DALOC's strict reading of
/// Lighter's limits, from the unit): every request on the API port spends
/// from the deployment's one minute of 60, `sendTx`, reads and the status
/// alike, so the 61st in a minute is Lighter's 429 and is not served; the
/// stream's client messages share one minute of 200, so the 201st is 30009
/// and a subscription it asks for is not made. Mutation: without the
/// enforcer the 61st request is served and the 201st message answered.
#[tokio::test]
async fn the_deployment_spends_one_minute_of_requests_and_one_of_messages() {
    use diorama_follow::serve::Served as _;
    let venue = funded();
    let limits = crate::follow::unit_limits();
    for i in 0..limits.rest_per_minute {
        let (status, body) = if i % 2 == 0 { get(&venue, "/").await } else { get(&venue, "/api/v1/nextNonce?account_index=700&api_key_index=3").await };
        assert_eq!(status, StatusCode::OK, "request {i}: {body}");
    }
    let (status, body) = get(&venue, "/api/v1/nextNonce?account_index=700&api_key_index=3").await;
    assert_eq!((status, body), (StatusCode::TOO_MANY_REQUESTS, json!({"code": 429, "message": "Too Many Requests"})), "the 61st in the minute");
    let (status, _) = send(&venue, 14, &create_order(1, (42, 10_000, 10_100), (1, 0, 0))).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "sendTx spends from the same minute");

    let server = crate::serve::StreamServer::new(venue.market.clone()).with_venue(venue.clone());
    let mut subs = Vec::new();
    for i in 0..limits.ws_messages_per_minute {
        assert_eq!(server.request(r#"{"type":"ping"}"#, &mut subs).as_deref(), Some(r#"{"type":"pong"}"#), "message {i}");
    }
    let refused = server.request(r#"{"type":"subscribe","channel":"account_all/700"}"#, &mut subs);
    assert_eq!(refused.map(|t| serde_json::from_str::<Value>(&t).unwrap()), Some(json!({"error": {"code": 30009, "message": "Too Many Websocket Messages!"}})));
    assert!(subs.is_empty(), "the refused subscribe made nothing");
}

/// Law (E2-LEV-01, ORCH 22 Dec 2026; Lighter's core concepts, "When a rejected
/// transaction consumes its nonce"): a RESTING order (GTT or post-only, not
/// IOC) the account cannot margin is refused at `sendTx` with `21739 not
/// enough margin to create the order`, and spends no nonce and records no
/// order; a TAKER order the account cannot margin still executes and is
/// canceled by matching (`each_engine_refusal_reads_back_as_its_lighter_status`).
/// Mutation: the engine's refusal recorded as the order's
/// `canceled-margin-not-allowed` answers 200 and spends the nonce.
#[tokio::test]
async fn a_resting_order_the_account_cannot_margin_is_refused_at_send() {
    let venue = funded();
    // 1000 ETH at 99.00 needs 99,000 x 5 % = 4,950 of initial margin; 1000 USDC is held.
    for (client, tif) in [(61, 1), (62, 2)] {
        let (status, refused) = send(&venue, 14, &create_order(1, (client, 10_000_000, 9_900), (0, tif, 0))).await;
        assert_eq!((status, refused["code"].clone()), (StatusCode::BAD_REQUEST, json!(21_739)), "time in force {tif}: {refused}");
        assert_eq!(refused["message"], "not enough margin to create the order");
        assert_eq!(next_nonce(&venue).await, 1, "the refusal spends no nonce");
        let (_, orders) = get(&venue, &format!("/api/v1/accountOrders?account_index=700&client_order_indexes={client}")).await;
        assert_eq!(orders["orders"].as_array().map(Vec::len).unwrap_or(0), 0, "no order recorded: {orders}");
    }
    // The same account rests an order it can margin: 1 ETH at 99.00.
    let (status, sent) = send(&venue, 14, &create_order(1, (63, 10_000, 9_900), (0, 1, 0))).await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    assert_eq!(next_nonce(&venue).await, 2);
}
