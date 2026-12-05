//! The funding lane (the docs' interval): one whole hourly payment per hour
//! boundary crossed, oracle-priced, all-or-nothing per account. The trade
//! path settles the pre-fill size first (order.rs); the automaton sweeps
//! every account (tick.rs).
use super::account::{add, credit_ledger, mul, Account};
use super::ledger::{record_funding, UserFunding};
use crate::Result;
use crate::scope::scope_of;
use crate::plane::Prices;
use crate::market::Market;

/// One hour in milliseconds: the funding interval (the docs: "funding is
/// paid every hour").
const HOUR_MS: u64 = 3_600_000;

/// Accrue funding from the account's stamp to `to_ms` at the live rates:
/// the docs' interval is hourly and all-or-nothing ("the funding rate is
/// added or subtracted from the balance of contract holders at the funding
/// interval") — one whole hourly payment (`position_size · oracle_price ·
/// funding_rate`, oracle-priced) per hour boundary crossed since the last
/// accrual, nothing for a read inside the hour.
///
/// A stamp of 0 means "never accrued": the first call establishes the
/// baseline (an account must not inherit funding from the epoch's beginning).
/// All-or-nothing per account: if any position's coin has no live context,
/// the stamp stays where it is — a partially accrued account would silently
/// lose the skipped positions' funding forever. Fills accrue the pre-fill
/// size before they change positions (the trade-time settlement), so a
/// position's boundaries settle before its size moves; the rate served at
/// the accrual prices every boundary crossed since the last one (the sim
/// keeps no per-boundary rate history — the gaps table names it).
/// Funding is per dex (the venue keeps one clearinghouse per (user, dex)):
/// each dex has its own stamp, its payments land in its own ledger, and the
/// all-or-nothing deferral is scoped to the dex, so one unpriced coin holds
/// back only its own dex's accrual.
pub fn accrue_funding(
    account: &mut Account,
    feed: &dyn Market,
    to_ms: u64,
) -> Result<usize> {
    let mut moved = 0;
    for dex in account.dexs_with_activity() {
        moved += accrue_dex(account, feed, &dex, to_ms)?;
    }
    Ok(moved)
}

/// Whether every position of `dex` has a live price and funding rate (the
/// all-or-nothing gate of its accrual).
fn dex_is_priced(account: &Account, feed: &dyn Market, dex: &str) -> bool {
    account
        .positions
        .keys()
        .filter(|coin| scope_of(coin) == dex)
        .all(|coin| feed.required_prices(coin).is_some() && feed.funding(coin, feed.now_ms()).is_some())
}

/// One dex's accrual (see [`accrue_funding`]): the number of payments moved.
#[allow(clippy::too_many_lines)] // one dex's accrual: the boundary walk, the per-coin rate, the ledger post
fn accrue_dex(account: &mut Account, feed: &dyn Market, dex: &str, to_ms: u64) -> Result<usize> {
    let from = account.funded_at_ms(dex);
    if from == 0 {
        account.ledger_mut(dex).funded_at_ms = to_ms;
        return Ok(0);
    }
    if to_ms <= from {
        return Ok(0);
    }
    // The boundaries strictly after the stamp, through `to_ms`: the stamp sits
    // just after the last settled boundary, so a normal tick crosses exactly
    // one. Each boundary is priced with the rate the venue published **before**
    // it (`feed.funding_before`) — the charge for hour T is the rate in force
    // at T, not the prediction the venue publishes at T+1 s. A boundary with no
    // captured pre-boundary sample (a boot, a gap) falls back to the current
    // rate, which is what the lane served before the history existed.
    let first = from / HOUR_MS + 1;
    let last = to_ms / HOUR_MS;
    if last < first {
        account.ledger_mut(dex).funded_at_ms = to_ms;
        return Ok(0);
    }
    if !dex_is_priced(account, feed, dex) {
        return Ok(0);
    }
    let mut moved = 0;
    for (coin, p) in account.positions.iter_mut() {
        if scope_of(coin) != dex {
            continue;
        }
        let Some(Prices { oracle, .. }) = feed.required_prices(coin) else {
            continue;
        };
        let Some(current) = feed.funding(coin, feed.now_ms()) else {
            continue;
        };
        for boundary in first..=last {
            let boundary_ms = boundary * HOUR_MS;
            // The rate the venue published before the boundary, or — named, not
            // silent — the current one when this process has no pre-boundary
            // sample (a boot, a gap; the served ledger's rate is then the
            // approximation). Funding is money: every charge is logged with the
            // rate, its source, the oracle it was priced at and the payment, so a
            // reconciliation against the real venue's `fundingHistory` reads from
            // the mirror's own log rather than a re-derivation.
            let (rate, source) = match feed.funding_at(coin, boundary_ms) {
                Some(rate) => (rate, "boundary_value"),
                None => (current, "current_fallback"),
            };
            let payment = mul(
                mul(-p.szi, oracle, "funding notional")?,
                rate,
                "funding payment",
            )?;
            tracing::info!(
                coin = %coin,
                boundary_ms,
                rate = %rate,
                rate_source = source,
                oracle = %oracle,
                szi = %p.szi,
                payment = %payment,
                "funding boundary charged"
            );
            if payment.is_zero() {
                continue;
            }
            credit_ledger(&mut account.perps, dex, payment, "funding balance")?;
            p.funding_all_time = add(p.funding_all_time, payment, "cum funding")?;
            p.funding_since_open = add(p.funding_since_open, payment, "cum funding")?;
            p.funding_since_change = add(p.funding_since_change, payment, "cum funding")?;
            record_funding(
                &mut account.fundings,
                UserFunding {
                    time: boundary_ms,
                    ..UserFunding::hourly(coin, p.szi, (payment, rate))
                },
            );
            moved += 1;
        }
    }
    account.ledger_mut(dex).funded_at_ms = to_ms;
    Ok(moved)
}
