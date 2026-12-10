//! The engine's accounts, orders, fills and transactions in Lighter's shapes
//! ([`crate::wire`]). The margin figures are Lighter's (docs, Liquidations &
//! LLP; checked against a live account on 2026-12-05):
//! `total_asset_value = collateral + Σ unrealized pnl`, the initial and
//! maintenance requirements `Σ position_value × fraction` at the mark (the
//! initial fraction the position's leverage setting, `1 / leverage`), and
//! `available_balance = cross_asset_value − initial requirement`, never below
//! zero. Decimal text carries Lighter's precision: USDC figures six places,
//! sizes and prices the market's decimals.
use crate::error::Result;
use crate::listing::{Listing, MarketDetail};
use crate::state::{AccountRow, OrderRecord, TxRecord};
use crate::venue::Venue;
use crate::wire::{
    AccountAsset, AccountIdentity, AccountMargin, AccountPosition, DetailedAccount, EnrichedTx, Order, OrderFill,
    OrderState, OrderWhat, PositionFunding, SubAccountMetadata,
};
use diorama_market::engine::account::{self, Account, AccountView};
use diorama_market::engine::ledger::{UserFill, UserFunding};
use diorama_market::engine::order::{RestingOrder, TerminalStatus};
use diorama_market::id::AccountId;
use diorama_market::mode::MarginMode;
use diorama_market::view::PositionView;
use rust_decimal::Decimal;

/// USDC's served precision.
const USDC_PLACES: u32 = 6;

/// One account's figures in Lighter's terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Figures {
    pub collateral: Decimal,
    pub total_asset_value: Decimal,
    pub cross_asset_value: Decimal,
    pub initial: Decimal,
    pub maintenance: Decimal,
    pub available: Decimal,
}

/// Decimal text at `places`.
pub(crate) fn fixed(value: Decimal, places: u32) -> String {
    format!("{:.*}", places as usize, value.round_dp(places))
}

pub(crate) fn usdc(value: Decimal) -> String {
    fixed(value, USDC_PLACES)
}

impl Venue {
    /// The account's view and its figures (see the module docs). The margin
    /// requirement is the view's own cross figure, at the mark: the served and
    /// admission figures share one source ([`account::view`]).
    pub fn figures(&self, account: &Account) -> Result<(AccountView, Figures)> {
        let view = account::view(account, &*self.market, self.sim.rules(), "")?;
        let initial = account::initial_requirement(&view);
        let figures = Figures {
            collateral: account.perp_balance(""),
            total_asset_value: view.perp_account_value,
            cross_asset_value: view.perp_cross_value,
            initial,
            maintenance: view.cross_maintenance_margin_used,
            available: (view.perp_cross_value - initial).max(Decimal::ZERO),
        };
        Ok((view, figures))
    }

    /// `DetailedAccount` of `index`.
    pub fn detailed_account(&self, index: u64, row: AccountRow) -> Result<DetailedAccount> {
        let account = self.sim.account(AccountId::Index(index))?.unwrap_or_default();
        let (view, figures) = self.figures(&account)?;
        let listing = self.market.listing().unwrap_or_default();
        let resting = self.sim.resting_orders(Some(AccountId::Index(index)))?;
        let fills = self.sim.user_fills(AccountId::Index(index)).unwrap_or_default();
        let positions = view
            .asset_positions
            .iter()
            .filter_map(|p| position(p, &listing, &resting, &fills))
            .collect();
        Ok(DetailedAccount {
            identity: identity(index, row, resting.len()),
            margin: margin(&figures),
            positions,
            assets: vec![classic_usdc()],
            shares: Vec::new(),
            pending_unlocks: Vec::new(),
            approved_integrators: Vec::new(),
            can_rfq: false,
            can_rfq_market_ids: Vec::new(),
            metadata: SubAccountMetadata { color: String::new() },
            agent_enabled: false,
            bo_positions: Vec::new(),
        })
    }
}

/// The identity and counters of an account (a classic master account: type
/// 0, trading mode 0, status 1 as the live accounts serve).
#[must_use]
pub fn identity(index: u64, row: AccountRow, pending: usize) -> AccountIdentity {
    let orders = i64::try_from(pending).unwrap_or(i64::MAX);
    AccountIdentity {
        code: 0,
        account_type: 0,
        account_trading_mode: 0,
        index,
        l1_address: row.l1_address.to_checksum(None),
        cancel_all_time: 0,
        total_order_count: orders,
        total_isolated_order_count: 0,
        pending_order_count: 0,
        status: 1,
        account_index: index,
        name: String::new(),
        description: String::new(),
        can_invite: true,
        referral_points_percentage: String::new(),
        created_at: i64::try_from(row.created_at / 1000).unwrap_or(0),
        transaction_time: micros(crate::now_ms()),
    }
}

/// The margin figures as text.
#[must_use]
pub fn margin(figures: &Figures) -> AccountMargin {
    AccountMargin {
        available_balance: usdc(figures.available),
        collateral: usdc(figures.collateral),
        total_asset_value: usdc(figures.total_asset_value),
        cross_asset_value: usdc(figures.cross_asset_value),
        cross_initial_margin_requirement: usdc(figures.initial),
        cross_maintenance_margin_requirement: usdc(figures.maintenance),
    }
}

/// A classic account's USDC asset row: its collateral is the perps
/// `collateral`, and its spot USDC row reads zero, margin disabled (measured
/// on live classic accounts).
fn classic_usdc() -> AccountAsset {
    AccountAsset {
        symbol: "USDC".into(),
        asset_id: 3,
        balance: usdc(Decimal::ZERO),
        locked_balance: usdc(Decimal::ZERO),
        margin_balance: usdc(Decimal::ZERO),
        margin_mode: "disabled".into(),
        multiplier: "1.000000000000000000".into(),
    }
}

/// One position row (`None`: a market the listing no longer carries).
/// `realized_pnl` sums the fills' realized pnl in the market and
/// `total_funding_paid_out` is the funding paid since the position opened
/// (positive: paid); Lighter's docs define neither field further.
fn position(p: &PositionView, listing: &Listing, resting: &[RestingOrder], fills: &[UserFill]) -> Option<AccountPosition> {
    let detail = &listing.by_symbol(&p.coin)?.detail;
    let realized: Decimal = fills.iter().filter(|f| f.coin == p.coin).map(|f| f.closed_pnl).sum();
    let open = resting.iter().filter(|r| r.coin == p.coin).count();
    let isolated = p.mode == MarginMode::Isolated;
    Some(AccountPosition {
        market_id: detail.market_id,
        symbol: p.coin.clone(),
        initial_margin_fraction: fixed(Decimal::ONE_HUNDRED / Decimal::from(p.leverage.max(1)), 2),
        open_order_count: i64::try_from(open).unwrap_or(i64::MAX),
        pending_order_count: 0,
        position_tied_order_count: 0,
        sign: if p.szi < Decimal::ZERO { -1 } else { 1 },
        position: fixed(p.szi.abs(), u32::from(detail.size_decimals)),
        avg_entry_price: fixed(p.entry_px, u32::from(detail.price_decimals)),
        position_value: usdc(p.position_value),
        unrealized_pnl: usdc(p.unrealized_pnl),
        realized_pnl: usdc(realized),
        liquidation_price: p.liquidation_px.map_or_else(|| "0".to_string(), |px| px.to_string()),
        total_funding_paid_out: usdc(-p.funding.since_open),
        margin_mode: i32::from(isolated),
        allocated_margin: usdc(if isolated { p.margin_used } else { Decimal::ZERO }),
        margin_set_flag: 1,
    })
}

/// Milliseconds as microseconds.
fn micros(ms: u64) -> i64 {
    i64::try_from(ms.saturating_mul(1000)).unwrap_or(i64::MAX)
}

fn seconds(ms: u64) -> i64 {
    i64::try_from(ms / 1000).unwrap_or(i64::MAX)
}

/// An order's live state: the record's own, or — while the engine holds it,
/// or once the engine has ended it — the engine's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Live {
    pub status: String,
    pub remaining: Decimal,
    pub filled_base: Decimal,
    pub filled_quote: Decimal,
}

impl Live {
    /// The record's own state (an order that never rested).
    #[must_use]
    pub fn of_record(record: &OrderRecord) -> Self {
        Self {
            status: record.status.clone(),
            remaining: Decimal::ZERO,
            filled_base: record.filled_base,
            filled_quote: record.filled_quote,
        }
    }

    /// A resting order's state.
    #[must_use]
    pub fn resting(order: &RestingOrder) -> Self {
        Self {
            status: "open".into(),
            remaining: order.sz,
            filled_base: order.filled_sz,
            filled_quote: order.filled_ntl,
        }
    }

    /// An ended order's state, in Lighter's status names.
    #[must_use]
    pub fn ended(status: TerminalStatus, filled: Decimal, avg_px: Decimal) -> Self {
        let status = match status {
            TerminalStatus::Filled => "filled",
            TerminalStatus::Canceled | TerminalStatus::Triggered => "canceled",
            TerminalStatus::MarginCanceled => "canceled-margin-not-allowed",
            // Lighter's adapter keeps its refusals in its own order records
            // and never records one here; were it to, its name is the one a
            // refused transaction gets.
            TerminalStatus::Rejected(refusal) => crate::tx::refusal_status(Some(refusal)),
        };
        Self {
            status: status.into(),
            remaining: Decimal::ZERO,
            filled_base: filled,
            filled_quote: filled * avg_px,
        }
    }
}

/// One order in Lighter's shape.
#[must_use]
pub fn order(record: &OrderRecord, live: &Live, detail: &MarketDetail, owner: u64) -> Order {
    let sizes = u32::from(detail.size_decimals);
    let prices = u32::from(detail.price_decimals);
    let integer = |value: Decimal, scale: Decimal| {
        i64::try_from((value * scale).trunc().mantissa()).unwrap_or(i64::MAX)
    };
    Order {
        what: OrderWhat {
            order_index: record.order_index,
            client_order_index: record.client_order_index,
            order_id: record.order_index.to_string(),
            client_order_id: record.client_order_index.to_string(),
            market_index: record.market_id,
            owner_account_index: owner,
            initial_base_amount: fixed(record.initial_base, sizes),
            price: fixed(record.price, prices),
            nonce: record.nonce,
            remaining_base_amount: fixed(live.remaining, sizes),
            is_ask: record.is_ask,
            base_size: integer(live.remaining, detail.size_scale()),
            base_price: integer(record.price, detail.price_scale()),
            filled_base_amount: fixed(live.filled_base, sizes),
            filled_quote_amount: usdc(live.filled_quote),
            side: if record.is_ask { "sell" } else { "buy" }.into(),
            kind: if record.kind == 1 { "market" } else { "limit" }.into(),
            time_in_force: time_in_force(record.time_in_force).into(),
            reduce_only: record.reduce_only,
            trigger_price: fixed(Decimal::ZERO, prices),
        },
        state: order_state(record, live),
        market_kind: "perps".into(),
    }
}

fn time_in_force(value: u8) -> &'static str {
    match value {
        0 => "immediate-or-cancel",
        1 => "good-till-time",
        2 => "post-only",
        _ => "Unknown",
    }
}

/// The order's state fields (no trigger, no parent, no integrator).
fn order_state(record: &OrderRecord, live: &Live) -> OrderState {
    OrderState {
        order_expiry: record.order_expiry,
        status: live.status.clone(),
        trigger_status: "na".into(),
        trigger_time: 0,
        parent_order_index: 0,
        parent_order_id: "0".into(),
        to_trigger_order_id_0: "0".into(),
        to_trigger_order_id_1: "0".into(),
        to_cancel_order_id_0: "0".into(),
        block_height: 0,
        timestamp: seconds(record.updated_at),
        created_at: seconds(record.created_at),
        updated_at: seconds(record.updated_at),
        transaction_time: micros(record.updated_at),
        integrator_fee_collector_index: "0".into(),
        integrator_maker_fee: "0".into(),
        integrator_taker_fee: "0".into(),
        order_flags: 0,
        order_version: 0,
        market_symbol: record.symbol.clone(),
    }
}

/// One fill in Lighter's shape: a fill with no order of its own (the ADL's
/// pairwise closes and the LLP's takeovers) is a `deleverage`; the order's
/// index is the record's whose engine order it was, else the engine's id.
#[must_use]
pub fn fill(f: &UserFill, detail: &MarketDetail, records: &[OrderRecord]) -> OrderFill {
    let order_id = records
        .iter()
        .find(|r| r.client_order_index > 0 && f.cloid == client_hex(r.client_order_index))
        .map_or_else(|| f.oid.to_string(), |r| r.order_index.to_string());
    let kind = if f.oid == 0 { "deleverage" } else { "order" };
    OrderFill {
        market_id: detail.market_id,
        timestamp: i64::try_from(f.time).unwrap_or(i64::MAX),
        is_ask: f.side == "A",
        base_amount: fixed(f.sz, u32::from(detail.size_decimals)),
        quote_amount: usdc(f.sz * f.px),
        kind: kind.into(),
        order_id,
        trade_id: f.tid.to_string(),
    }
}

/// A funding rate's served precision (mainnet's `rate`, e.g. `0.000012`).
const RATE_PLACES: u32 = 6;

/// One funding payment of the engine's ledger in Lighter's `PositionFunding`
/// shape. Its id is the payment's own (its boundary and market: one payment
/// per market a boundary), so it stays the same while the ledger holds the
/// payment, and its order is mainnet's: newest boundary first, then the
/// market's id, descending.
pub fn position_funding(f: &UserFunding, detail: &MarketDetail) -> PositionFunding {
    PositionFunding {
        timestamp: f.time / 1000,
        market_id: detail.market_id,
        funding_id: (f.time / 1000).saturating_mul(1 << 16) + u64::from(detail.market_id),
        change: usdc(f.usdc),
        rate: fixed(f.funding_rate, RATE_PLACES),
        position_size: fixed(f.szi.abs(), u32::from(detail.size_decimals)),
        position_side: if f.szi.is_sign_negative() { "short" } else { "long" },
        discount: usdc(Decimal::ZERO),
    }
}

/// The engine's text of a client order index's client id.
fn client_hex(client_order_index: i64) -> Option<String> {
    crate::tx::client_id(client_order_index).map(|id| id.to_string())
}

/// One executed transaction in Lighter's shape. The sequence index is its
/// block and its position; it is committed when it executes and verified
/// once `delay_ms` (the venue's withdrawal delay: its L1 batch) has passed.
#[must_use]
pub fn tx(record: &TxRecord, delay_ms: u64) -> EnrichedTx {
    let at = i64::try_from(record.at_ms).unwrap_or(i64::MAX);
    let verified = record.at_ms.saturating_add(delay_ms);
    let sequence = i64::try_from(record.sequence_index).unwrap_or(i64::MAX);
    EnrichedTx {
        code: 200,
        hash: record.hash.clone(),
        tx_type: record.tx_type,
        info: record.info.clone(),
        event_info: record.event_info.clone(),
        status: i64::from(record.status),
        transaction_index: sequence,
        l1_address: record.l1_address.to_checksum(None),
        account_index: record.account_index,
        nonce: record.nonce,
        expire_at: record.expire_at,
        block_height: sequence,
        queued_at: at,
        executed_at: at,
        sequence_index: sequence,
        parent_hash: String::new(),
        api_key_index: record.api_key_index,
        transaction_time: micros(record.at_ms),
        committed_at: at,
        verified_at: if crate::now_ms() >= verified { i64::try_from(verified).unwrap_or(i64::MAX) } else { 0 },
    }
}
