//! Lighter's REST shapes, as its API reference gives them
//! (<https://docs.lighter.xyz/api>; the OpenAPI document embedded in each
//! page): field names, types and the decimal-as-text convention. A shape
//! wider than one record keeps its fields in flattened groups; the JSON is
//! one flat object. Values the venue does not simulate (pools, RFQ,
//! integrators, binary options, triggers) are served empty, as an account
//! without them is served by Lighter.
use serde::Serialize;

/// `DetailedAccounts` (`GET /api/v1/account`).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct DetailedAccounts {
    pub code: i32,
    pub total: i64,
    pub accounts: Vec<DetailedAccount>,
}

/// `DetailedAccount`.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct DetailedAccount {
    #[serde(flatten)]
    pub identity: AccountIdentity,
    #[serde(flatten)]
    pub margin: AccountMargin,
    pub positions: Vec<AccountPosition>,
    pub assets: Vec<AccountAsset>,
    pub shares: Vec<serde_json::Value>,
    pub pending_unlocks: Vec<serde_json::Value>,
    pub approved_integrators: Vec<serde_json::Value>,
    pub can_rfq: bool,
    pub can_rfq_market_ids: Vec<String>,
    pub metadata: SubAccountMetadata,
    pub agent_enabled: bool,
    pub bo_positions: Vec<serde_json::Value>,
}

/// An account's identity and counters (shared by `DetailedAccount` and
/// `Account`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AccountIdentity {
    /// The nested legacy result code: 0 (docs).
    pub code: i32,
    pub account_type: u8,
    /// Classic = 0, Unified = 1.
    pub account_trading_mode: u8,
    pub index: u64,
    pub l1_address: String,
    pub cancel_all_time: i64,
    pub total_order_count: i64,
    pub total_isolated_order_count: i64,
    pub pending_order_count: i64,
    pub status: u8,
    pub account_index: u64,
    pub name: String,
    pub description: String,
    pub can_invite: bool,
    pub referral_points_percentage: String,
    pub created_at: i64,
    /// Unix microseconds (docs).
    pub transaction_time: i64,
}

/// An account's margin figures, as decimal text.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AccountMargin {
    pub available_balance: String,
    pub collateral: String,
    pub total_asset_value: String,
    pub cross_asset_value: String,
    pub cross_initial_margin_requirement: String,
    pub cross_maintenance_margin_requirement: String,
}

/// `AccountPosition`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AccountPosition {
    pub market_id: u16,
    pub symbol: String,
    /// Percent (`"4.00"`: 25x), measured live.
    pub initial_margin_fraction: String,
    pub open_order_count: i64,
    pub pending_order_count: i64,
    pub position_tied_order_count: i64,
    /// 1 long, −1 short.
    pub sign: i32,
    /// The unsigned size.
    pub position: String,
    pub avg_entry_price: String,
    pub position_value: String,
    pub unrealized_pnl: String,
    pub realized_pnl: String,
    pub liquidation_price: String,
    pub total_funding_paid_out: String,
    /// 0 cross, 1 isolated.
    pub margin_mode: i32,
    pub allocated_margin: String,
    pub margin_set_flag: i32,
}

/// `AccountAsset`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AccountAsset {
    pub symbol: String,
    pub asset_id: u16,
    pub balance: String,
    pub locked_balance: String,
    pub margin_balance: String,
    /// `enabled` or `disabled`.
    pub margin_mode: String,
    pub multiplier: String,
}

/// `SubAccountMetadata`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SubAccountMetadata {
    pub color: String,
}

/// `SubAccounts` (`GET /api/v1/accountsByL1Address`).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SubAccounts {
    pub code: i32,
    pub l1_address: String,
    pub sub_accounts: Vec<Account>,
}

/// `Account`: the identity and the three balance figures.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Account {
    #[serde(flatten)]
    pub identity: AccountIdentity,
    pub available_balance: String,
    pub collateral: String,
}

/// `Orders` (`accountActiveOrders`, `accountOrders`).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Orders {
    pub code: i32,
    pub orders: Vec<Order>,
}

/// `Order`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Order {
    #[serde(flatten)]
    pub what: OrderWhat,
    #[serde(flatten)]
    pub state: OrderState,
    /// `perps` (these wire values differ from `market_type`, docs).
    pub market_kind: String,
}

/// An order's identity and terms.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct OrderWhat {
    pub order_index: i64,
    pub client_order_index: i64,
    pub order_id: String,
    pub client_order_id: String,
    pub market_index: u16,
    pub owner_account_index: u64,
    pub initial_base_amount: String,
    pub price: String,
    pub nonce: i64,
    pub remaining_base_amount: String,
    pub is_ask: bool,
    /// The remaining size in the market's integer units.
    pub base_size: i64,
    /// The price in the market's integer units.
    pub base_price: i64,
    pub filled_base_amount: String,
    pub filled_quote_amount: String,
    /// `buy` or `sell`.
    pub side: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub time_in_force: String,
    pub reduce_only: bool,
    pub trigger_price: String,
}

/// An order's state and the fields of what the venue does not simulate.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct OrderState {
    pub order_expiry: i64,
    pub status: String,
    pub trigger_status: String,
    pub trigger_time: i64,
    pub parent_order_index: i64,
    pub parent_order_id: String,
    pub to_trigger_order_id_0: String,
    pub to_trigger_order_id_1: String,
    pub to_cancel_order_id_0: String,
    pub block_height: i64,
    /// Unix seconds (docs).
    pub timestamp: i64,
    pub created_at: i64,
    pub updated_at: i64,
    /// Unix microseconds (docs).
    pub transaction_time: i64,
    pub integrator_fee_collector_index: String,
    pub integrator_maker_fee: String,
    pub integrator_taker_fee: String,
    pub order_flags: i64,
    pub order_version: i64,
    pub market_symbol: String,
}

/// `PositionFundings` (`GET /api/v1/positionFunding`): an account's funding
/// payments, newest first. `next_cursor` only on a full page: a short last
/// page carries none (measured on mainnet, 2026-12-09).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PositionFundings {
    pub code: i32,
    pub position_fundings: Vec<PositionFunding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// `PositionFunding`: one payment; `timestamp` in seconds, `change` what the
/// account received (a long at a positive rate shows a negative change).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PositionFunding {
    pub timestamp: u64,
    pub market_id: u16,
    pub funding_id: u64,
    pub change: String,
    pub rate: String,
    pub position_size: String,
    pub position_side: &'static str,
    pub discount: String,
}

/// `OrderFills` (`GET /api/v1/accountOrderFills`).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct OrderFills {
    pub code: i32,
    pub market_id: u16,
    pub fills: Vec<OrderFill>,
}

/// `OrderFill`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct OrderFill {
    pub market_id: u16,
    pub timestamp: i64,
    pub is_ask: bool,
    pub base_amount: String,
    pub quote_amount: String,
    /// `order`, `deleverage` or `market-settlement`.
    #[serde(rename = "type")]
    pub kind: String,
    pub order_id: String,
    pub trade_id: String,
}

/// `Trades` (`GET /api/v1/trades`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Trades {
    pub code: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    pub trades: Vec<Trade>,
}

/// `Trade`: one fill of the exchange, its two sides named (`ask_*`, `bid_*`)
/// and its taker's and maker's figures. A zero or empty field is omitted, as
/// the venue documents ("Fields with zero or empty values may be omitted").
/// The sides and the figures are their own parts, flattened into the one
/// object the venue sends.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Trade {
    pub trade_id: u64,
    pub trade_id_str: String,
    pub tx_hash: String,
    /// `trade`, `liquidation`, `deleverage` or `market-settlement`.
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub market_id: u16,
    pub market_symbol: String,
    /// `perps` (the wire's value, not `OrderBook.market_type`'s).
    pub market_kind: &'static str,
    pub size: String,
    pub price: String,
    pub usd_amount: String,
    #[serde(flatten)]
    pub sides: TradeSides,
    pub is_maker_ask: bool,
    pub block_height: u64,
    /// Milliseconds.
    pub timestamp: u64,
    #[serde(flatten)]
    pub figures: TradeFigures,
    /// Microseconds.
    pub transaction_time: u64,
    pub ask_order_version: u64,
    pub bid_order_version: u64,
}

/// A trade's two sides: each one's order index, client index and account.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TradeSides {
    pub ask_id: i64,
    pub ask_id_str: String,
    pub bid_id: i64,
    pub bid_id_str: String,
    pub ask_client_id: i64,
    pub ask_client_id_str: String,
    pub bid_client_id: i64,
    pub bid_client_id_str: String,
    pub ask_account_id: u64,
    pub bid_account_id: u64,
}

/// A trade's figures by role: fee rates (millionths), the position before
/// and whether it changed sign, and the realized PnL by side; each omitted
/// when zero or unknown.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct TradeFigures {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taker_fee: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taker_position_size_before: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taker_position_sign_changed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maker_fee: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maker_position_size_before: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maker_position_sign_changed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_account_pnl: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bid_account_pnl: Option<String>,
}

/// `EnrichedTx` (`GET /api/v1/tx`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct EnrichedTx {
    pub code: i32,
    pub hash: String,
    #[serde(rename = "type")]
    pub tx_type: u8,
    pub info: String,
    pub event_info: String,
    /// 0 failed, 1 pending, 2 executed, 3 pending (final state).
    pub status: i64,
    pub transaction_index: i64,
    pub l1_address: String,
    pub account_index: u64,
    pub nonce: i64,
    pub expire_at: i64,
    pub block_height: i64,
    pub queued_at: i64,
    pub executed_at: i64,
    pub sequence_index: i64,
    pub parent_hash: String,
    pub api_key_index: u8,
    /// Unix microseconds (docs).
    pub transaction_time: i64,
    pub committed_at: i64,
    pub verified_at: i64,
}

/// `NextNonce`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct NextNonce {
    pub code: i32,
    pub nonce: i64,
}

/// `AccountLimits` (lighter-python `models/account_limits.py`): every field
/// its model requires. The fee ticks are millionths of a fill's notional
/// (`feeTiers`: 100 ticks are one basis point).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AccountLimits {
    pub code: i32,
    pub max_llp_percentage: i64,
    pub user_tier: String,
    pub can_create_public_pool: bool,
    pub max_llp_amount: String,
    pub current_maker_fee_tick: i64,
    pub current_taker_fee_tick: i64,
    pub effective_lit_stakes: String,
    pub leased_lit: String,
    pub user_tier_name: String,
    pub bo_user_tier_name: String,
    pub bo_fee_rate: i64,
}

/// `RespApiKeys`.
#[derive(Debug, Clone, Serialize)]
pub struct ApiKeys {
    pub code: i32,
    pub api_keys: Vec<ApiKeyRow>,
}

/// One API key registered at an account, as `apikeys` serves it.
#[derive(Debug, Clone, Serialize)]
pub struct ApiKeyRow {
    pub account_index: u64,
    pub api_key_index: u8,
    pub nonce: i64,
    pub key_type: u8,
    /// The 33-byte compressed key, hex without `0x`.
    pub public_key: String,
}

/// `RespSendTx`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RespSendTx {
    pub code: i32,
    pub tx_hash: String,
    pub predicted_execution_time_ms: i64,
}

/// `OrderBookOrders` (`GET /api/v1/orderBookOrders`).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct OrderBookOrders {
    pub code: i32,
    pub total_asks: i64,
    pub asks: Vec<SimpleOrder>,
    pub total_bids: i64,
    pub bids: Vec<SimpleOrder>,
}

/// `SimpleOrder`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SimpleOrder {
    pub order_index: i64,
    pub order_id: String,
    pub owner_account_index: i64,
    pub initial_base_amount: String,
    pub remaining_base_amount: String,
    pub price: String,
    pub order_expiry: i64,
    pub transaction_time: i64,
}

/// `RespWithdrawalDelay`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RespWithdrawalDelay {
    pub seconds: i64,
}

/// `DepositHistory` (`GET /api/v1/deposit/history`): the account's deposits,
/// newest first; `cursor` the next page's, empty after the last.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DepositHistory {
    pub code: i32,
    pub deposits: Vec<DepositHistoryItem>,
    pub cursor: String,
}

/// `DepositHistoryItem`: `timestamp` in Unix seconds (the docs' example,
/// 1640995200), `amount` the asset's decimal text.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DepositHistoryItem {
    pub id: String,
    pub amount: String,
    pub timestamp: i64,
    pub status: String,
    pub l1_tx_hash: String,
    pub asset_id: i16,
}

/// `WithdrawHistory` (`GET /api/v1/withdraw/history`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WithdrawHistory {
    pub code: i32,
    pub withdraws: Vec<WithdrawHistoryItem>,
    pub cursor: String,
}

/// `WithdrawHistoryItem`: a secure withdrawal is `pending` until it is
/// claimable on L1, then `claimable` (docs: `completed` is a fast
/// withdrawal's); `l2_tx_hash` the transaction that requested it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WithdrawHistoryItem {
    pub id: String,
    pub amount: String,
    pub timestamp: i64,
    pub status: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub l1_tx_hash: String,
    pub l2_tx_hash: String,
    pub l1_claim_tx_hash: String,
    pub l1_claim_amount: String,
    pub asset_id: i16,
}

/// `ApiToken`: one read-only token (`ro:{account}:{single|all}:{expiry}:{hex}`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ApiToken {
    pub token_id: i64,
    pub api_token: String,
    pub name: String,
    pub account_index: i64,
    /// Unix seconds.
    pub expiry: i64,
    pub sub_account_access: bool,
    pub revoked: bool,
    pub scopes: String,
}

/// `RespGetApiTokens` (`GET /api/v1/tokens`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RespGetApiTokens {
    pub code: i32,
    pub api_tokens: Vec<ApiToken>,
}

/// `RespPostApiToken` (`POST /api/v1/tokens/create`): the result code with the
/// token created.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RespPostApiToken {
    pub code: i32,
    #[serde(flatten)]
    pub token: ApiToken,
}

/// `RespRevokeApiToken` (`POST /api/v1/tokens/revoke`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RespRevokeApiToken {
    pub code: i32,
    pub token_id: i64,
    pub revoked: bool,
}
