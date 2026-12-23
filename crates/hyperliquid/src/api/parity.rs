//! Parity with the real venue: every info response the frontend consumes is
//! compared, shape for shape, against a sample captured live from the real API
//! (`fixtures/real.json`, arrays trimmed to two items, every address replaced
//! by one placeholder). The world has three dexes: the default one, a USDC
//! builder dex (`xyz`) and a USDH builder dex (`flx`), so the per-dex answers
//! are compared too, and the venue's answers for an unlisted dex, for
//! `ALL_DEXS` and for the other bad requests are replayed from the capture
//! (`errors`).
//!
//! The comparison is structural: the same keys, the same JSON types, at every
//! depth. `null` matches anything (the venue nulls fields the sim fills and the
//! other way round), an empty array matches any array, and a key the venue
//! itself omits at times (`cloid`, `builderFee`) may be absent. Values are not
//! compared: the real sample is one moment of one account.
//!
//! The fork's capture also covers the websocket channels (`ws`, `wsErrors`);
//! the served channels are held to them below, shape for shape. The capture's
//! rows for types and channels the mirror does not serve (DIO-U02, DIO-U05)
//! are kept as recorded.
use crate::sim::Transfers as _;
use crate::sim::HyperliquidSim as _;
use super::ws::{pushes, request_reply, Live};
use super::{info, ApiState};
use crate::feed::MarketFeed;
use crate::sim::order::{Order, Tif};
use crate::sim::{Deal, DealClass};
use crate::wire::{L2Book, Level, PerpDex};
use alloy_primitives::Address;
use axum::body::Bytes;
use axum::extract::State;
use rust_decimal::Decimal;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

const REAL: &str = include_str!("../../fixtures/real.json");

fn real() -> Value {
    serde_json::from_str(REAL).expect("fixture")
}

fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// `controlOwned` and `fundingOwned` are the mirror's own marks (a scenario
/// owns the figure); the venue has no such field and no frontend reads them.
const OPTIONAL: [&str; 9] = [
    "controlOwned",
    "fundingOwned",
    "cloid",
    "builderFee",
    "twapId",
    "isSnapshot",
    "premium",
    "impactPxs",
    "midPx",
];

fn same_shape(real: &Value, sim: &Value, path: &str) {
    if real.is_null() || sim.is_null() {
        return;
    }
    assert_eq!(
        kind(real),
        kind(sim),
        "{path}: the venue sends a {} and the sim a {}",
        kind(real),
        kind(sim)
    );
    match (real, sim) {
        (Value::Object(r), Value::Object(s)) => {
            for key in r.keys() {
                assert!(
                    s.contains_key(key) || OPTIONAL.contains(&key.as_str()),
                    "{path}: the sim is missing `{key}`"
                );
            }
            for key in s.keys() {
                assert!(
                    r.contains_key(key) || OPTIONAL.contains(&key.as_str()),
                    "{path}: the sim sends `{key}`, the venue does not"
                );
            }
            for (key, rv) in r {
                if let Some(sv) = s.get(key) {
                    same_shape(rv, sv, &format!("{path}.{key}"));
                }
            }
        }
        (Value::Array(r), Value::Array(s)) => {
            // A tuple (`["", {...}]`, `[[px...], [...]]`) matches position by
            // position, a list matches its first item.
            if !r.is_empty() && r.len() == s.len() && r.len() <= 3 {
                for (i, (rv, sv)) in r.iter().zip(s).enumerate() {
                    same_shape(rv, sv, &format!("{path}[{i}]"));
                }
            } else if let (Some(rv), Some(sv)) = (r.first(), s.first()) {
                same_shape(rv, sv, &format!("{path}[0]"));
            }
        }
        _ => {}
    }
}

fn book(coin: &str) -> L2Book {
    let level = |px: &str, sz: &str| Level {
        px: px.parse().unwrap(),
        sz: sz.parse().unwrap(),
        n: 2,
    };
    L2Book {
        coin: coin.into(),
        time: crate::now_ms(),
        levels: [
            vec![level("100", "50"), level("99", "50"), level("98", "50")],
            vec![level("101", "50"), level("102", "50"), level("103", "50")],
        ],
        spread: None,
    }
}

/// A builder dex's meta in the real shape: rows carry the builder-only fields
/// and a margin table, the dex its own collateral token.
fn builder_meta(coin: &str, table: u32, collateral_token: u32) -> crate::wire::Meta {
    let mut meta = crate::sim::meta_of(&[(coin, 10)]);
    for asset in &mut meta.universe {
        asset.margin_table_id = Some(table);
        asset.growth_mode = Some("enabled".into());
        asset.last_fee_scale_change_time = Some("2025-11-24T21:19:25.980742012".into());
        asset.deployer_fee_scale = Some("1.0".into());
    }
    meta.margin_tables = vec![(
        table,
        crate::wire::MarginTable {
            description: String::new(),
            margin_tiers: vec![crate::wire::MarginTier {
                lower_bound: Decimal::ZERO,
                max_leverage: 10,
            }],
        },
    )];
    meta.collateral_token = collateral_token;
    meta
}

/// One builder dex's `perpDexs` record, with the fixture's own field set (the
/// venue sends `null` for an absent oracle updater, not an omitted key).
fn perp_dex(name: &str) -> PerpDex {
    let placeholder = Address::repeat_byte(0x11);
    PerpDex {
        name: name.into(),
        full_name: name.to_uppercase(),
        deployer: placeholder,
        oracle_updater: None,
        fee_recipient: Some(placeholder),
        asset_to_streaming_oi_cap: vec![
            ("xyz:AAOI".into(), "25000000".parse().unwrap()),
            ("xyz:AAPL".into(), "200000000".parse().unwrap()),
        ],
        asset_to_funding_clamp: Vec::new(),
        asset_to_funding_interest_rate: vec![
            ("xyz:EUR".into(), Decimal::ZERO),
            ("xyz:GBP".into(), Decimal::ZERO),
        ],
        asset_to_funding_multiplier: vec![
            ("xyz:AAOI".into(), Decimal::new(5, 1)),
            ("xyz:AAPL".into(), Decimal::new(5, 1)),
        ],
        sub_deployers: vec![
            ("registerAsset".into(), vec![placeholder, placeholder]),
            ("setOracle".into(), vec![placeholder]),
        ],
    }
}

/// A venue with one funded account that holds a position, a resting order, a
/// fill and a funding payment on the default dex and on the `xyz` builder dex
/// (a USDC dex); `flx` is a USDH dex the account never touched. The registry
/// order is default, xyz, flx (not alphabetical).
fn world() -> (Arc<ApiState>, Address) {
    world_on("http://127.0.0.1:1")
}

/// [`world`] with the venue's public API at `venue` (the pass-through target).
#[allow(clippy::too_many_lines)] // one fixture world: dexes, funding, positions, resting orders, fills, funding hour
fn world_on(venue: &str) -> (Arc<ApiState>, Address) {
    let feed = Arc::new(MarketFeed::memory(vec![
        "ETH".into(),
        "xyz:TSLA".into(),
        "flx:TSLA".into(),
    ]));
    let now = crate::now_ms();
    feed.put_meta(crate::sim::meta_with_table("ETH", 10), now);
    feed.put_dex_meta("xyz".into(), builder_meta("xyz:TSLA", 30, 0), now);
    feed.put_dex_meta("flx".into(), builder_meta("flx:TSLA", 10, 360), now);
    feed.put_perp_dexs(vec![None, Some(perp_dex("xyz")), Some(perp_dex("flx"))]);
    feed.put_oi_caps(Vec::new());
    feed.put_oi_caps_of("xyz", Vec::new());
    feed.put_oi_caps_of("flx", Vec::new());
    for coin in ["ETH", "xyz:TSLA", "flx:TSLA"] {
        feed.put_ctx(coin.into(), crate::wire::funding_ctx("101", "101"), now);
    }
    feed.put_book(book("ETH"), now);
    feed.put_book(book("xyz:TSLA"), now);
    let mids = |pairs: &[(&str, &str)]| -> std::collections::BTreeMap<String, Decimal> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.parse().unwrap()))
            .collect()
    };
    // The default dex's push, and each builder dex's own answer.
    feed.put_mids(mids(&[("ETH", "101"), ("@107", "5")]), now);
    feed.put_dex_mids("xyz", mids(&[("xyz:TSLA", "101")]), now);
    feed.put_dex_mids("flx", mids(&[("flx:TSLA", "101")]), now);
    let api = crate::feed::rest::RestClient::new(&[venue.to_string()]).unwrap();
    let state = Arc::new(
        ApiState::new(
            feed.clone(),
            Arc::new(crate::sim::memory()),
            api,
            None,
            Duration::from_secs(1),
        ),
    );
    let user = Address::repeat_byte(0xaa);
    for dex in [None, Some("xyz".to_string())] {
        state
            .sim
            .deal(
                &feed,
                &Deal {
                    address: user,
                    class: DealClass::Perp,
                    coin: None,
                    dex,
                    amount: Decimal::from(10_000),
                },
            )
            .unwrap();
    }
    let order = |coin: &str, is_buy: bool, size: &str, px: Option<&str>, tif: Tif| Order {
        coin: coin.into(),
        is_buy,
        size: size.parse().unwrap(),
        limit_px: px.map(|p| p.parse().unwrap()),
        tif,
        reduce_only: false,
        cloid: Some(alloy_primitives::B128::repeat_byte(0x11)),
        trigger: None,
    };
    for coin in ["ETH", "xyz:TSLA"] {
        state
            .sim
            .order(&feed, user, &order(coin, true, "1", None, Tif::Ioc))
            .unwrap();
        state
            .sim
            .place(&feed, user, &order(coin, true, "1", Some("90"), Tif::Gtc))
            .unwrap();
    }
    // An hour passes: one funding payment per position.
    state.sim.advance(&feed, 3600, 1).unwrap();
    // The default dex ends at its open interest cap (the trades above are done).
    feed.put_oi_caps(vec!["ETH".to_string()]);
    (state, user)
}

/// The answer's status and body text (for the venue's `null` and plain-text
/// answers, which are not all JSON objects).
async fn info_raw(state: &Arc<ApiState>, body: Value) -> (u16, String) {
    let response = info::info(State(state.clone()), Bytes::from(body.to_string()))
        .await
        .expect("info");
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn info_json(state: &Arc<ApiState>, body: Value) -> Value {
    let response = info::info(State(state.clone()), Bytes::from(body.to_string()))
        .await
        .expect("info");
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).expect("json body")
}

/// The info requests compared against their captured answers.
#[allow(clippy::too_many_lines)] // one table of info requests
fn info_cases(user: Address) -> Vec<(&'static str, Value)> {
    vec![
        ("meta", serde_json::json!({"type": "meta"})),
        (
            "meta:xyz",
            serde_json::json!({"type": "meta", "dex": "xyz"}),
        ),
        (
            "metaAndAssetCtxs",
            serde_json::json!({"type": "metaAndAssetCtxs"}),
        ),
        (
            "metaAndAssetCtxs:xyz",
            serde_json::json!({"type": "metaAndAssetCtxs", "dex": "xyz"}),
        ),
        (
            "clearinghouseState",
            serde_json::json!({"type": "clearinghouseState", "user": user}),
        ),
        (
            "clearinghouseState:xyz",
            serde_json::json!({"type": "clearinghouseState", "user": user, "dex": "xyz"}),
        ),
        (
            "clearinghouseState:flx",
            serde_json::json!({"type": "clearinghouseState", "user": user, "dex": "flx"}),
        ),
        (
            "spotClearinghouseState",
            serde_json::json!({"type": "spotClearinghouseState", "user": user}),
        ),
        (
            "l2Book",
            serde_json::json!({"type": "l2Book", "coin": "ETH"}),
        ),
        (
            "l2Book:xyz:TSLA",
            serde_json::json!({"type": "l2Book", "coin": "xyz:TSLA"}),
        ),
        (
            "userFills",
            serde_json::json!({"type": "userFills", "user": user}),
        ),
        (
            "userFunding",
            serde_json::json!({"type": "userFunding", "user": user, "startTime": 0}),
        ),
        (
            "userAbstraction",
            serde_json::json!({"type": "userAbstraction", "user": user}),
        ),
    ]
}

/// The live `metaAndAssetCtxs?dex=xyz` capture (2026-12-14): 156 markets,
/// exactly 22 with no isolation restriction. Kept whole so the positional
/// answers (asset index, context slot, margin table) are the venue's own.
const XYZ_CAPTURE: &str = include_str!("../../fixtures/xyz_meta_and_ctxs.json");

/// The 22 cross-margin xyz markets at their live universe indices.
const XYZ_CROSS: [(&str, usize); 22] = [
    ("xyz:XYZ100", 0),
    ("xyz:TSLA", 1),
    ("xyz:NVDA", 2),
    ("xyz:GOLD", 3),
    ("xyz:INTC", 5),
    ("xyz:META", 8),
    ("xyz:AAPL", 9),
    ("xyz:MSFT", 10),
    ("xyz:GOOGL", 12),
    ("xyz:AMZN", 13),
    ("xyz:MU", 15),
    ("xyz:SNDK", 16),
    ("xyz:CRCL", 18),
    ("xyz:SKHX", 22),
    ("xyz:SILVER", 26),
    ("xyz:CL", 29),
    ("xyz:BRENTOIL", 49),
    ("xyz:SP500", 52),
    ("xyz:DRAM", 65),
    ("xyz:SPCX", 76),
    ("xyz:SKHY", 99),
    ("xyz:ANT", 138),
];

fn xyz_capture() -> crate::wire::MetaAndAssetCtxs {
    serde_json::from_str(XYZ_CAPTURE).expect("the xyz capture")
}

/// A feed carrying the xyz dex at its live `perpDexs` position (1) with the
/// captured meta and contexts.
fn xyz_state() -> (Arc<ApiState>, crate::wire::MetaAndAssetCtxs) {
    let capture = xyz_capture();
    let crate::wire::MetaAndAssetCtxs(meta, ctxs) = capture.clone();
    let now = crate::now_ms();
    let feed = Arc::new(MarketFeed::memory(vec!["BTC".into()]));
    feed.put_meta(crate::sim::meta_of(&[("BTC", 40)]), now);
    feed.put_perp_dexs(vec![None, Some(perp_dex("xyz"))]);
    feed.put_dex_ctxs("xyz", meta, ctxs, now);
    let api = crate::feed::rest::RestClient::new(&["http://127.0.0.1:1".to_string()]).unwrap();
    let state = Arc::new(ApiState::new(
        feed,
        Arc::new(crate::sim::memory()),
        api,
        None,
        Duration::from_secs(1),
    ));
    (state, capture)
}

/// Law: the info API serves `metaAndAssetCtxs?dex=xyz` positionally — all 156
/// of the dex's markets, the 22 cross-margin ones at their live indices, each
/// with its own slot's mark and oracle.
/// Serving only the cross prefix (or shifting a context onto a neighbour)
/// would misprice a builder market.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one capture: indices and contexts
async fn xyz_cross_markets_keep_their_indices_and_contexts() {
    let (state, capture) = xyz_state();
    let crate::wire::MetaAndAssetCtxs(meta, ctxs) = &capture;
    assert_eq!(meta.universe.len(), 156);
    assert_eq!(ctxs.len(), 156);

    let registry = crate::instruments::registry(meta);
    let cross: Vec<(&str, usize)> = meta
        .universe
        .iter()
        .enumerate()
        .filter_map(|(index, asset)| {
            let instrument = registry.instrument(&asset.name)?;
            (!instrument.isolation.isolated_only()).then_some((asset.name.as_str(), index))
        })
        .collect();
    assert_eq!(cross, XYZ_CROSS.to_vec(), "the live dex's cross set");

    let served = info_json(
        &state,
        serde_json::json!({"type": "metaAndAssetCtxs", "dex": "xyz"}),
    )
    .await;
    let universe = served[0]["universe"].as_array().unwrap();
    let served_ctxs = served[1].as_array().unwrap();
    assert_eq!(universe.len(), 156, "the whole dex meta");
    assert_eq!(served_ctxs.len(), 156, "one context per universe slot");

    let decimal = |value: &Value| value.as_str().unwrap().parse::<Decimal>().unwrap();
    for (name, index) in XYZ_CROSS {
        assert_eq!(universe[index]["name"], name, "index {index}");
        assert_ne!(universe[index]["onlyIsolated"], true, "{name}");
        assert!(
            universe[index].get("marginMode").is_none()
                || universe[index]["marginMode"] == "cross",
            "{name}: {:?}",
            universe[index].get("marginMode")
        );
        let mark = decimal(&served_ctxs[index]["markPx"]);
        let oracle = decimal(&served_ctxs[index]["oraclePx"]);
        assert_eq!(mark, ctxs[index].mark_px, "{name} mark");
        assert_eq!(oracle, ctxs[index].oracle_px, "{name} oracle");
        assert!(
            mark > Decimal::ZERO && oracle > Decimal::ZERO,
            "{name}: mark {mark}, oracle {oracle}"
        );
        assert!(
            (mark / oracle - Decimal::ONE).abs() < Decimal::new(1, 2),
            "{name}: mark {mark} and oracle {oracle} are not one market"
        );
    }
}

/// Law: an xyz cross market's book is served with the requested `nSigFigs`
/// and `mantissa` on `/info`, aggregating the mirror's one observed cut;
/// `activeAssetCtx` serves that
/// market's own context (its mark and oracle, not a neighbour's).
#[tokio::test]
#[allow(clippy::too_many_lines)] // one capture: book, parameters, context
async fn an_xyz_cross_book_honors_sig_figs_and_mantissa_on_info() {
    let (state, capture) = xyz_state();
    let crate::wire::MetaAndAssetCtxs(meta, ctxs) = &capture;
    let index = meta
        .universe
        .iter()
        .position(|asset| asset.name == "xyz:AAPL")
        .unwrap();
    let mid = ctxs[index].mark_px;
    let level = |px: Decimal, sz: &str, n: u64| Level {
        px,
        sz: sz.parse().unwrap(),
        n,
    };
    let raw = L2Book {
        coin: "xyz:AAPL".into(),
        time: crate::now_ms(),
        levels: [
            vec![
                level(mid - Decimal::new(1, 2), "1", 2),
                level(mid - Decimal::new(2, 2), "2", 3),
                level(mid - Decimal::new(5, 2), "3", 1),
            ],
            vec![
                level(mid + Decimal::new(1, 2), "1", 1),
                level(mid + Decimal::new(3, 2), "2", 2),
            ],
        ],
        spread: None,
    };
    state.feed.own_book(&raw).unwrap();
    let observed = state.feed.book("xyz:AAPL", crate::now_ms()).unwrap();
    let expected = serde_json::to_value(info::aggregate_book(observed, Some(5), 2)).unwrap();
    let info_body = info_json(
        &state,
        serde_json::json!({"type": "l2Book", "coin": "xyz:AAPL", "nSigFigs": 5, "mantissa": 2}),
    )
    .await;
    assert_eq!(info_body["coin"], "xyz:AAPL");
    assert_eq!(info_body["levels"], expected["levels"]);
    assert_eq!(info_body["spread"], expected["spread"]);

    let (_, frames, _) = subscribe(
        &state,
        &serde_json::json!({"type": "activeAssetCtx", "coin": "xyz:AAPL"}),
    );
    assert_eq!(frames.len(), 1, "{frames:?}");
    assert_eq!(frames[0]["data"]["coin"], "xyz:AAPL");
    assert_eq!(
        frames[0]["data"]["ctx"]["markPx"].as_str().unwrap().parse::<Decimal>().unwrap(),
        ctxs[index].mark_px
    );
    assert_eq!(
        frames[0]["data"]["ctx"]["oraclePx"].as_str().unwrap().parse::<Decimal>().unwrap(),
        ctxs[index].oracle_px
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one table of info requests against the captured responses
async fn info_responses_have_the_venues_shapes() {
    let (state, user) = world();
    let real = real();
    for (name, body) in info_cases(user) {
        let sim = info_json(&state, body).await;
        let real = &real["info"][name];
        assert!(!real.is_null(), "{name}: the capture lost its sample");
        assert!(!sim.is_null(), "{name}: the sim answered null");
        same_shape(real, &sim, name);
    }
    // `meta {dex}` is that dex's own metadata.
    let meta = |dex: &'static str| info_json(&state, serde_json::json!({"type": "meta", "dex": dex}));
    assert_eq!(meta("xyz").await["universe"][0]["name"], "xyz:TSLA");
    assert_eq!(meta("flx").await["collateralToken"], 360, "flx is a USDH dex");
    same_shape(&real["info"]["meta"], &meta("").await, "meta[default]");

    // `perpDexs`: `null` for the default dex, a record per builder dex in the
    // registry's order.
    let dexs = info_json(&state, serde_json::json!({"type": "perpDexs"})).await;
    let dexs = dexs.as_array().unwrap();
    assert_eq!(dexs.len(), 3);
    assert!(dexs[0].is_null());
    assert_eq!(
        [&dexs[1]["name"], &dexs[2]["name"]],
        [&Value::from("xyz"), &Value::from("flx")]
    );
    same_shape(&real["info"]["perpDexs"][1], &dexs[1], "perpDexs[1]");

    // `allMids`: coin-keyed maps compare their values and key families. The
    // default dex carries the default perps and the spot keys, a builder dex
    // only its own coins, `ALL_DEXS` all of them.
    let keys =
        |mids: &Value| -> Vec<String> { mids.as_object().unwrap().keys().cloned().collect() };
    let default = info_json(&state, serde_json::json!({"type": "allMids"})).await;
    assert_eq!(keys(&default), ["@107", "ETH"]);
    assert!(default.as_object().unwrap().values().all(Value::is_string));
    let explicit = info_json(&state, serde_json::json!({"type": "allMids", "dex": ""})).await;
    assert_eq!(explicit, default, "an empty dex is the default dex");
    let xyz = info_json(&state, serde_json::json!({"type": "allMids", "dex": "xyz"})).await;
    assert_eq!(keys(&xyz), ["xyz:TSLA"]);
    assert!(real["info"]["allMids:xyz"]
        .as_object()
        .unwrap()
        .values()
        .all(Value::is_string));
    let all = info_json(
        &state,
        serde_json::json!({"type": "allMids", "dex": "ALL_DEXS"}),
    )
    .await;
    assert_eq!(keys(&all), ["@107", "ETH", "flx:TSLA", "xyz:TSLA"]);
    assert!(real["info"]["allMids:ALL_DEXS"]
        .as_object()
        .unwrap()
        .values()
        .all(Value::is_string));
}

/// Every decimal the venue prints carries a point and no trailing zero: a whole
/// number is `"64891.0"` (never `"64891"`), a zero `"0.0"`, a fraction trimmed
/// (`"0.1"`, never `"0.10"`). Measured on every real info answer and websocket
/// channel (compressed frames included): none holds a bare integer string, so a
/// client that compares or parses the text sees the same on the sim.
fn decimal_text_problems(value: &Value, path: &str, out: &mut Vec<String>) {
    match value {
        Value::String(text) => {
            let numeric = !text.is_empty()
                && text
                    .trim_start_matches('-')
                    .chars()
                    .all(|c| c.is_ascii_digit() || c == '.')
                && text
                    .trim_start_matches('-')
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit());
            if numeric {
                let trimmed = text.trim_end_matches('0');
                if !text.contains('.')
                    || (trimmed.ends_with('.') && !text.ends_with(".0"))
                    || (text.ends_with('0') && !text.ends_with(".0"))
                {
                    out.push(format!("{path} = {text}"));
                }
            }
        }
        Value::Array(items) => {
            for (i, v) in items.iter().enumerate() {
                decimal_text_problems(v, &format!("{path}[{i}]"), out);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                decimal_text_problems(v, &format!("{path}.{k}"), out);
            }
        }
        _ => {}
    }
}

#[tokio::test]
async fn decimals_are_printed_the_venues_way() {
    let (state, user) = world();
    let bodies = [
        serde_json::json!({"type": "clearinghouseState", "user": user}),
        serde_json::json!({"type": "clearinghouseState", "user": user, "dex": "xyz"}),
        serde_json::json!({"type": "spotClearinghouseState", "user": user}),
        serde_json::json!({"type": "l2Book", "coin": "ETH"}),
        serde_json::json!({"type": "meta", "dex": "xyz"}),
        serde_json::json!({"type": "metaAndAssetCtxs"}),
        serde_json::json!({"type": "metaAndAssetCtxs", "dex": "xyz"}),
        serde_json::json!({"type": "allMids", "dex": "ALL_DEXS"}),
        serde_json::json!({"type": "userFills", "user": user}),
        serde_json::json!({"type": "userFunding", "user": user, "startTime": 0}),
        serde_json::json!({"type": "userNonFundingLedgerUpdates", "user": user, "startTime": 0}),
    ];
    let mut problems = Vec::new();
    for body in bodies {
        let name = body["type"].as_str().unwrap().to_string();
        decimal_text_problems(&info_json(&state, body).await, &name, &mut problems);
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

/// The sim's own per-dex figures: a builder dex's clearinghouse holds its
/// position and none of the others', an untouched dex is empty.
#[tokio::test]
async fn the_per_dex_reads_hold_only_that_dexs_figures() {
    let (state, user) = world();
    let positions = |state: &Arc<ApiState>, dex: &'static str| {
        let state = state.clone();
        async move {
            let ch = info_json(
                &state,
                serde_json::json!({"type": "clearinghouseState", "user": user, "dex": dex}),
            )
            .await;
            ch["assetPositions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["position"]["coin"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(positions(&state, "").await, ["ETH"]);
    assert_eq!(positions(&state, "xyz").await, ["xyz:TSLA"]);
    assert!(positions(&state, "flx").await.is_empty());
}

/// What the venue answers for an unlisted dex, for `ALL_DEXS` where the type
/// does not take it and for a `null` dex: replayed from the capture, status
/// and body. The capture's cases of types the mirror does not serve
/// (`surface_tests::UNASKED`) are the venue's 422 for a type it does not know.
#[tokio::test]
async fn unlisted_dexes_and_bad_requests_answer_like_the_venue() {
    let (state, user) = world();
    let real = real();
    let errors = real["errors"].as_object().unwrap();
    let unserved = ["openOrders", "frontendOpenOrders", "perpsAtOpenInterestCap", "marginTable", "activeAssetData"];
    assert!(errors.len() >= 15, "the capture lost its error cases");
    for (name, case) in errors {
        if unserved.contains(&case["request"]["type"].as_str().unwrap_or_default()) {
            let (status, body) = info_raw(&state, case["request"].clone()).await;
            assert_eq!((status, body.as_str()), (422, "Failed to deserialize the JSON body into the target type"), "{name}");
            continue;
        }
        let request: Value = serde_json::from_str(
            &case["request"]
                .to_string()
                .replace("$USER", &user.to_string()),
        )
        .unwrap();
        let (status, body) = info_raw(&state, request).await;
        assert_eq!(
            i64::from(status),
            case["status"].as_i64().unwrap(),
            "{name}"
        );
        assert_eq!(body, case["body"].as_str().unwrap(), "{name}");
    }
}

/// A venue standing in for the real API: answers `/info` with the capture's
/// sample for the type when it has one, else echoes what it was sent.
async fn mock_venue() -> String {
    let real = real();
    let app = axum::Router::new().route(
        "/info",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let real = real.clone();
            async move {
                let kind = body["type"].as_str().unwrap_or_default().to_string();
                match real["info"].get(&kind) {
                    Some(sample) => axum::Json(sample.clone()),
                    None => axum::Json(serde_json::json!({"forwarded": body})),
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

/// `candleSnapshot`, market data the sim has no trade tape for, is the real
/// venue's answer; a type the venue does not know and a ledger read missing
/// a field it requires are the venue's 422, never sent.
#[tokio::test]
async fn candles_pass_through_and_unrouted_types_are_422() {
    let venue = mock_venue().await;
    let (state, user) = world_on(&venue);
    let real = real();
    // `candleSnapshot` is market data the sim has no trade tape for: the
    // venue's answer, in the capture's candle shape.
    let candles = info_json(
        &state,
        serde_json::json!({
            "type": "candleSnapshot",
            "req": {"coin": "BTC", "interval": "1h", "startTime": 0}
        }),
    )
    .await;
    same_shape(&real["info"]["candleSnapshot"], &candles, "candleSnapshot");
    // A type the venue does not know, and ledger reads without a field.
    for request in [
        serde_json::json!({"type": "noSuchInfoType", "user": user}),
        serde_json::json!({"type": "userFillsByTime"}),
        serde_json::json!({"type": "userFillsByTime", "user": user}),
    ] {
        let (status, body) = info_raw(&state, request.clone()).await;
        assert_eq!(status, 422, "{request}");
        assert_eq!(
            body,
            "Failed to deserialize the JSON body into the target type"
        );
    }
}

/// `userFillsByTime`, the account-scoped type the sim has no typed route
/// for: a simulated account answers from its own ledger.
#[tokio::test]
async fn account_types_without_a_typed_route_answer_for_a_simulated_account() {
    let venue = mock_venue().await;
    let (state, user) = world_on(&venue);
    // userFillsByTime: the account's fills from `startTime`, oldest first.
    let all = info_json(
        &state,
        serde_json::json!({"type": "userFills", "user": user}),
    )
    .await;
    let all = all.as_array().unwrap();
    assert!(all.len() >= 2);
    let by_time = info_json(
        &state,
        serde_json::json!({"type": "userFillsByTime", "user": user, "startTime": 0}),
    )
    .await;
    let by_time = by_time.as_array().unwrap();
    assert_eq!(by_time.len(), all.len());
    let times: Vec<u64> = by_time
        .iter()
        .map(|f| f["time"].as_u64().unwrap())
        .collect();
    assert!(times.windows(2).all(|w| w[0] <= w[1]), "oldest first");
    let after = times[times.len() - 1] + 1;
    let none = info_json(
        &state,
        serde_json::json!({"type": "userFillsByTime", "user": user, "startTime": after}),
    )
    .await;
    assert_eq!(none, serde_json::json!([]));
}

/// A venue stand-in that records every body it is sent and echoes it.
async fn recording_venue() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = sent.clone();
    let app = axum::Router::new().route(
        "/info",
        axum::routing::post(move |body: String| {
            let seen = seen.clone();
            async move {
                seen.lock().unwrap().push(body.clone());
                let body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                axum::Json(serde_json::json!({"forwarded": body}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), sent)
}

/// Law: no read that names an address leaves the sim. Every user-scoped info
/// type, for an account the sim holds and for an address it never dealt, is
/// answered here; the venue is sent nothing.
#[tokio::test]
async fn no_read_naming_an_address_leaves_the_sim() {
    let (venue, sent) = recording_venue().await;
    let (state, held) = world_on(&venue);
    let fresh: Address = "0x00000000000000000000000000000000000000bb".parse().unwrap();
    for user in [held, fresh] {
        let reads = [
            serde_json::json!({"type": "clearinghouseState", "user": user}),
            serde_json::json!({"type": "spotClearinghouseState", "user": user}),
            serde_json::json!({"type": "userAbstraction", "user": user}),
            serde_json::json!({"type": "orderStatus", "user": user, "oid": 1}),
            serde_json::json!({"type": "userFills", "user": user}),
            serde_json::json!({"type": "userFunding", "user": user, "startTime": 0}),
            serde_json::json!({"type": "userNonFundingLedgerUpdates", "user": user, "startTime": 0}),
            serde_json::json!({"type": "userFillsByTime", "user": user, "startTime": 0}),
        ];
        for read in reads {
            // An answer or a named refusal: what matters is what the venue was sent.
            let _ = info::info(State(state.clone()), Bytes::from(read.to_string())).await;
        }
    }
    let sent = sent.lock().unwrap().clone();
    assert_eq!(sent, Vec::<String>::new());
}

/// The venue's order of the two ledgers: fills newest first, funding oldest
/// first.
#[tokio::test]
async fn fills_come_newest_first_and_funding_oldest_first() {
    let (state, user) = world();
    let fills = info_json(
        &state,
        serde_json::json!({"type": "userFills", "user": user}),
    )
    .await;
    let times: Vec<u64> = fills
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["time"].as_u64().unwrap())
        .collect();
    assert!(!times.is_empty());
    assert!(times.windows(2).all(|w| w[0] >= w[1]), "{times:?}");
    let funding = info_json(
        &state,
        serde_json::json!({"type": "userFunding", "user": user, "startTime": 0}),
    )
    .await;
    assert_eq!(funding[0]["delta"]["type"], "funding");
}

/// The real API's answer to a type it does not know.
#[tokio::test]
async fn an_unknown_info_type_is_the_venues_422() {
    let (state, _) = world();
    let response = info::info(
        State(state),
        Bytes::from(r#"{"type":"fooBar"}"#.to_string()),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 422);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        std::str::from_utf8(&bytes).unwrap(),
        "Failed to deserialize the JSON body into the target type"
    );
}

/// The transfer ledger: every kind of row the sim writes has the shape of a
/// real `userNonFundingLedgerUpdates` row (`send` and `spotTransfer` with their
/// `fee`, `nativeTokenFee` and `feeToken`, `accountClassTransfer`), the window
/// applies, and an address the sim never held is the venue's own answer.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one script: four transfers, then every read of their rows
async fn the_transfer_ledger_has_the_venues_shapes() {
    use crate::sim::fees::RowKind;
    use crate::sim::transfer::{AssetSend, Wallet};
    use crate::sim::{ClassTransfer, Direction, TokenRef};
    let (state, user) = world();
    let real = real();
    let usdc = TokenRef {
        index: 0,
        coin: "USDC",
    };
    // `user` funds `other` (a new account), which then sends on (its first
    // outbound transfer pays the activation) and moves money between its own
    // wallets.
    let (other, third) = (Address::repeat_byte(0xbb), Address::repeat_byte(0xcc));
    state
        .sim
        .credit_spot(user, usdc, Decimal::from(100))
        .unwrap();
    let send = AssetSend {
        from: user.into(),
        to: other.into(),
        token: usdc,
        amount: Decimal::from(10),
        source: Wallet::Spot,
        destination: Wallet::Spot,
        kind: RowKind::Send,
    };
    state.sim.send_asset(&send, &state.feed).unwrap();
    state
        .sim
        .spot_send((other.into(), third.into()), usdc, Decimal::from(5), (RowKind::SpotTransfer, &state.feed))
        .unwrap();
    state
        .sim
        .usd_class_transfer(
            other,
            &ClassTransfer {
                token: usdc,
                amount: Decimal::ONE,
                direction: Direction::ToPerp,
            },
            &state.feed,
        )
        .unwrap();
    state
        .sim
        .credit_evm_deposit(
            Address::repeat_byte(0xdd),
            usdc,
            Decimal::from(3),
            &state.feed,
        )
        .unwrap();

    let rows = info_json(
        &state,
        serde_json::json!({"type": "userNonFundingLedgerUpdates", "user": other, "startTime": 0}),
    )
    .await;
    let rows = rows.as_array().unwrap();
    let kinds: Vec<&str> = rows
        .iter()
        .map(|r| r["delta"]["type"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["send", "spotTransfer", "accountClassTransfer"]);
    for row in rows {
        let sample = real["info"]["userNonFundingLedgerUpdates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["delta"]["type"] == row["delta"]["type"])
            .expect("a real sample of the kind");
        same_shape(sample, row, "userNonFundingLedgerUpdates");
    }
    assert_eq!(rows[0]["delta"]["fee"], "0.0", "the receipt carries no fee");
    assert_eq!(
        rows[1]["delta"]["fee"], "1.0",
        "the first outbound send does"
    );
    assert_eq!(rows[1]["delta"]["feeToken"], "USDC");
    // The deposit's row, on the recipient's side, is a system-address transfer.
    let deposit = info_json(
        &state,
        serde_json::json!({"type": "userNonFundingLedgerUpdates", "user": Address::repeat_byte(0xdd)}),
    )
    .await;
    assert_eq!(
        deposit[0]["delta"]["user"],
        "0x2000000000000000000000000000000000000000"
    );
    // The window: nothing after the last row.
    let later = rows.last().unwrap()["time"].as_u64().unwrap() + 1;
    let none = info_json(
        &state,
        serde_json::json!({"type": "userNonFundingLedgerUpdates", "user": other, "startTime": later}),
    )
    .await;
    assert_eq!(none, serde_json::json!([]));
}

/// Subscribe through the request path (the ack) and take the first pushes.
fn subscribe(state: &ApiState, subscription: &Value) -> (Value, Vec<Value>, Live) {
    let mut subs: Vec<Live> = Vec::new();
    let request = serde_json::json!({"method": "subscribe", "subscription": subscription});
    let ack = request_reply(&request.to_string(), &mut subs, state);
    let ack = serde_json::to_value(&ack).unwrap();
    assert_eq!(ack["channel"], "subscriptionResponse", "{ack}");
    let mut live = subs.pop().expect("subscribed");
    let frames = pushes(&mut live, state, crate::now_ms())
        .iter()
        .map(|f| serde_json::from_str(f).unwrap())
        .collect();
    (ack, frames, live)
}

/// Law: each served channel's ack and first frame have the venue's captured
/// shapes.
#[test]
fn websocket_acks_and_frames_have_the_venues_shapes() {
    let (state, _) = world();
    let real = real();
    for (name, subscription) in [
        ("activeAssetCtx", serde_json::json!({"type": "activeAssetCtx", "coin": "ETH"})),
        ("activeAssetCtx:xyz:TSLA", serde_json::json!({"type": "activeAssetCtx", "coin": "xyz:TSLA"})),
    ] {
        let (ack, frames, _) = subscribe(&state, &subscription);
        let real = &real["ws"][name];
        same_shape(&real["ack"], &ack, &format!("{name} ack"));
        let first = frames.first().unwrap_or_else(|| panic!("{name}: no first frame"));
        same_shape(&real["first"], first, &format!("{name} first frame"));
    }
}

/// The venue's own subscription errors.
#[test]
fn subscription_errors_read_like_the_venues() {
    let (state, _) = world();
    let mut subs: Vec<Live> = Vec::new();
    let reply = |text: &str, subs: &mut Vec<Live>| {
        serde_json::to_value(request_reply(text, subs, &state)).unwrap()
    };
    let bogus = r#"{"method":"subscribe","subscription":{"type":"bogusChannel"}}"#;
    assert_eq!(
        reply(bogus, &mut subs)["data"],
        format!("Error parsing JSON into valid websocket request: {bogus}")
    );
    let unknown_coin =
        r#"{"method":"subscribe","subscription":{"type":"activeAssetCtx","coin":"NOPE"}}"#;
    assert_eq!(
        reply(unknown_coin, &mut subs)["data"],
        r#"Invalid subscription {"type":"activeAssetCtx","coin":"NOPE"}"#
    );
    let bbo = r#"{"method":"subscribe","subscription":{"type":"bbo","coin":"ETH"}}"#;
    assert_eq!(reply(bbo, &mut subs)["channel"], "subscriptionResponse");
    assert_eq!(reply(bbo, &mut subs)["data"], r#"Already subscribed: {"type":"bbo","coin":"ETH"}"#);
}

/// `bbo` pushes the best bid and ask once, then only when one changes.
#[test]
fn bbo_pushes_changes_only() {
    let (state, _) = world();
    let (_, first, mut bbo) = subscribe(&state, &serde_json::json!({"type": "bbo", "coin": "ETH"}));
    assert_eq!(first[0]["channel"], "bbo");
    assert_eq!(first[0]["data"]["coin"], "ETH");
    assert_eq!(first[0]["data"]["bbo"].as_array().unwrap().len(), 2);
    assert!(pushes(&mut bbo, &state, crate::now_ms()).is_empty(), "an unchanged book is silent");
}

/// The venue's error texts for a subscription it cannot parse and for an
/// unknown coin, replayed from the capture.
#[test]
fn the_venues_ws_errors_are_mirrored() {
    let (state, user) = world();
    let real = real();
    let sim_user = user.to_string();
    // The captured error texts, with the capture's placeholder user.
    let placeholder = "0x1111111111111111111111111111111111111111";
    let mut subs: Vec<Live> = Vec::new();
    for (name, subscription) in [
        (
            "webData2",
            serde_json::json!({"type": "webData2", "user": user}),
        ),
        (
            "activeAssetCtx:xyz:NOPE",
            serde_json::json!({"type": "activeAssetCtx", "coin": "xyz:NOPE"}),
        ),
    ] {
        let reply = request_reply(
            &serde_json::json!({"method": "subscribe", "subscription": subscription}).to_string(),
            &mut subs,
            &state,
        );
        let reply = serde_json::to_value(&reply).unwrap();
        let expected = &real["wsErrors"][name];
        assert_eq!(reply["channel"], expected["channel"], "{name}");
        assert_eq!(
            reply["data"]
                .as_str()
                .unwrap()
                .replace(&sim_user.to_lowercase(), placeholder),
            expected["data"].as_str().unwrap(),
            "{name}"
        );
    }
}

/// Law (H4): a stale feed is served as the venue serves a lagging node: 200,
/// the data as it stands, each clock the data's own. ETH last observed 40 s
/// ago, its book's re-read failing (the venue unreachable), then the
/// staleness drill: `metaAndAssetCtxs` answers 200 with the frozen mark,
/// `l2Book.time` is the book's observation and `clearinghouseState.time` its
/// position mark's, never the read's clock.
#[tokio::test]
async fn a_stalled_feed_is_served_with_its_own_time_never_the_reads() {
    let (state, user) = world();
    let feed = &state.feed;
    feed.attach_rest(
        crate::feed::rest::RestClient::new(&["http://127.0.0.1:1".to_string()]).unwrap(),
    );
    let observed = crate::now_ms() - 40_000;
    feed.put_ctx("ETH".into(), crate::wire::funding_ctx("97", "97"), observed);
    feed.put_book(book("ETH"), observed);
    let book_of = || info_json(&state, serde_json::json!({"type": "l2Book", "coin": "ETH"}));
    assert_eq!(
        book_of().await["time"],
        observed,
        "the re-read failed: as it stands"
    );
    diorama_market::market::Market::plane(feed.as_ref()).stall(60, crate::now_ms());

    let ctxs = info_json(&state, serde_json::json!({"type": "metaAndAssetCtxs"})).await;
    assert_eq!(ctxs[1][0]["markPx"], "97.0", "200 with the frozen mark");
    assert_eq!(book_of().await["time"], observed, "the book's observation");
    let account = info_json(
        &state,
        serde_json::json!({"type": "clearinghouseState", "user": user}),
    )
    .await;
    assert_eq!(account["time"], observed, "the position mark's observation");
}
