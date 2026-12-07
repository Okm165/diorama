//! The engine's counters in the venue's `/metrics` format: the series the
//! venue renders beside the feed's and the bridge's.
use diorama_devnet::metrics::{push_counter, push_gauge};
pub(crate) use diorama_market::engine::metrics::SimMetrics;
use std::sync::atomic::Ordering;

/// The engine's counters in the venue's `/metrics` format (beside the
/// feed's and the bridge's).
pub(crate) trait RenderMetrics {
    fn render(&self) -> String;
}

impl RenderMetrics for SimMetrics {
    fn render(&self) -> String {
        let mut out = String::with_capacity(512);
        render_liquidations(self, &mut out);
        render_activity(self, &mut out);
        out
    }
}

/// The account registry and the liquidation waterfall.
fn render_liquidations(m: &SimMetrics, out: &mut String) {
    push_gauge(
        out,
        "venue_sim_accounts",
        "simulated (touched) accounts",
        &[],
        m.accounts.load(Ordering::Relaxed),
    );
    push_gauge(
        out,
        "venue_sim_epoch",
        "scenario epoch (reset bumps it)",
        &[],
        m.epoch.load(Ordering::Relaxed),
    );
    push_counter(
        out,
        "venue_sim_liquidations_total",
        "liquidations executed by the sim",
        &[],
        m.liquidations_total.load(Ordering::Relaxed),
    );
    push_counter(
        out,
        "venue_sim_partial_liquidations_total",
        "waterfall step 1: partial (20%) book liquidations",
        &[],
        m.partial_liquidations_total.load(Ordering::Relaxed),
    );
    push_counter(
        out,
        "venue_sim_backstop_liquidations_total",
        "waterfall step 2: backstop (the vault took the position)",
        &[],
        m.backstop_liquidations_total.load(Ordering::Relaxed),
    );
    push_counter(
        out,
        "venue_sim_adl_closes_total",
        "waterfall step 3: ADL closes at the previous mark",
        &[],
        m.adl_closes_total.load(Ordering::Relaxed),
    );
}

/// The account-plane activity counters.
fn render_activity(m: &SimMetrics, out: &mut String) {
    push_counter(
        out,
        "venue_sim_funding_payments_total",
        "funding payments applied",
        &[],
        m.funding_payments_total.load(Ordering::Relaxed),
    );
    push_counter(
        out,
        "venue_sim_identity_violations_total",
        "served states that failed the identity re-check (must stay 0)",
        &[],
        m.identity_violations.load(Ordering::Relaxed),
    );
    push_counter(
        out,
        "venue_sim_advances_total",
        "scenario advance() steps",
        &[],
        m.advances_total.load(Ordering::Relaxed),
    );
    push_counter(
        out,
        "venue_sim_orders_filled_total",
        "orders filled against the real book (the impact lane)",
        &[],
        m.orders_filled_total.load(Ordering::Relaxed),
    );
    push_counter(
        out,
        "venue_sim_fees_charged_total",
        "fills that charged a fee (taker and maker sides)",
        &[],
        m.fees_charged_total.load(Ordering::Relaxed),
    );
    push_counter(
        out,
        "venue_sim_triggers_armed_total",
        "trigger orders armed (tp/sl)",
        &[],
        m.triggers_armed_total.load(Ordering::Relaxed),
    );
}
