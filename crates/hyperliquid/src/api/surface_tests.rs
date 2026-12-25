//! The served surface a consumer reads (DIO-I40): every `/info` type and
//! websocket channel a consumer of this mirror names, posted at the public
//! router, is routed. The lists are read where the consumers ask (23 Dec 2026):
//! daloc's place file `config/venues/hyperliquid.toml` `[provider] routes`,
//! its place resolution and tools (`meta`, `perpDexs`), its stream
//! (`endpoints/hyperliquid/src/session/stream.rs`: `activeAssetCtx`, `bbo`;
//! HL-ROTATION's user stream: `allDexsClearinghouseState`, `spotState`,
//! `userFills`, `userFundings`, `userNonFundingLedgerUpdates`), the
//! front end's `src/venue/info.ts` (`candleSnapshot`, `userFills`, `l2Book`,
//! `clearinghouseState`, `metaAndAssetCtxs`) and QA's `venue_marks.py`
//! (`metaAndAssetCtxs`, `allMids`). A name leaves a list only when no consumer
//! asks it; a deletion keeps every name here. `scripts/surface-check.py` reads
//! [`CONSUMED`] and refuses a place file whose `routes` name one it lacks.
use super::ApiState;
use std::sync::Arc;

/// Every `/info` type a consumer posts.
const CONSUMED: &[&str] = &[
    "metaAndAssetCtxs",
    "l2Book",
    "clearinghouseState",
    "spotClearinghouseState",
    "userAbstraction",
    "userFillsByTime",
    "userFunding",
    "userNonFundingLedgerUpdates",
    "orderStatus",
    "meta",
    "perpDexs",
    "allMids",
    "candleSnapshot",
    "userFills",
];

/// Every websocket channel a consumer subscribes. `allDexsClearinghouseState`,
/// `spotState`, `userNonFundingLedgerUpdates`, `userFills` and `userFundings`:
/// daloc's HL-ROTATION, which reads a unified
/// account off the user stream (MKT's design, /tmp/opencode/mkt/hlr/design.md,
/// ASK-MKT-1710, 25 Dec 2026; ORCH ruled only the channels it names).
const CHANNELS: &[&str] = &["activeAssetCtx", "bbo", "allDexsClearinghouseState", "spotState", "userNonFundingLedgerUpdates", "userFills", "userFundings"];

/// The venue's answer to a type it does not know (`info::deserialize_failure`).
const UNROUTED: &str = "Failed to deserialize the JSON body into the target type";

/// One request of `kind` carrying every field a consumed type takes, so only
/// an unrouted type is the venue's 422.
fn body(kind: &str) -> serde_json::Value {
    serde_json::json!({
        "type": kind,
        "user": "0x0000000000000000000000000000000000000001",
        "coin": "ETH",
        "oid": 1,
        "startTime": 0,
        "req": {"coin": "ETH", "interval": "1m", "startTime": 0, "endTime": 60_000},
    })
}

/// The router on a port, over an empty feed and sim.
async fn served() -> String {
    let feed = crate::feed::MarketFeed::memory(vec!["ETH".into()]);
    let api = crate::feed::rest::RestClient::new(&["http://127.0.0.1:1".to_string()]).unwrap();
    let state = Arc::new(ApiState::new(
        Arc::new(feed),
        Arc::new(crate::sim::memory()),
        api,
        None,
        std::time::Duration::from_secs(1),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, super::info_router(state))
            .await
            .unwrap();
    });
    format!("http://{addr}/info")
}

/// The names of `kinds` the router at `url` does not route.
async fn unrouted(url: &str, kinds: &[&str]) -> Vec<String> {
    let client = reqwest::Client::new();
    let mut missing = Vec::new();
    for kind in kinds {
        let answer = client.post(url).json(&body(kind)).send().await.unwrap();
        let status = answer.status().as_u16();
        let text = answer.text().await.unwrap();
        if status == 404 || (status == 422 && text == UNROUTED) {
            missing.push(format!("{kind}: {status} {text}"));
        }
    }
    missing
}

/// Law (DIO-I40): every consumed `/info` type and channel is served.
#[tokio::test]
async fn every_consumed_route_is_served() {
    let url = served().await;
    assert_eq!(unrouted(&url, CONSUMED).await, Vec::<String>::new());
    for channel in CHANNELS {
        let sub = serde_json::json!({"type": channel, "coin": "ETH", "user": "0x0000000000000000000000000000000000000001"});
        assert!(
            serde_json::from_value::<super::ws::Subscription>(sub).is_ok(),
            "{channel} is not a served channel"
        );
    }
}

/// The check is not vacuous: a type the router does not serve is reported.
#[tokio::test]
async fn an_unserved_type_is_reported() {
    let url = served().await;
    assert_eq!(unrouted(&url, &["noSuchType"]).await.len(), 1);
}

/// The answer to every `/exchange` body: the mirror's writes are its
/// CoreWriter (DIO-U02).
const REFUSAL: &str = "the mirror takes no signed actions; write through CoreWriter";

/// Law (DIO-U02): the mirror takes no signed action. A POST to `/exchange`,
/// signed or not, is the venue's `err` envelope naming the door that writes:
/// never a 404, never an executed action.
#[tokio::test]
async fn a_signed_action_is_refused_by_name() {
    let url = served().await.replace("/info", "/exchange");
    let order = serde_json::json!({
        "action": {"type": "order", "orders": [{"a": 0, "b": true, "p": "100", "s": "1", "r": false, "t": {"limit": {"tif": "Gtc"}}}], "grouping": "na"},
        "nonce": 1,
        "signature": {"r": "0x1", "s": "0x1", "v": 27},
    });
    let keyless = serde_json::json!({"action": {"type": "noop"}, "user": "0x0000000000000000000000000000000000000001"});
    for body in [order, keyless] {
        let answer = reqwest::Client::new()
            .post(&url)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), 200);
        assert_eq!(
            answer.json::<serde_json::Value>().await.unwrap(),
            serde_json::json!({"status": "err", "response": REFUSAL})
        );
    }
}

/// The `/info` types no consumer posts (DIO-U02 c): not served.
const UNASKED: &[&str] = &[
    "openOrders",
    "frontendOpenOrders",
    "historicalOrders",
    "activeAssetData",
    "marginTable",
    "maxBuilderFee",
    "preTransferCheck",
    "perpsAtOpenInterestCap",
    "spotMeta",
    "spotMetaAndAssetCtxs",
    "fundingHistory",
    "predictedFundings",
    "exchangeStatus",
    "allPerpMetas",
    "perpConciseAnnotations",
    "perpCategories",
    "perpDexLimits",
    "perpDexStatus",
    "maxMarketOrderNtls",
    "vaultSummaries",
    "tokenDetails",
    "perpDeployAuctionStatus",
    "spotPairDeployAuctionStatus",
    "spotDeployState",
    "outcomeMeta",
    "allBorrowLendReserveStates",
    "borrowLendReserveState",
    "leadingVaults",
    "vaultDetails",
    "recentTrades",
    "validatorSummaries",
    "portfolio",
    "userRole",
    "subAccounts",
    "userVaultEquities",
    "delegations",
    "twapHistory",
    "userTwapSliceFills",
    "extraAgents",
    "isVip",
    "userToMultiSigSigners",
    "userFees",
    "userRateLimit",
    "referral",
    "legalCheck",
    "delegatorSummary",
];

/// Law (DIO-U02): a type no consumer posts is the venue's 422 for a type it
/// does not know, with every field the type took on the venue present (so
/// the 422 is the missing route, not a missing field).
#[tokio::test]
async fn a_type_no_consumer_asks_is_unrouted() {
    let url = served().await;
    let client = reqwest::Client::new();
    let mut served = Vec::new();
    for kind in UNASKED {
        let mut ask = body(kind);
        let address = "0x0000000000000000000000000000000000000002";
        for (field, value) in [
            ("dex", serde_json::json!("")),
            ("id", serde_json::json!(1)),
            ("builder", serde_json::json!(address)),
            ("source", serde_json::json!(address)),
            ("vaultAddress", serde_json::json!(address)),
            (
                "tokenId",
                serde_json::json!("0x6d1e7cde53ba9467b783cb7c530ce054"),
            ),
            ("token", serde_json::json!(0)),
        ] {
            ask[field] = value;
        }
        let answer = client.post(&url).json(&ask).send().await.unwrap();
        let status = answer.status().as_u16();
        let text = answer.text().await.unwrap();
        if !(status == 422 && text == UNROUTED) {
            served.push(format!("{kind}: {status} {text}"));
        }
    }
    assert_eq!(served, Vec::<String>::new());
}

/// The channels no consumer subscribes (DIO-U05): not served. A channel
/// leaves this list only for [`CHANNELS`], when a consumer names it
/// (`spotState`, `allDexsClearinghouseState`, `userFills`, `userFundings`:
/// HL-ROTATION; `userEvents` came back and left again when the design moved
/// to `userFills`/`userFundings`, its frames naming no user).
const UNSUBSCRIBED: &[&str] = &[
    "allMids",
    "l2Book",
    "webData3",
    "clearinghouseState",
    "openOrders",
    "fastAssetCtxs",
    "pac",
    "l2",
    "candle",
    "activeAssetData",
    "trades",
    "orderUpdates",
    "userEvents",
];

/// Law (DIO-U05): a channel no consumer subscribes is not one the mirror
/// serves (the venue's parse error answers it).
#[test]
fn a_channel_no_consumer_subscribes_is_not_served() {
    let served: Vec<&str> = UNSUBSCRIBED
        .iter()
        .copied()
        .filter(|channel| {
            let sub = serde_json::json!({
                "type": channel, "coin": "ETH", "c": "ETH", "interval": "1m",
                "user": "0x0000000000000000000000000000000000000001",
            });
            serde_json::from_value::<super::ws::Subscription>(sub).is_ok()
        })
        .collect();
    assert_eq!(served, Vec::<&str>::new());
}
