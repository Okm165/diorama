//! The funding lane (the docs' interval): one whole payment per interval
//! boundary crossed, oracle-priced, all-or-nothing per account. The interval
//! is the venue's ([`crate::rules::FundingRule`]: hourly for both Hyperliquid
//! and Lighter); the rate is read from the plane, whichever source wrote it.
//! The trade path settles the pre-fill size first (order.rs); the automaton
//! sweeps every account (tick.rs).
use super::account::{add, credit_ledger, mul, sub, Account};
use rust_decimal::Decimal;
use super::ledger::{record_funding, UserFunding};
use crate::Result;
use crate::scope::scope_of;
use crate::plane::Prices;
use crate::market::Market;

/// One hour in milliseconds: the documented funding interval, the default a
/// caller without a venue rule uses.
pub const HOUR_MS: u64 = 3_600_000;

/// Accrue funding from the account's stamp to `to_ms` at the live rates, one
/// whole payment per `interval_ms` boundary crossed: the venue's interval is
/// hourly and all-or-nothing ("the funding rate is added or subtracted from
/// the balance of contract holders at the funding interval") — one whole
/// payment (`position_size · oracle_price · funding_rate`, oracle-priced) per
/// boundary crossed since the last accrual, nothing for a read inside the
/// interval.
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
    interval_ms: u64,
) -> Result<usize> {
    let mut moved = 0;
    for dex in account.dexs_with_activity() {
        moved += accrue_dex(account, feed, &dex, to_ms, interval_ms)?;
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
fn accrue_dex(
    account: &mut Account,
    feed: &dyn Market,
    dex: &str,
    to_ms: u64,
    interval_ms: u64,
) -> Result<usize> {
    let from = account.funded_at_ms(dex);
    if from == 0 {
        account.ledger_mut(dex).funded_at_ms = to_ms;
        return Ok(0);
    }
    if to_ms <= from || interval_ms == 0 {
        return Ok(0);
    }
    // The boundaries strictly after the stamp, through `to_ms`: the stamp sits
    // just after the last settled boundary, so a normal tick crosses exactly
    // one. Each boundary is priced with the rate the venue published **before**
    // it (`feed.funding_before`) — the charge for hour T is the rate in force
    // at T, not the prediction the venue publishes at T+1 s. A boundary with no
    // captured pre-boundary sample (a boot, a gap) falls back to the current
    // rate, which is what the lane served before the history existed.
    let first = from / interval_ms + 1;
    let last = to_ms / interval_ms;
    if last < first {
        account.ledger_mut(dex).funded_at_ms = to_ms;
        return Ok(0);
    }
    if !dex_is_priced(account, feed, dex) {
        return Ok(0);
    }
    let mut moved = 0;
    let cash = account.cash;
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
            let boundary_ms = boundary * interval_ms;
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
            let booked = book(&mut account.perps, (dex, cash), payment)?;
            for total in [&mut p.funding_all_time, &mut p.funding_since_open, &mut p.funding_since_change] {
                *total = add(*total, booked, "cum funding")?;
            }
            let record = UserFunding { time: boundary_ms, ..UserFunding::hourly(coin, p.szi, (booked, rate)) };
            record_funding(&mut account.fundings, record);
            moved += 1;
        }
    }
    account.ledger_mut(dex).funded_at_ms = to_ms;
    Ok(moved)
}

/// Book one funding payment to `dex`'s balance and return what it moved: the
/// balance's own difference, so the record, the cumulative figures and the
/// balance never disagree by a rounding (the venue holds cash as its rule
/// says: Lighter floors to the base unit, [`crate::rules::Cash`]). Pure.
fn book(
    perps: &mut std::collections::BTreeMap<crate::scope::Scope, super::account::DexLedger>,
    (dex, cash): (&str, crate::rules::Cash),
    payment: Decimal,
) -> Result<Decimal> {
    let before = perps.get(&crate::scope::Scope::from(dex)).map_or(Decimal::ZERO, |l| l.balance);
    let after = credit_ledger(perps, dex, (payment, cash), "funding balance")?;
    sub(after, before, "funding booked")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::account::{self, Position};
    use crate::engine::fixture::{dec, fractions_market, Fixture, NOW};
    use crate::market::Market;
    use crate::mode::MarginMode;
    use crate::plane::Quote;
    use crate::rules::FundingRule;
    use rust_decimal::Decimal;

    /// A long 1 ETH at 100, 10x cross, its funding stamp at the hour mark.
    fn hourly_account() -> Account {
        let mut account = Account {
            perps: account::default_perps(Decimal::ZERO, HOUR_MS),
            ..Account::default()
        };
        account.positions.insert(
            "ETH".into(),
            Position {
                szi: Decimal::ONE,
                entry_px: dec("100"),
                leverage: MarginMode::Cross,
                leverage_value: 10,
                margin_used: Decimal::from(10),
                isolated_margin: Decimal::ZERO,
                funding_all_time: Decimal::ZERO,
                funding_since_open: Decimal::ZERO,
                funding_since_change: Decimal::ZERO,
            },
        );
        account
    }

    /// Both venues' funding rule pays at the documented hourly cadence, and
    /// the lane reads the rule's interval: the hourly rule pays once at the
    /// hour and nothing inside it, while a half-hour interval crosses two
    /// boundaries where the hourly one crosses one.
    #[test]
    fn the_funding_rule_pays_at_its_interval() {
        let feed = Fixture::new(vec![fractions_market("ETH", ["0.05", "0.02", "0.012", "0.008"])]);
        feed.plane().put_quote(
            "ETH",
            Quote {
                mark: dec("100"),
                oracle: dec("100"),
                funding: dec("0.001"),
            },
            NOW,
        );
        let rule = FundingRule::hourly();
        let mut account = hourly_account();
        // Inside the hour, nothing moves.
        assert_eq!(
            accrue_funding(&mut account, &feed, 2 * HOUR_MS - 1, rule.interval_ms()).unwrap(),
            0
        );
        // The boundary pays the whole hour: −1 × 100 × 0.001 = −0.1.
        assert_eq!(
            accrue_funding(&mut account, &feed, 2 * HOUR_MS, rule.interval_ms()).unwrap(),
            1
        );
        assert_eq!(account.perp_balance(""), dec("-0.1"));
        // The interval is data: a half-hour rule crosses two boundaries.
        let mut account = hourly_account();
        assert_eq!(
            accrue_funding(&mut account, &feed, 2 * HOUR_MS, HOUR_MS / 2).unwrap(),
            2
        );
        assert_eq!(account.perp_balance(""), dec("-0.2"));
    }

    /// Law: a position held across hours the sim was down is charged each
    /// boundary the rate the venue paid there (read back into the plane),
    /// not the current one: −1 × 100 × (0.002 + 0.003) over two hours where
    /// the current rate is 0.001.
    #[test]
    fn a_missed_hour_is_charged_the_rate_the_venue_paid() {
        let feed = Fixture::new(vec![fractions_market("ETH", ["0.05", "0.02", "0.012", "0.008"])]);
        // The quote lands after the gap: no sample from before either boundary.
        feed.plane().put_quote("ETH", Quote { mark: dec("100"), oracle: dec("100"), funding: dec("0.001") }, 3 * HOUR_MS);
        feed.plane().put_paid_rates("ETH", [(2 * HOUR_MS, dec("0.002")), (3 * HOUR_MS, dec("0.003"))]);
        let mut account = hourly_account();
        assert_eq!(accrue_funding(&mut account, &feed, 3 * HOUR_MS + 1, HOUR_MS).unwrap(), 2);
        assert_eq!(account.perp_balance(""), dec("-0.5"), "the paid rates, not the current 0.001 twice (-0.2)");
    }
}
