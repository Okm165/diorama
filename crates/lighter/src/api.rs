//! The venue's served API: Lighter's REST endpoints at Lighter's paths, with
//! Lighter's query parameters and response shapes
//! (<https://docs.lighter.xyz/api>). A missing or malformed parameter is
//! Lighter's `20001 invalid param`; every refusal is its `ResultCode` with
//! HTTP 400. The private reads (`accountActiveOrders`, `accountOrders`,
//! `accountLimits`, `accountOrderFills`, the deposit and withdrawal history,
//! the token list) require the `authorization` header's auth token, as
//! Lighter does, when the deployment verifies signatures: an API key's
//! (`crate::signature::Token`) or a read-only `ro:` token the venue issued
//! (`crate::tokens`); `20013 invalid auth` otherwise. Creating and revoking
//! a read-only token take an API key's token.
//!
//! - `GET  /api/v1/orderBookDetails?market_id=&filter=`
//! - `GET  /api/v1/assetDetails?asset_id=`
//! - `GET  /api/v1/orderBookOrders?market_id=&limit=`
//! - `GET  /api/v1/account?by=index|l1_address&value=`
//! - `GET  /api/v1/accountsByL1Address?l1_address=`
//! - `GET  /api/v1/accountActiveOrders?account_index=&market_id=`
//! - `GET  /api/v1/accountOrders?account_index=&client_order_indexes=`
//! - `GET  /api/v1/accountLimits?account_index=` (private: the account's tier
//!   and current fee ticks)
//! - `GET  /api/v1/accountOrderFills?account_index=&market_id=&between_timestamps=&limit=`
//! - `GET  /api/v1/positionFunding?account_index=&limit=&start_timestamp=&end_timestamp=&side=&market_ids=&cursor=`
//! - `GET  /api/v1/trades?sort_by=&limit=&account_index=&market_id=&type=&role=&ask_filter=&order_index=&from=&cursor=`
//!   (public: no auth token; `crate::trades`)
//! - `GET  /api/v1/tx?by=hash|sequence_index&value=`
//! - `GET  /api/v1/nextNonce?account_index=&api_key_index=`
//! - `GET  /api/v1/apikeys?account_index=&api_key_index=`
//! - `POST /api/v1/sendTx` (form: `tx_type`, `tx_info`, `price_protection`)
//! - `GET  /api/v1/withdrawalDelay`
//! - `GET  /api/v1/deposit/history?account_index=&l1_address=&cursor=&filter=` (`crate::history`)
//! - `GET  /api/v1/withdraw/history?account_index=&cursor=&filter=`
//! - `GET  /api/v1/tokens?account_index=`; `POST /api/v1/tokens/create` (form:
//!   `name`, `account_index`, `expiry`, `sub_account_access`, `scopes`);
//!   `POST /api/v1/tokens/revoke` (form: `token_id`, `account_index`)
//! - `GET  /stream`: the websocket (`crate::serve`)
//! - `GET  /` (the status document: `status`, `network_id`, `timestamp`)
use crate::error::{Error, Result, ACCOUNT_NOT_FOUND, INVALID_AUTH, INVALID_PARAM, TX_NOT_FOUND};
use crate::signature::{ApiKey, Token};
use crate::listing::MarketDetail;
use crate::render::{self, Live};
use crate::state::{AccountRow, OrderRecord};
use crate::venue::Venue;
use crate::wire::{
    Account, AccountLimits, ApiKeyRow, ApiKeys, DepositHistory, DetailedAccounts, NextNonce, OrderBookOrders, OrderFills, Orders, PositionFundings,
    RespGetApiTokens, RespPostApiToken, RespRevokeApiToken, RespSendTx, RespWithdrawalDelay, SimpleOrder, SubAccounts, WithdrawHistory,
};
use alloy_primitives::Address;
use axum::extract::{Form, Query, State};
use axum::http::header::AUTHORIZATION;
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use diorama_market::id::AccountId;
use diorama_market::market::Market;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::sync::Arc;

type Params = Query<BTreeMap<String, String>>;

/// The most client order indexes one `accountOrders` read may name (docs).
const MAX_CLIENT_INDEXES: usize = 20;

/// The most payments one `positionFunding` page holds (docs: `limit` 1 to 100).
const MAX_FUNDINGS: usize = 100;

/// The router over `venue`.
pub fn router(venue: Arc<Venue>) -> Router {
    let budget = axum::middleware::from_fn_with_state(venue.clone(), enforce);
    Router::new()
        .route("/", get(status))
        .route("/api/v1/orderBookDetails", get(order_book_details))
        .route("/api/v1/assetDetails", get(asset_details))
        .route("/api/v1/orderBookOrders", get(order_book_orders))
        .route("/api/v1/account", get(account))
        .route("/api/v1/accountsByL1Address", get(accounts_by_l1_address))
        .route("/api/v1/accountActiveOrders", get(account_active_orders))
        .route("/api/v1/accountOrders", get(account_orders))
        .route("/api/v1/accountLimits", get(account_limits))
        .route("/api/v1/accountOrderFills", get(account_order_fills))
        .route("/api/v1/positionFunding", get(position_funding))
        .route("/api/v1/tx", get(tx))
        .route("/api/v1/trades", get(crate::trades::trades))
        .route("/api/v1/nextNonce", get(next_nonce))
        .route("/api/v1/apikeys", get(api_keys))
        .route("/api/v1/sendTx", post(send_tx))
        .route("/api/v1/withdrawalDelay", get(withdrawal_delay))
        .route("/api/v1/deposit/history", get(deposit_history))
        .route("/api/v1/withdraw/history", get(withdraw_history))
        .route("/api/v1/tokens", get(tokens))
        .route("/api/v1/tokens/create", post(tokens_create))
        .route("/api/v1/tokens/revoke", post(tokens_revoke))
        .route("/stream", get(stream))
        .layer(budget)
        .with_state(venue)
}

/// Every request on the API port spends from the deployment's one minute
/// (`crate::enforce`); past it Lighter's 429, and the request is not served.
async fn enforce(State(venue): State<Arc<Venue>>, request: axum::extract::Request, next: axum::middleware::Next) -> axum::response::Response {
    if !venue.enforcer.request(crate::now_ms()) {
        return crate::relay::too_many();
    }
    next.run(request).await
}

/// A required parameter, or Lighter's refusal.
fn param<'a>(params: &'a BTreeMap<String, String>, name: &str) -> Result<&'a str> {
    params
        .get(name)
        .map(String::as_str)
        .ok_or_else(|| Error::rejected_with(INVALID_PARAM, name))
}

/// A required parameter parsed, or Lighter's refusal.
fn parsed<T: std::str::FromStr>(params: &BTreeMap<String, String>, name: &str) -> Result<T> {
    param(params, name)?
        .parse()
        .map_err(|_| Error::rejected_with(INVALID_PARAM, name))
}

/// An optional market id (absent, or Lighter's "all markets" 255).
fn market_filter(params: &BTreeMap<String, String>) -> Result<Option<u16>> {
    match params.get("market_id") {
        None => Ok(None),
        Some(_) => Ok(Some(parsed::<u16>(params, "market_id")?).filter(|id| *id != 255)),
    }
}

/// The source's perp documents, each quoted market's prices the plane's (a
/// scenario's held price included).
/// `GET /api/v1/assetDetails?asset_id=`: every margin asset the source
/// states, or the one asked, each its own document with the plane's index
/// price where the plane quotes the asset (by its symbol), else the source's.
async fn asset_details(State(venue): State<Arc<Venue>>, Query(params): Params) -> Result<Json<serde_json::Value>> {
    let assets = venue.market.assets().ok_or(diorama_market::Error::Warming)?;
    let only = match params.get("asset_id") {
        None => None,
        Some(_) => Some(parsed::<u16>(&params, "asset_id")?),
    };
    let mut details = Vec::new();
    for asset in &assets.assets {
        if only.is_some_and(|id| id != asset.detail.asset_id) {
            continue;
        }
        let mut document = asset.document.clone();
        let prices = venue.market.required_prices(&asset.detail.symbol);
        if let (Some(prices), Some(fields)) = (prices, document.as_object_mut()) {
            fields.insert("index_price".into(), text(prices.oracle, u32::from(asset.detail.price_decimals)));
        }
        details.push(document);
    }
    if only.is_some() && details.is_empty() {
        return Err(Error::rejected_with(INVALID_PARAM, "asset_id"));
    }
    Ok(Json(serde_json::json!({ "code": 200, "asset_details": details })))
}

async fn order_book_details(State(venue): State<Arc<Venue>>, Query(params): Params) -> Result<Json<serde_json::Value>> {
    let listing = venue.market.listing().ok_or(diorama_market::Error::Warming)?;
    let only = market_filter(&params)?;
    let mut details = Vec::new();
    for listed in &listing.markets {
        if only.is_some_and(|id| id != listed.detail.market_id) {
            continue;
        }
        let mut document = listed.document.clone();
        let prices = venue.market.required_prices(&listed.detail.symbol);
        if let (Some(prices), Some(fields)) = (prices, document.as_object_mut()) {
            let places = u32::from(listed.detail.price_decimals);
            fields.insert("mark_price".into(), text(prices.mark, places));
            fields.insert("index_price".into(), text(prices.oracle, places));
        }
        details.push(document);
    }
    if only.is_some() && details.is_empty() {
        return Err(Error::rejected(crate::error::INACTIVE_ORDER_BOOK));
    }
    Ok(Json(serde_json::json!({
        "code": 200,
        "order_book_details": details,
        "spot_order_book_details": [],
    })))
}

fn text(value: Decimal, places: u32) -> serde_json::Value {
    serde_json::Value::String(format!("{:.*}", places as usize, value.round_dp(places)))
}

/// The served book (a scenario's included), one resting order per level: a
/// read keeps the market's book wanted, and a book its stream has not
/// delivered is read once from the venue first. Each order states the
/// millisecond it expires at, [`RESTING_FOR_MS`] past the venue's clock, as
/// the venue's own resting orders do.
async fn order_book_orders(State(venue): State<Arc<Venue>>, Query(params): Params) -> Result<Json<OrderBookOrders>> {
    let id: u16 = parsed(&params, "market_id")?;
    let limit: usize = parsed(&params, "limit")?;
    let detail = market_by_id(&venue, id)?;
    let book = venue
        .market
        .ensure_book(&detail.symbol)
        .await
        .ok_or_else(|| Error::rejected(crate::error::INACTIVE_ORDER_BOOK))?;
    let expiry = i64::try_from(crate::now_ms()).unwrap_or(i64::MAX).saturating_add(RESTING_FOR_MS);
    let side = |levels: &[diorama_market::book::Level], offset: i64| -> Vec<SimpleOrder> {
        levels
            .iter()
            .take(limit)
            .zip(0..)
            .map(|(level, i)| SimpleOrder {
                order_index: offset + i,
                order_id: (offset + i).to_string(),
                owner_account_index: 0,
                initial_base_amount: format!("{:.*}", usize::from(detail.size_decimals), level.sz),
                remaining_base_amount: format!("{:.*}", usize::from(detail.size_decimals), level.sz),
                price: format!("{:.*}", usize::from(detail.price_decimals), level.px),
                order_expiry: expiry,
                transaction_time: 0,
            })
            .collect()
    };
    let (bids, asks) = (side(&book.levels[0], 1 << 49), side(&book.levels[1], 1 << 48));
    Ok(Json(OrderBookOrders {
        code: 200,
        total_asks: i64::try_from(asks.len()).unwrap_or(0),
        asks,
        total_bids: i64::try_from(bids.len()).unwrap_or(0),
        bids,
    }))
}

/// How long a served resting order lasts: Lighter's own resting orders
/// expire about 28 days after they rest (all 40 orders of the venue's
/// `orderBookOrders?market_id=0&limit=20`, read 13 Dec 2026, expired 27.9 to
/// 28 days ahead). A served order that stated `0` read as one that lapsed at
/// the epoch, and a consumer that reads only resting orders (DALOC's Lighter
/// codec) saw an empty book and no flow. Wrong if the venue's resting orders
/// stop stating a future expiry.
const RESTING_FOR_MS: i64 = 28 * 86_400 * 1_000;

/// A listed market by id, or Lighter's refusal.
fn market_by_id(venue: &Venue, id: u16) -> Result<MarketDetail> {
    let listing = venue.market.listing().ok_or(diorama_market::Error::Warming)?;
    listing
        .by_id(id)
        .map(|m| m.detail.clone())
        .ok_or_else(|| Error::rejected(crate::error::INACTIVE_ORDER_BOOK))
}

/// The accounts a `by`/`value` pair names.
fn accounts_named(venue: &Venue, params: &BTreeMap<String, String>) -> Result<Vec<(u64, AccountRow)>> {
    let value = param(params, "value")?;
    let named = match param(params, "by")? {
        "index" => {
            let index: u64 = value.parse().map_err(|_| Error::rejected_with(INVALID_PARAM, "value"))?;
            vec![(index, venue.account_row(index)?)]
        }
        "l1_address" => owned_by(venue, value)?,
        _ => return Err(Error::rejected_with(INVALID_PARAM, "by")),
    };
    if named.is_empty() {
        return Err(Error::rejected(ACCOUNT_NOT_FOUND));
    }
    Ok(named)
}

/// Every account `address` owns.
fn owned_by(venue: &Venue, address: &str) -> Result<Vec<(u64, AccountRow)>> {
    let address: Address = address.parse().map_err(|_| Error::rejected(crate::error::INVALID_PARAM))?;
    Ok(venue.read_state(|s| {
        s.accounts
            .iter()
            .filter(|(_, row)| row.l1_address == address)
            .map(|(index, row)| (*index, *row))
            .collect()
    }))
}

async fn account(State(venue): State<Arc<Venue>>, Query(params): Params) -> Result<Json<DetailedAccounts>> {
    let named = accounts_named(&venue, &params)?;
    let accounts = named
        .into_iter()
        .map(|(index, row)| venue.detailed_account(index, row))
        .collect::<Result<Vec<_>>>()?;
    Ok(Json(DetailedAccounts {
        code: 200,
        total: i64::try_from(accounts.len()).unwrap_or(0),
        accounts,
    }))
}

async fn accounts_by_l1_address(State(venue): State<Arc<Venue>>, Query(params): Params) -> Result<Json<SubAccounts>> {
    let address = param(&params, "l1_address")?.to_string();
    let owned = owned_by(&venue, &address)?;
    if owned.is_empty() {
        return Err(Error::rejected(ACCOUNT_NOT_FOUND));
    }
    let mut sub_accounts = Vec::new();
    for (index, row) in owned {
        let account = venue.sim.account(AccountId::Index(index))?.unwrap_or_default();
        let (_, figures) = venue.figures(&account)?;
        let pending = venue.sim.resting_orders(Some(AccountId::Index(index)))?.len();
        let margin = render::margin(&figures);
        sub_accounts.push(Account {
            identity: render::identity(index, row, pending),
            available_balance: margin.available_balance,
            collateral: margin.collateral,
        });
    }
    Ok(Json(SubAccounts {
        code: 200,
        l1_address: address,
        sub_accounts,
    }))
}

/// The account a private read is for. When the deployment verifies
/// signatures, the `authorization` header's token must be an API key's (it
/// must parse, name a key the account registered, be unexpired and be that
/// key's signature) or a read-only token the venue issued that reads the
/// account (Lighter's `20013 invalid auth` otherwise); an `account_index`
/// naming an account the token does not read is refused (`accountOrders`'
/// defaults to the token's). Unverified, it is the `account_index`'s.
fn private_account(venue: &Venue, headers: &HeaderMap, params: &BTreeMap<String, String>) -> Result<u64> {
    if !venue.settings.signatures.verify {
        return account_index(venue, params);
    }
    let header = authorization(headers)?;
    if header.starts_with("ro:") {
        return read_token_account(venue, header, params);
    }
    let account = api_key_account(venue, header)?;
    if params.get("account_index").is_some_and(|named| named.parse::<u64>().ok() != Some(account)) {
        return Err(Error::rejected_with(INVALID_AUTH, "token is for another account"));
    }
    venue.account_row(account)?;
    Ok(account)
}

/// The `authorization` header, or Lighter's refusal.
fn authorization(headers: &HeaderMap) -> Result<&str> {
    headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| Error::rejected_with(INVALID_AUTH, "missing authorization"))
}

/// The account an API key's auth token `header` speaks for: it parses, names
/// a key the account registered, is unexpired and is that key's signature.
fn api_key_account(venue: &Venue, header: &str) -> Result<u64> {
    let token = Token::parse(header)?;
    let key = venue
        .read_state(|s| s.api_key(token.account, token.api_key))
        .and_then(|bytes| ApiKey::from_bytes(&bytes));
    token.verify(key, crate::now_ms())?;
    Ok(token.account)
}

/// The account a read-only token reads: the `account_index` named (its own
/// by default), which the token must reach.
fn read_token_account(venue: &Venue, header: &str, params: &BTreeMap<String, String>) -> Result<u64> {
    let token = venue
        .read_state(|s| s.read_tokens.iter().find(|t| t.api_token == header).cloned())
        .ok_or_else(|| Error::rejected_with(INVALID_AUTH, "invalid read-only token"))?;
    let account = match params.get("account_index") {
        Some(_) => parsed(params, "account_index")?,
        None => token.account_index,
    };
    if !token.reads(account, crate::now_ms() / 1000, |a, b| venue.same_owner(a, b)) {
        return Err(Error::rejected_with(INVALID_AUTH, "the read-only token does not read this account"));
    }
    venue.account_row(account)?;
    Ok(account)
}

/// The account a token write (create, revoke) is for: with verification, an
/// API key's token of that account (a read-only token signs nothing).
fn signing_account(venue: &Venue, headers: &HeaderMap, account: u64) -> Result<()> {
    if venue.settings.signatures.verify {
        let header = authorization(headers)?;
        if header.starts_with("ro:") || api_key_account(venue, header)? != account {
            return Err(Error::rejected_with(INVALID_AUTH, "an API key's token of the account is required"));
        }
    }
    venue.account_row(account)?;
    Ok(())
}

fn account_index(venue: &Venue, params: &BTreeMap<String, String>) -> Result<u64> {
    let index: u64 = parsed(params, "account_index")?;
    venue.account_row(index)?;
    Ok(index)
}

impl Venue {
    /// An order record's live state ([`Live`]): the engine's order, found by
    /// the client id (`cloid`) the engine stores for the record's client
    /// index. No second status lives in the record.
    pub fn live(&self, account: u64, record: &OrderRecord) -> Result<Live> {
        let Some(cloid) = crate::tx::client_id(record.client_order_index) else {
            return Ok(Live::of_record(record));
        };
        let who = AccountId::Index(account);
        if let Some(resting) = self.sim.resting_by_cloid(who, cloid)? {
            return Ok(Live::resting(&resting));
        }
        Ok(match self.sim.terminal_by_cloid(who, cloid)? {
            Some(ended) => Live::ended(ended.status, ended.filled_sz, ended.avg_px),
            None => Live::of_record(record),
        })
    }

    /// The records rendered with their live state.
    fn rendered(&self, account: u64, records: Vec<OrderRecord>) -> Result<Orders> {
        let listing = self.market.listing().ok_or(diorama_market::Error::Warming)?;
        let mut orders = Vec::new();
        for record in records {
            let Some(listed) = listing.by_id(record.market_id) else {
                continue;
            };
            let live = self.live(account, &record)?;
            orders.push(render::order(&record, &live, &listed.detail, account));
        }
        Ok(Orders { code: 200, orders })
    }
}

/// The account's resting orders (one market's, when named), read from the
/// engine's own resting state by each record's client id.
async fn account_active_orders(State(venue): State<Arc<Venue>>, headers: HeaderMap, Query(params): Params) -> Result<Json<Orders>> {
    let index = private_account(&venue, &headers, &params)?;
    let only = market_filter(&params)?;
    let who = AccountId::Index(index);
    let records: Vec<OrderRecord> = venue.read_state(|s| {
        s.orders
            .get(&index)
            .map(|orders| orders.iter().cloned().collect())
            .unwrap_or_default()
    });
    let mut active = Vec::new();
    for record in records {
        let Some(cloid) = crate::tx::client_id(record.client_order_index) else {
            continue;
        };
        if venue.sim.resting_by_cloid(who, cloid)?.is_some()
            && only.is_none_or(|id| id == record.market_id)
        {
            active.push(record);
        }
    }
    Ok(Json(venue.rendered(index, active)?))
}

/// The account's orders by client order index (at most 20).
async fn account_orders(State(venue): State<Arc<Venue>>, headers: HeaderMap, Query(params): Params) -> Result<Json<Orders>> {
    let index = private_account(&venue, &headers, &params)?;
    let wanted: Vec<i64> = param(&params, "client_order_indexes")?
        .split(',')
        .map(|i| i.trim().parse())
        .collect::<std::result::Result<_, _>>()
        .map_err(|_| Error::rejected_with(INVALID_PARAM, "client_order_indexes"))?;
    if wanted.is_empty() || wanted.len() > MAX_CLIENT_INDEXES {
        return Err(Error::rejected_with(INVALID_PARAM, "client_order_indexes"));
    }
    let records = venue.read_state(|s| {
        wanted
            .iter()
            .filter_map(|client| s.order_by_client(index, *client).cloned())
            .collect()
    });
    Ok(Json(venue.rendered(index, records)?))
}

/// The account's limits (`accountLimits`): Lighter's Standard tier, every
/// account's here, its current fee ticks the rates this simulator charges
/// (`rules::rules`'s perpetual rates, none, as Standard's 0 and 0), so what a
/// client reads of a trade's omitted rate is the fee it was charged. A change
/// to those rates shows here at once, under a tier no longer named for them,
/// and `an_accounts_limits_state_the_standard_tier_it_is_charged_at` fails.
/// What Lighter states beside (the LLP's limits, LIT stakes, the BO tier) is
/// none of this simulator's: none, zero, and no discount (`bo_fee_rate` 1).
async fn account_limits(State(venue): State<Arc<Venue>>, headers: HeaderMap, Query(params): Params) -> Result<Json<AccountLimits>> {
    private_account(&venue, &headers, &params)?;
    let rates = venue.sim.rules().fees.perp;
    let tick = |rate: Decimal| (rate * Decimal::from(1_000_000)).trunc().try_into().unwrap_or(i64::MAX);
    Ok(Json(AccountLimits {
        code: 200,
        max_llp_percentage: 0,
        user_tier: "standard".into(),
        can_create_public_pool: false,
        max_llp_amount: "0".into(),
        current_maker_fee_tick: tick(rates.maker),
        current_taker_fee_tick: tick(rates.taker),
        effective_lit_stakes: "0".into(),
        leased_lit: "0".into(),
        user_tier_name: "standard".into(),
        bo_user_tier_name: "standard".into(),
        bo_fee_rate: 1,
    }))
}

/// The account's fills in one market between two Unix seconds, newest
/// first, at most `limit`.
async fn account_order_fills(State(venue): State<Arc<Venue>>, headers: HeaderMap, Query(params): Params) -> Result<Json<OrderFills>> {
    let index = private_account(&venue, &headers, &params)?;
    let id: u16 = parsed(&params, "market_id")?;
    let limit: usize = parsed(&params, "limit")?;
    let (from, to) = param(&params, "between_timestamps")?
        .split_once('-')
        .and_then(|(a, b)| Some((a.parse::<u64>().ok()?, b.parse::<u64>().ok()?)))
        .ok_or_else(|| Error::rejected_with(INVALID_PARAM, "between_timestamps"))?;
    let detail = market_by_id(&venue, id)?;
    let records: Vec<OrderRecord> = venue.read_state(|s| s.orders.get(&index).map(|o| o.iter().cloned().collect()).unwrap_or_default());
    let mut fills: Vec<_> = venue
        .sim
        .user_fills(AccountId::Index(index))
        .unwrap_or_default()
        .into_iter()
        .filter(|f| f.coin == detail.symbol && (from * 1000..=to.saturating_mul(1000)).contains(&f.time))
        .collect();
    fills.sort_by_key(|f| std::cmp::Reverse(f.tid));
    let fills = fills.iter().take(limit).map(|f| render::fill(f, &detail, &records)).collect();
    Ok(Json(OrderFills {
        code: 200,
        market_id: id,
        fills,
    }))
}

/// An account's funding payments: the engine's own ledger rows (the ones
/// Hyperliquid serves as `userFunding`), newest first, in Lighter's shape and
/// paging. `limit` is required, 1 to 100; `start_timestamp` (inclusive) and
/// `end_timestamp` are milliseconds; `side` and `market_ids` (or the
/// deprecated `market_id`, 255 every market) filter; `cursor` is the opaque
/// `next_cursor` a full page returned (base64 of `{"index": n}`, as mainnet's
/// reads), and the next page holds the payments after it. An unknown account
/// is `21100`, a bad parameter `20001`, as on mainnet.
async fn position_funding(State(venue): State<Arc<Venue>>, Query(params): Params) -> Result<Json<PositionFundings>> {
    let index = account_index(&venue, &params)?;
    let limit: usize = parsed(&params, "limit")?;
    if !(1..=MAX_FUNDINGS).contains(&limit) {
        return Err(Error::rejected_with(INVALID_PARAM, "limit"));
    }
    let optional = |name: &str| params.get(name).map(|_| parsed::<u64>(&params, name)).transpose();
    let (start, end) = (optional("start_timestamp")?.unwrap_or(0), optional("end_timestamp")?.unwrap_or(u64::MAX));
    let side = match params.get("side").map(String::as_str) {
        None | Some("all") => None,
        Some("long") => Some(false),
        Some("short") => Some(true),
        Some(_) => return Err(Error::rejected_with(INVALID_PARAM, "side")),
    };
    let markets: Option<Vec<u16>> = match params.get("market_ids") {
        Some(list) => Some(
            list.split(',')
                .map(|id| id.trim().parse().map_err(|_| Error::rejected_with(INVALID_PARAM, "market_ids")))
                .collect::<Result<_>>()?,
        ),
        None => market_filter(&params)?.map(|id| vec![id]),
    };
    let after = params.get("cursor").map(|c| cursor_index(c)).transpose()?;
    let listing = venue.market.listing().ok_or(diorama_market::Error::Warming)?;
    let mut fundings: Vec<_> = venue
        .sim
        .user_fundings(AccountId::Index(index), start)
        .unwrap_or_default()
        .iter()
        .filter(|f| f.time <= end && side.is_none_or(|short| f.szi.is_sign_negative() == short))
        .filter_map(|f| listing.by_symbol(&f.coin).map(|m| render::position_funding(f, &m.detail)))
        .filter(|p| markets.as_ref().is_none_or(|ids| ids.contains(&p.market_id)))
        .filter(|p| after.is_none_or(|after| p.funding_id < after))
        .collect();
    fundings.sort_by_key(|p| std::cmp::Reverse(p.funding_id));
    fundings.truncate(limit);
    let next_cursor = (fundings.len() == limit).then(|| fundings.last().map(|p| cursor(p.funding_id))).flatten();
    Ok(Json(PositionFundings { code: 200, position_fundings: fundings, next_cursor }))
}

/// A page's cursor: base64 of `{"index": n}`, mainnet's shape.
pub(crate) fn cursor(index: u64) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(serde_json::json!({ "index": index }).to_string())
}

/// The index a cursor names, or Lighter's refusal.
pub(crate) fn cursor_index(cursor: &str) -> Result<u64> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(cursor)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|value| value.get("index").and_then(serde_json::Value::as_u64))
        .ok_or_else(|| Error::rejected_with(INVALID_PARAM, "cursor"))
}

async fn tx(State(venue): State<Arc<Venue>>, Query(params): Params) -> Result<Json<crate::wire::EnrichedTx>> {
    let value = param(&params, "value")?;
    let record = match param(&params, "by")? {
        "hash" => venue.read_state(|s| s.txs.get(value).cloned()),
        "sequence_index" => {
            let sequence: u64 = value.parse().map_err(|_| Error::rejected_with(INVALID_PARAM, "value"))?;
            venue.read_state(|s| s.txs.values().find(|t| t.sequence_index == sequence).cloned())
        }
        _ => return Err(Error::rejected_with(INVALID_PARAM, "by")),
    };
    let record = record.ok_or_else(|| Error::rejected(TX_NOT_FOUND))?;
    Ok(Json(render::tx(&record, venue.withdrawal_delay_ms())))
}

async fn next_nonce(State(venue): State<Arc<Venue>>, Query(params): Params) -> Result<Json<NextNonce>> {
    let index = account_index(&venue, &params)?;
    let key: u8 = parsed(&params, "api_key_index")?;
    Ok(Json(NextNonce {
        code: 200,
        nonce: venue.read_state(|s| s.next_nonce(index, key)),
    }))
}

async fn api_keys(State(venue): State<Arc<Venue>>, Query(params): Params) -> Result<Json<ApiKeys>> {
    let index = account_index(&venue, &params)?;
    let wanted: u8 = parsed(&params, "api_key_index")?;
    let keys = venue.read_state(|s| {
        s.api_keys
            .get(&index)
            .map(|keys| {
                keys.iter()
                    .filter(|(key, _)| wanted == 255 || **key == wanted)
                    .map(|(key, public)| ApiKeyRow {
                        account_index: index,
                        api_key_index: *key,
                        nonce: s.next_nonce(index, *key),
                        key_type: ApiKey::from_bytes(public).map_or(1, ApiKey::key_type),
                        public_key: ApiKey::from_bytes(public)
                            .map_or_else(|| alloy_primitives::hex::encode(public), ApiKey::shown),
                    })
                    .collect()
            })
            .unwrap_or_default()
    });
    Ok(Json(ApiKeys {
        code: 200,
        api_keys: keys,
    }))
}

async fn send_tx(State(venue): State<Arc<Venue>>, Form(form): Form<BTreeMap<String, String>>) -> Result<Json<RespSendTx>> {
    let tx_type: u8 = parsed(&form, "tx_type")?;
    let tx_info = param(&form, "tx_info")?;
    // An order trades against its market's book: the book is wanted from now
    // on, and read from the venue first when its stream has not delivered it.
    if let Some(symbol) = order_market(&venue, tx_info) {
        let _ = venue.market.ensure_book(&symbol).await;
    }
    let sent = venue.send_tx(tx_type, tx_info)?;
    Ok(Json(RespSendTx {
        code: 200,
        tx_hash: sent.tx_hash,
        predicted_execution_time_ms: i64::try_from(sent.executed_at).unwrap_or(i64::MAX),
    }))
}

/// The market a transaction's `MarketIndex` names, when it names a listed
/// one (an order, a cancel, a modify). Pure.
fn order_market(venue: &Venue, tx_info: &str) -> Option<String> {
    let info: serde_json::Value = serde_json::from_str(tx_info).ok()?;
    let id = u16::try_from(info.get("MarketIndex")?.as_u64()?).ok()?;
    Some(venue.market.listing()?.by_id(id)?.detail.symbol.clone())
}

/// A history read's filter and cursor, or Lighter's refusal.
fn history_params(params: &BTreeMap<String, String>) -> Result<(crate::history::Filter, Option<crate::history::Cursor>)> {
    let filter = crate::history::Filter::parse(params.get("filter").map(String::as_str)).ok_or_else(|| Error::rejected_with(INVALID_PARAM, "filter"))?;
    let after = params
        .get("cursor")
        .filter(|c| !c.is_empty())
        .map(|c| crate::history::Cursor::decode(c).ok_or_else(|| Error::rejected_with(INVALID_PARAM, "cursor")))
        .transpose()?;
    Ok((filter, after))
}

/// `GET /api/v1/deposit/history`: the account's deposits (`crate::history`),
/// for the L1 address that owns it.
async fn deposit_history(State(venue): State<Arc<Venue>>, headers: HeaderMap, Query(params): Params) -> Result<Json<DepositHistory>> {
    let account = private_account(&venue, &headers, &params)?;
    let l1: Address = parsed(&params, "l1_address")?;
    if venue.account_row(account)?.l1_address != l1 {
        return Err(Error::rejected_with(INVALID_PARAM, "l1_address"));
    }
    let (filter, after) = history_params(&params)?;
    let (deposits, cursor) = crate::history::deposits(&venue.transfer_rows(account)?, filter, after);
    Ok(Json(DepositHistory { code: 200, deposits, cursor }))
}

/// `GET /api/v1/withdraw/history`: the account's withdrawals.
async fn withdraw_history(State(venue): State<Arc<Venue>>, headers: HeaderMap, Query(params): Params) -> Result<Json<WithdrawHistory>> {
    let account = private_account(&venue, &headers, &params)?;
    let (filter, after) = history_params(&params)?;
    let (withdraws, cursor) = crate::history::withdraws(&venue.transfer_rows(account)?, filter, after, |l2| venue.paid(l2));
    Ok(Json(WithdrawHistory { code: 200, withdraws, cursor }))
}

/// `GET /api/v1/tokens`: the read-only tokens issued for the account.
async fn tokens(State(venue): State<Arc<Venue>>, headers: HeaderMap, Query(params): Params) -> Result<Json<RespGetApiTokens>> {
    let account = private_account(&venue, &headers, &params)?;
    let api_tokens = venue.read_state(|s| s.read_tokens.iter().filter(|t| t.account_index == account).map(crate::tokens::ReadToken::wire).collect());
    Ok(Json(RespGetApiTokens { code: 200, api_tokens }))
}

/// A form's boolean (`true`/`false`, any case, or `1`/`0`), or Lighter's
/// refusal.
fn flag(form: &BTreeMap<String, String>, name: &str) -> Result<bool> {
    match param(form, name)?.to_ascii_lowercase().as_str() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        _ => Err(Error::rejected_with(INVALID_PARAM, name)),
    }
}

/// `POST /api/v1/tokens/create`: a read-only token for the account, `read.*`
/// only, living 5 minutes to 10 years (docs).
async fn tokens_create(State(venue): State<Arc<Venue>>, headers: HeaderMap, Form(form): Form<BTreeMap<String, String>>) -> Result<Json<RespPostApiToken>> {
    let account: u64 = parsed(&form, "account_index")?;
    signing_account(&venue, &headers, account)?;
    let name = param(&form, "name")?.to_string();
    let expiry: u64 = parsed(&form, "expiry")?;
    let sub_account_access = flag(&form, "sub_account_access")?;
    if form.get("scopes").is_some_and(|scopes| scopes != crate::tokens::SCOPES) {
        return Err(Error::rejected_with(INVALID_PARAM, "scopes"));
    }
    if !crate::tokens::life_allowed(expiry, crate::now_ms() / 1000) {
        return Err(Error::rejected_with(INVALID_PARAM, "expiry"));
    }
    let token = venue.with_state(|s| {
        s.last_token_id = s.last_token_id.saturating_add(1);
        let token = crate::tokens::ReadToken::issue(s.last_token_id, (&name, account), (expiry, sub_account_access), crate::tokens::random());
        s.read_tokens.push(token.clone());
        Ok(token)
    })?;
    Ok(Json(RespPostApiToken { code: 200, token: token.wire() }))
}

/// `POST /api/v1/tokens/revoke`: the account's token `token_id` reads no more.
async fn tokens_revoke(State(venue): State<Arc<Venue>>, headers: HeaderMap, Form(form): Form<BTreeMap<String, String>>) -> Result<Json<RespRevokeApiToken>> {
    let account: u64 = parsed(&form, "account_index")?;
    signing_account(&venue, &headers, account)?;
    let token_id: u64 = parsed(&form, "token_id")?;
    venue.with_state(|s| {
        let token = s
            .read_tokens
            .iter_mut()
            .find(|t| t.token_id == token_id && t.account_index == account)
            .ok_or_else(|| Error::rejected_with(INVALID_PARAM, "token_id"))?;
        token.revoked = true;
        Ok(())
    })?;
    Ok(Json(RespRevokeApiToken {
        code: 200,
        token_id: i64::try_from(token_id).unwrap_or(i64::MAX),
        revoked: true,
    }))
}

/// `GET /stream`: the venue's websocket, on the session both sims share.
async fn stream(State(venue): State<Arc<Venue>>, upgrade: axum::extract::ws::WebSocketUpgrade) -> axum::response::Response {
    let server = Arc::new(crate::serve::StreamServer::new(venue.market.clone()).with_venue(venue.clone()));
    let sessions = venue.sessions.clone();
    upgrade.on_upgrade(move |socket| diorama_follow::serve::session(server, socket, sessions))
}

/// Lighter mainnet's network id, as its status document names it.
const NETWORK_ID: u32 = 1;

/// `GET /`: the status document Lighter mainnet answers at its root
/// (measured 2026-12-07: `{"status":200,"network_id":1,"timestamp":<unix
/// seconds>}`), the clock a client reads Lighter's time from.
async fn status() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "status": 200,
        "network_id": NETWORK_ID,
        "timestamp": crate::now_ms() / 1000,
    }))
}

/// The secure withdrawal's delay: the real venue's, as last read
/// ([`Venue::withdrawal_delay_ms`]), the one a withdrawal requested now waits.
async fn withdrawal_delay(State(venue): State<Arc<Venue>>) -> Json<RespWithdrawalDelay> {
    Json(RespWithdrawalDelay {
        seconds: i64::try_from(venue.withdrawal_delay_ms() / 1000).unwrap_or(i64::MAX),
    })
}
