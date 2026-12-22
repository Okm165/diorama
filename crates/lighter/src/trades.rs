//! `GET /api/v1/trades`: the venue's public trade record
//! (<https://docs.lighter.xyz/api/orders/trades>): "trades for lighter
//! accounts, including sub-accounts and public pools. Public: no auth token
//! is required for any account." A client sees here what was done to its
//! account, a venue's taking of a position included.
//!
//! Each row is one fill of the engine's ledger in the venue's `Trade` shape
//! (recorded 2026-12-09, `fixtures/trades.json`), from the side of the account
//! that holds the fill:
//!
//! - `type` is `liquidation` for a fill the engine made liquidating an account
//!   (its market close, and the LLP's takeover), `deleverage` for a fill the
//!   engine recorded as an auto-deleveraging close (its explicit event,
//!   `diorama_market::engine::ledger::FillAdl`), `market-settlement` for a
//!   close no order made on a market no longer active (a delisting), and
//!   `trade` for every other fill;
//! - the account's own side carries its order's index and client index and,
//!   for an order sent through `sendTx`, that transaction's hash; a fill no
//!   transaction made carries a hash from its trade id (80 hex digits, the
//!   venue's length);
//! - the other side is account [`BOOK_MAKER`], the simulator's one maker,
//!   unless the fill is a liquidation's, which names the liquidated account and
//!   the LLP (a stated difference: the real book has many owners);
//! - fees are rates in millionths and, like every zero field, omitted when
//!   zero; the position before the fill and whether it changed sign are the
//!   account's own side's (the other side's are not known here).
//!
//! Rows sort newest first (`sort_by` is required; the trade id, the block
//! height and the timestamp all grow with the engine's trade id), at most
//! `limit` (1 to 100, required) a page, `next_cursor` naming where the next
//! page starts. Every filter the venue documents is read; one this simulator
//! has nothing for (an integrator, a spot or binary market) matches nothing.
//! A malformed parameter is `20001 invalid param`, an unknown account
//! `21100 account not found: <index>`, as the venue answers them.
use crate::api::{cursor, cursor_index};
use crate::error::{Error, Result, ACCOUNT_NOT_FOUND, INVALID_PARAM};
use crate::listing::MarketDetail;
use crate::render::{fixed, usdc};
use crate::venue::Venue;
use crate::wire::{Trade, TradeFigures, TradeSides, Trades};
use axum::extract::{Query, State};
use axum::Json;
use diorama_market::engine::ledger::{LiquidationMethod, UserFill};
use diorama_market::id::AccountId;
use rust_decimal::Decimal;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// The account on the other side of a fill against the book: the simulator's
/// one maker (the served book's orders carry it as their owner).
pub const BOOK_MAKER: u64 = 0;

/// The most rows a page holds (docs: `limit` 1 to 100).
const MAX_TRADES: usize = 100;

/// The field rows are sorted by and `from` counts in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortBy {
    TradeId,
    Timestamp,
}

/// The fill's role a query selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    All,
    Maker,
    Taker,
}

/// A query, read as the venue reads it.
#[derive(Debug, Clone)]
struct Asked {
    account: Option<u64>,
    market: Option<u16>,
    /// `market_type` selects the perps (the only kind simulated).
    perps: bool,
    order: Option<i64>,
    skip: [Option<i64>; 2],
    before_cursor: Option<u64>,
    sort: SortBy,
    from: Option<u64>,
    ask: Option<bool>,
    role: Role,
    kind: Option<String>,
    /// An integrator was named: none attributes trades here.
    integrator: bool,
    limit: usize,
}

/// The account's own side of one fill: its order, and the transaction that
/// sent it.
#[derive(Debug, Clone)]
struct Own {
    account: u64,
    order: i64,
    client: i64,
    tx_hash: Option<String>,
}

type Params = BTreeMap<String, String>;

/// `GET /api/v1/trades` (see the module docs).
pub async fn trades(State(venue): State<Arc<Venue>>, Query(params): Query<Params>) -> Result<Json<Trades>> {
    let asked = asked(&params)?;
    if let Some(account) = asked.account {
        let known = venue.read_state(|s| s.accounts.contains_key(&account))
            || venue.sim.account(AccountId::Index(account))?.is_some();
        if !known {
            return Err(Error::rejected_with(ACCOUNT_NOT_FOUND, &account.to_string()));
        }
    }
    let mut rows = rows(&venue, &asked)?;
    rows.sort_by_key(|(trade, time)| std::cmp::Reverse((sort_key(asked.sort, trade, *time), trade.trade_id)));
    rows.truncate(asked.limit);
    let next_cursor = (rows.len() == asked.limit).then(|| rows.last().map(|(t, _)| cursor(t.trade_id))).flatten();
    Ok(Json(Trades {
        code: 200,
        next_cursor,
        trades: rows.into_iter().map(|(trade, _)| trade).collect(),
    }))
}

fn sort_key(sort: SortBy, trade: &Trade, time: u64) -> u64 {
    match sort {
        SortBy::TradeId => trade.trade_id,
        SortBy::Timestamp => time,
    }
}

/// The venue's refusal of a parameter.
fn invalid() -> Error {
    Error::rejected(INVALID_PARAM)
}

/// An optional integer parameter (`-1`, the venue's "none", reads as absent).
fn number(params: &Params, name: &str) -> Result<Option<i64>> {
    params
        .get(name)
        .map(|v| v.parse::<i64>().map_err(|_| invalid()))
        .transpose()
        .map(|v| v.filter(|n| *n != -1))
}

/// The query's fields, or `20001`.
fn asked(params: &Params) -> Result<Asked> {
    let sort = match params.get("sort_by").map(String::as_str) {
        Some("trade_id" | "block_height") => SortBy::TradeId,
        Some("timestamp") => SortBy::Timestamp,
        _ => return Err(invalid()),
    };
    if params.get("sort_dir").is_some_and(|d| d != "desc") {
        return Err(invalid());
    }
    let limit: usize = params.get("limit").and_then(|l| l.parse().ok()).ok_or_else(invalid)?;
    if !(1..=MAX_TRADES).contains(&limit) {
        return Err(invalid());
    }
    let account = number(params, "account_index")?.map(|a| u64::try_from(a).map_err(|_| invalid())).transpose()?;
    let market = number(params, "market_id")?
        .map(|m| u16::try_from(m).map_err(|_| invalid()))
        .transpose()?
        .filter(|m| *m != 255);
    let order = match params.get("order_index_str") {
        Some(text) => Some(text.parse::<i64>().map_err(|_| invalid())?),
        None => number(params, "order_index")?,
    };
    Ok(Asked {
        account,
        market,
        perps: params.get("market_type").is_none_or(|t| t.split(',').any(|k| matches!(k, "all" | "perp"))),
        order,
        skip: [skipped(params, "skip_ask_order_id")?, skipped(params, "skip_bid_order_id")?],
        before_cursor: params.get("cursor").map(|c| cursor_index(c)).transpose()?,
        sort,
        from: number(params, "from")?.map(|f| u64::try_from(f).map_err(|_| invalid())).transpose()?,
        ask: number(params, "ask_filter")?.map(|a| a == 1),
        role: role(params)?,
        kind: kind_filter(params)?,
        integrator: number(params, "integrator_account_index")?.is_some(),
        limit,
    })
}

fn skipped(params: &Params, name: &str) -> Result<Option<i64>> {
    params.get(name).map(|v| v.parse::<i64>().map_err(|_| invalid())).transpose()
}

fn role(params: &Params) -> Result<Role> {
    match params.get("role").map(String::as_str) {
        None | Some("all") => Ok(Role::All),
        Some("maker") => Ok(Role::Maker),
        Some("taker") => Ok(Role::Taker),
        Some(_) => Err(invalid()),
    }
}

/// `type`: one of the record types, or every one.
fn kind_filter(params: &Params) -> Result<Option<String>> {
    match params.get("type").map(String::as_str) {
        None | Some("all") => Ok(None),
        Some(kind @ ("trade" | "liquidation" | "deleverage" | "market-settlement")) => Ok(Some(kind.to_string())),
        Some(_) => Err(invalid()),
    }
}

/// `account`'s trades after trade id `after`, oldest first, in the shape
/// `GET /api/v1/trades` serves them (`account_all`'s trades). A fill in a
/// market the listing no longer carries is left out, as the REST read does.
pub(crate) fn account_trades(venue: &Venue, account: u64, after: u64) -> Vec<Trade> {
    let Some(listing) = venue.market.listing() else {
        return Vec::new();
    };
    let owns = own_sides(venue, account);
    let mut out: Vec<Trade> = venue
        .sim
        .user_fills(AccountId::Index(account))
        .unwrap_or_default()
        .iter()
        .filter(|fill| fill.tid > after)
        .filter_map(|fill| {
            let listed = listing.by_symbol(&fill.coin)?;
            Some(trade(fill, &listed.detail, &owns(fill), counterparty(account, fill, venue.settings.llp)))
        })
        .collect();
    out.sort_by_key(|t| t.trade_id);
    out
}

/// Every row the query selects, with its fill's time, unsorted.
fn rows(venue: &Venue, asked: &Asked) -> Result<Vec<(Trade, u64)>> {
    if !asked.perps || asked.integrator {
        return Ok(Vec::new());
    }
    let listing = venue.market.listing().ok_or(diorama_market::Error::Warming)?;
    let accounts = match asked.account {
        Some(account) => vec![account],
        None => venue.read_state(|s| s.accounts.keys().copied().chain([venue.settings.llp]).collect()),
    };
    let mut rows = Vec::new();
    for account in accounts {
        let owns = own_sides(venue, account);
        for fill in venue.sim.user_fills(AccountId::Index(account)).unwrap_or_default() {
            let Some(listed) = listing.by_symbol(&fill.coin) else {
                continue;
            };
            let own = owns(&fill);
            let trade = trade(&fill, &listed.detail, &own, counterparty(account, &fill, venue.settings.llp));
            if asked.keeps(&trade, &fill, &own) {
                rows.push((trade, fill.time));
            }
        }
    }
    Ok(rows)
}

impl Asked {
    /// Whether a row passes every filter.
    fn keeps(&self, trade: &Trade, fill: &UserFill, own: &Own) -> bool {
        let ask = fill.side == "A";
        let taker = fill.crossed;
        let since = match self.sort {
            SortBy::TradeId => trade.trade_id,
            SortBy::Timestamp => fill.time,
        };
        self.market.is_none_or(|m| m == trade.market_id)
            && self.kind.as_deref().is_none_or(|k| k == trade.kind)
            && self.order.is_none_or(|o| o == own.order)
            && self.ask.is_none_or(|a| a == ask)
            && match self.role {
                Role::All => true,
                Role::Maker => !taker,
                Role::Taker => taker,
            }
            && self.skip[0].is_none_or(|s| s != trade.sides.ask_id)
            && self.skip[1].is_none_or(|s| s != trade.sides.bid_id)
            && self.before_cursor.is_none_or(|c| trade.trade_id < c)
            && self.from.is_none_or(|f| since < f)
    }
}

/// The account's own side of each of its fills: its order's indexes, found
/// by the client id the engine keeps, and the `sendTx` that placed it.
fn own_sides(venue: &Venue, account: u64) -> impl Fn(&UserFill) -> Own {
    let (records, sent): (Vec<_>, HashMap<i64, String>) = venue.read_state(|s| {
        let records = s.orders.get(&account).map(|o| o.iter().cloned().collect()).unwrap_or_default();
        let sent = s
            .txs
            .values()
            .filter(|t| t.account_index == account && t.tx_type == crate::tx::CREATE_ORDER)
            .map(|t| (t.nonce, t.hash.clone()))
            .collect();
        (records, sent)
    });
    move |fill: &UserFill| {
        let record = records.iter().find(|r: &&crate::state::OrderRecord| {
            fill.cloid.is_some() && crate::tx::client_id(r.client_order_index).map(|id| id.to_string()) == fill.cloid
        });
        Own {
            account,
            order: record.map_or_else(|| i64::try_from(fill.oid).unwrap_or(i64::MAX), |r| r.order_index),
            client: record.map_or(0, |r| r.client_order_index),
            tx_hash: record.and_then(|r| sent.get(&r.nonce).cloned()),
        }
    }
}

/// The record type of a fill (see the module docs).
fn kind(fill: &UserFill, detail: &MarketDetail) -> &'static str {
    if fill.liquidation.is_some() {
        "liquidation"
    } else if fill.adl.is_some() {
        "deleverage"
    } else if fill.oid == 0 && detail.status != "active" {
        "market-settlement"
    } else {
        "trade"
    }
}

/// The account on the other side of `account`'s fill: the liquidated account
/// (to the LLP or the book that took its position), the LLP (to the account
/// it took over), else the book's one maker.
fn counterparty(account: u64, fill: &UserFill, llp: u64) -> u64 {
    let Some(liquidation) = &fill.liquidation else {
        return BOOK_MAKER;
    };
    match liquidation.liquidated_user.parse::<u64>() {
        Ok(liquidated) if liquidated != account => liquidated,
        _ if liquidation.method == LiquidationMethod::Backstop => llp,
        _ => BOOK_MAKER,
    }
}

/// A fee as the venue states it: a rate in millionths of the fill's notional
/// (`None` when there is none).
fn fee_rate(fill: &UserFill) -> Option<i64> {
    let notional = fill.sz * fill.px;
    if fill.fee.is_zero() || notional.is_zero() {
        return None;
    }
    let rate = (fill.fee / notional * Decimal::from(1_000_000)).round();
    i64::try_from(rate).ok()
}

/// A position's sign: short, flat or long.
fn sign(size: Decimal) -> i8 {
    if size.is_zero() {
        0
    } else if size.is_sign_negative() {
        -1
    } else {
        1
    }
}

/// One fill as the venue's `Trade`, from `own`'s side, `other` across it.
fn trade(fill: &UserFill, detail: &MarketDetail, own: &Own, other: u64) -> Trade {
    let (sizes, prices) = (u32::from(detail.size_decimals), u32::from(detail.price_decimals));
    let ask = fill.side == "A";
    Trade {
        trade_id: fill.tid,
        trade_id_str: fill.tid.to_string(),
        tx_hash: own.tx_hash.clone().unwrap_or_else(|| format!("{:080x}", fill.tid)),
        kind: kind(fill, detail),
        market_id: detail.market_id,
        market_symbol: detail.symbol.clone(),
        market_kind: "perps",
        size: fixed(fill.sz, sizes),
        price: fixed(fill.px, prices),
        usd_amount: usdc(fill.sz * fill.px),
        sides: sides(ask, own, other),
        is_maker_ask: if fill.crossed { !ask } else { ask },
        block_height: fill.tid,
        timestamp: fill.time,
        figures: figures(fill, sizes),
        transaction_time: fill.time.saturating_mul(1000),
        ask_order_version: 0,
        bid_order_version: 0,
    }
}

/// The two sides: `own`'s order on the side it took, `other` across it.
fn sides(ask: bool, own: &Own, other: u64) -> TradeSides {
    let mine = (own.order, own.client, own.account);
    let theirs = (0, 0, other);
    let ((ask_id, ask_client, ask_account), (bid_id, bid_client, bid_account)) = if ask { (mine, theirs) } else { (theirs, mine) };
    TradeSides {
        ask_id,
        ask_id_str: ask_id.to_string(),
        bid_id,
        bid_id_str: bid_id.to_string(),
        ask_client_id: ask_client,
        ask_client_id_str: ask_client.to_string(),
        bid_client_id: bid_client,
        bid_client_id_str: bid_client.to_string(),
        ask_account_id: ask_account,
        bid_account_id: bid_account,
    }
}

/// The holder's figures, under its role (taker or maker) and its side.
fn figures(fill: &UserFill, sizes: u32) -> TradeFigures {
    let (ask, taker) = (fill.side == "A", fill.crossed);
    let before = fill.start_position;
    let after = if ask { before - fill.sz } else { before + fill.sz };
    let (position, changed) = (Some(fixed(before.abs(), sizes)), Some(sign(before) != sign(after)));
    let pnl = (!fill.closed_pnl.is_zero()).then(|| usdc(fill.closed_pnl));
    let mut figures = TradeFigures::default();
    if taker {
        (figures.taker_fee, figures.taker_position_size_before, figures.taker_position_sign_changed) = (fee_rate(fill), position, changed);
    } else {
        (figures.maker_fee, figures.maker_position_size_before, figures.maker_position_sign_changed) = (fee_rate(fill), position, changed);
    }
    if ask {
        figures.ask_account_pnl = pnl;
    } else {
        figures.bid_account_pnl = pnl;
    }
    figures
}

#[cfg(test)]
mod tests {
    use super::*;
    use diorama_market::engine::ledger::{FillAdl, FillLiquidation};

    /// A fill of the engine's ledger made by order `oid` (0: no order).
    fn fill(oid: u64) -> UserFill {
        let fill = serde_json::json!({
            "coin": "ETH", "px": "80", "sz": "1", "side": "B", "time": 1, "startPosition": "-2", "dir": "Close Short", "closedPnl": "20",
            "hash": "0x0", "oid": oid, "crossed": true, "fee": "0", "tid": 1, "feeToken": "USDC", "twapId": null,
        });
        serde_json::from_value(fill).unwrap()
    }

    /// D23. Law: a row's `type` is what the engine recorded, never a guess
    /// from what the fill lacks. A fill carrying the ADL event is a
    /// `deleverage`, on a live market or not; one carrying a liquidation is a
    /// `liquidation`; a close no order made on a market no longer active is a
    /// `market-settlement`; every other fill, an order's or not, is a `trade`.
    #[test]
    fn a_rows_type_is_the_engines_record_of_the_fill() {
        let active = crate::listing::tests::listing().markets[0].detail.clone();
        let mut delisted = active.clone();
        delisted.status = "inactive".into();
        let adl = FillAdl { underwater_user: "7".into(), mark_px: Decimal::from(80), position_after: -Decimal::ONE };
        let deleveraged = UserFill { adl: Some(adl), ..fill(0) };
        assert_eq!((kind(&deleveraged, &active), kind(&deleveraged, &delisted)), ("deleverage", "deleverage"));
        let liquidated = UserFill { liquidation: Some(FillLiquidation::new(AccountId::Index(7), Decimal::from(80), LiquidationMethod::Backstop)), ..fill(0) };
        assert_eq!(kind(&liquidated, &active), "liquidation");
        assert_eq!((kind(&fill(0), &delisted), kind(&fill(0), &active)), ("market-settlement", "trade"), "no ADL event: never a deleverage");
        assert_eq!((kind(&fill(9), &active), kind(&fill(9), &delisted)), ("trade", "trade"));
    }
}
