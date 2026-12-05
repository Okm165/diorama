//! The engine's account figures, venue-neutral: one collateral scope's
//! summary and one row per open position, computed at the served marks. A
//! venue's wire renders them in its own shapes (Hyperliquid's
//! `clearinghouseState`, Lighter's account positions); the engine reads the
//! same figures for its margin checks and its liquidation ladder.
use crate::mode::MarginMode;
use rust_decimal::Decimal;

/// One scope's (or its cross side's) totals. The identity
/// `account_value == total_raw_usd + Σ signed position value` holds by
/// construction.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Summary {
    pub account_value: Decimal,
    /// The total notional (Σ |size| × mark).
    pub total_ntl_pos: Decimal,
    /// The cash net of cost basis (balance − Σ size × entry).
    pub total_raw_usd: Decimal,
    pub total_margin_used: Decimal,
}

/// One open position at the served mark.
#[derive(Debug, Clone, PartialEq)]
pub struct PositionView {
    pub coin: String,
    /// Signed size (negative = short).
    pub szi: Decimal,
    pub entry_px: Decimal,
    pub mode: MarginMode,
    /// The position's leverage setting.
    pub leverage: u32,
    /// An isolated position's raw balance (`margin used − signed value`);
    /// `None` on a cross position.
    pub raw_usd: Option<Decimal>,
    /// The price at which the position's leg meets its maintenance
    /// requirement (`None`: a long its equity covers to zero).
    pub liquidation_px: Option<Decimal>,
    /// Cross: the initial margin held; isolated: the position's equity.
    pub margin_used: Decimal,
    /// The max leverage of the tier the notional sits in.
    pub max_leverage: u32,
    /// |size| × mark.
    pub position_value: Decimal,
    pub return_on_equity: Decimal,
    pub unrealized_pnl: Decimal,
    /// The funding the position settled, as balance deltas (received
    /// positive).
    pub funding: FundingTotals,
}

/// Cumulative funding as balance deltas (received positive).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct FundingTotals {
    pub all_time: Decimal,
    pub since_open: Decimal,
    pub since_change: Decimal,
}
