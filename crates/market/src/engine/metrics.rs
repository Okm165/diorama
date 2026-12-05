//! The engine's counters (the adapter renders them in its metrics format).
use std::sync::atomic::AtomicU64;

/// The sim's metrics (rendered beside the feed's).
#[derive(Default)]
pub struct SimMetrics {
    /// Registered (touched) accounts.
    pub accounts: AtomicU64,
    /// The scenario epoch.
    pub epoch: AtomicU64,
    /// Liquidations the waterfall executed (every step; the partial, the
    /// backstop and the ADL counters below carry the individual paths).
    pub liquidations_total: AtomicU64,
    /// Funding payments applied (per position, per accrual).
    pub funding_payments_total: AtomicU64,
    /// Served states that failed the identity re-check (the consumer's own
    /// gate): any nonzero value is a construction regression to page on.
    pub identity_violations: AtomicU64,
    /// The scenario's explicit `advance` steps (the 1 Hz tick is the
    /// automaton; its work shows in the funding/liquidation counters).
    pub advances_total: AtomicU64,
    /// Orders the matching lane filled (the impact lane's liveness).
    pub orders_filled_total: AtomicU64,
    /// Trigger orders armed / fired by the tick.
    pub triggers_armed_total: AtomicU64,
    pub triggers_fired_total: AtomicU64,
    /// Fills that charged a fee (the fee lane's liveness).
    pub fees_charged_total: AtomicU64,
    /// The waterfall's steps: partial book closes, full book closes, backstop
    /// takeovers and ADL closes.
    pub partial_liquidations_total: AtomicU64,
    pub backstop_liquidations_total: AtomicU64,
    pub adl_closes_total: AtomicU64,
}
