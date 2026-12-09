//! A venue's rules as data: how it margins, what a transfer must leave
//! behind, how it liquidates and what it charges. The engine reads one
//! [`Rules`] value and never names a venue; each venue's adapter supplies its
//! instance (Hyperliquid's: `diorama-venue`'s `hyperliquid` module).
//!
//! Every enum here is closed: a venue whose rule has a new shape adds a
//! variant, and the compiler lists every reader that must handle it. A
//! fraction a decision compares is a [`Share`], compared by
//! cross-multiplication and never divided. `docs/market-core.md` names the
//! concepts and the moves.
use crate::id::AccountId;
use crate::instrument::{Fractions, Instrument};
use crate::margin::MaintenanceTier;
use crate::money::{add, div, mul, sub};
use crate::{Error, Result};
use rust_decimal::Decimal;

/// One venue's rules: the five schedules the engine reads.
#[derive(Debug, Clone, PartialEq)]
pub struct Rules {
    pub margin: MarginSchedule,
    pub transfer: TransferRule,
    pub ladder: Ladder,
    pub fees: FeeSchedule,
    pub orders: OrderRules,
    /// Whether an account between its initial and maintenance requirements may
    /// only trade so that no position grows and its account value to
    /// maintenance ratio does not fall (Lighter's pre-liquidation, `21111`).
    /// Hyperliquid has no such mode and names `false`; the engine's check is
    /// [`crate::engine::preliq`].
    pub pre_liquidation: bool,
    /// How funding is paid: the interval, and where the rate comes from.
    pub funding: FundingRule,
    /// What the venue judges at its API before an order's transaction queues.
    pub admission: Admission,
    /// The replay rule a signer's nonces are held to.
    pub nonces: crate::signer::NonceRule,
    /// How the venue holds an account's USDC: every amount booked to a
    /// balance is held as [`Cash::held`] says.
    pub cash: Cash,
}

/// How a venue holds an account's USDC balance. Every booking to a balance
/// (funding, realized PnL, fees, transfers, margin moves) goes through
/// [`crate::engine::account::credit_ledger`], which holds the new balance as
/// this says; a venue's printed figures then are its balance, never a
/// rounding of a finer one.
///
/// Decided 2026-12-09 for Lighter: its Core keeps collateral in USDC base
/// units (asset 3, 6 decimals, tick size 1; docs, Lighter EVM, Token
/// transfers) and floors funding to one ("rounds down to USDC base units,
/// matching Core's rounding"; docs, Reading Core from EVM). Held at the
/// engine's precision instead, its balance moved 20,040 micro at a funding
/// hour while the printed `change` said 20,039, and a reconciler met a
/// micro the venue never produces. Rejected: rounding the printed figures
/// together (the balance would still not be the venue's). Proved wrong by a
/// Lighter account whose printed collateral moves by other than the sum of
/// its printed changes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Cash {
    /// At the engine's own decimal precision, nothing rounded (Hyperliquid:
    /// its ledger's precision is not measured here).
    #[default]
    Exact,
    /// In whole base units of `10^-places` USDC, each booking floored to one
    /// (toward negative infinity, as Lighter's Core floors funding).
    BaseUnits { places: u32 },
}

impl Cash {
    /// `balance` as the venue holds it: itself, or floored to a whole base
    /// unit. A balance kept whole stays whole, so flooring the balance after
    /// a booking floors the booking. Pure.
    #[must_use]
    pub fn held(self, balance: Decimal) -> Decimal {
        match self {
            Cash::Exact => balance,
            Cash::BaseUnits { places } => balance.round_dp_with_strategy(places, rust_decimal::RoundingStrategy::ToNegativeInfinity),
        }
    }
}

/// What a venue judges of a new order at its API, before its transaction
/// queues, so a refusal spends no nonce (Lighter's price checks: Order Types
/// & Matching, "Price Checks"). The engine evaluates it
/// ([`crate::engine::admission`]); the adapter calls it before it queues and
/// answers a refusal in its own code. A venue that judges orders only as it
/// matches them names [`Admission::NONE`] (its checks are [`OrderRules`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Admission {
    /// Whether an order that may rest (not immediate-or-cancel) is held to
    /// its instrument's [`crate::instrument::Minimums`] ("Minimums apply to
    /// maker orders").
    pub resting_minimums: bool,
    /// The fat-finger band, as a share of its reference: a limit bid at most
    /// `min(mark, best ask) × (1 + band)`, a limit ask at least
    /// `max(mark, best bid) × (1 − band)`, the mark alone when the book has
    /// no best on that side. `None`: no band.
    pub fat_finger: Option<Decimal>,
}

impl Admission {
    /// No check at the API.
    pub const NONE: Self = Self {
        resting_minimums: false,
        fat_finger: None,
    };
}

/// How a venue funds positions: the interval a whole payment is made on, and
/// where the rate is read from. The engine's [`crate::engine::funding`] lane
/// is one: it charges one whole payment per interval boundary crossed, priced
/// from the plane's rate. Only the adapter's source differs — Hyperliquid's
/// publishes the rate, Lighter's derives it from the book's premium (its
/// source samples the minute, averages the hour and writes the rate into the
/// plane).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FundingRule {
    /// The interval between payments (ms).
    pub interval_ms: u64,
    /// Where the rate at a boundary comes from.
    pub source: FundingSource,
}

/// Where a venue's funding rate comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FundingSource {
    /// The venue publishes the rate (Hyperliquid's hourly rate).
    Published,
    /// The rate is derived from the book's premium over the index, averaged
    /// over the interval (Lighter's: `samples_per_interval` samples).
    Premium { samples_per_interval: u32 },
}

impl FundingRule {
    /// One hour in milliseconds: the documented cadence of both venues.
    pub const HOUR_MS: u64 = 3_600_000;

    /// An hourly rule with the named rate source.
    #[must_use]
    pub fn hourly(source: FundingSource) -> Self {
        Self {
            interval_ms: Self::HOUR_MS,
            source,
        }
    }

    /// The interval between payments (ms).
    #[must_use]
    pub fn interval_ms(&self) -> u64 {
        self.interval_ms
    }
}

/// What the order lane refuses before an order trades, as the venue refuses
/// it while it matches. A venue that judges an order at its API, before the
/// transaction queues, answers there in its adapter, and its lane checks
/// none of these (Lighter's minimums and fat-finger band:
/// `crates/lighter/src/tx.rs`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OrderRules {
    /// The least notional an order may carry (its size at its limit, else
    /// at the mark); a reduce-only order that closes its position is exempt.
    /// `None`: no minimum.
    pub minimum: Option<Decimal>,
    /// The farthest a limit may be from the oracle, as a share of the
    /// oracle. `None`: no band.
    pub oracle_band: Option<Decimal>,
    /// The most an order may be worth. `None`: no cap.
    pub max_value: Option<MaxValue>,
}

/// An order's largest value by its instrument's max leverage: the cap of
/// the first tier whose leverage the instrument reaches (`tiers` as
/// `(leverage, cap in USD)` by descending leverage, the last at 0), and
/// `limit_multiple` times it for a limit order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MaxValue {
    pub tiers: &'static [(u32, u64)],
    pub limit_multiple: u32,
}

impl MaxValue {
    /// The most an order on an instrument of `max_leverage` may be worth, a
    /// limit order or not (`None`: no tier reaches it, no cap).
    pub fn cap(&self, max_leverage: u32, limit: bool) -> Result<Option<Decimal>> {
        let Some(&(_, cap)) = self.tiers.iter().find(|(leverage, _)| max_leverage >= *leverage) else {
            return Ok(None);
        };
        let cap = Decimal::from(cap);
        if !limit {
            return Ok(Some(cap));
        }
        Ok(Some(mul(cap, Decimal::from(self.limit_multiple), "limit value cap")?))
    }
}

/// A fraction `num / den` of a requirement. A decision compares it by
/// cross-multiplication, so a level like ⅔ is never rounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Share {
    pub num: u32,
    pub den: u32,
}

impl Share {
    /// The whole requirement.
    pub const WHOLE: Share = Share { num: 1, den: 1 };

    /// Whether `value < share · of` (`value · den < of · num`; the whole
    /// share compares the two directly).
    pub fn below(self, value: Decimal, of: Decimal) -> Result<bool> {
        if self.num == self.den {
            return Ok(value < of);
        }
        Ok(mul(value, Decimal::from(self.den), "ladder level")?
            < mul(of, Decimal::from(self.num), "ladder level")?)
    }
}

/// How an instrument's maintenance requirement follows from its notional.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MarginSchedule {
    /// The instrument's leverage table: each tier's initial rate is one over
    /// its max leverage and its maintenance rate `maintenance` of that; the
    /// deduction keeps the requirement continuous across tiers
    /// (`deduction(n) = deduction(n−1) + lower_bound(n)·(rate(n) − rate(n−1))`).
    Tiered { maintenance: Share },
    /// Each instrument's own [`Fractions`] of notional, one flat tier: the
    /// initial, the maintenance and the close-out requirement (`close_out <
    /// maintenance < initial`). The close-out fractions define the ladder's
    /// [`Level::CloseOut`].
    Fractions,
}

impl MarginSchedule {
    /// The maintenance tiers of `instrument`, whose leverage table is
    /// `table`: `(lower bound, max leverage)` ascending from zero (the caller
    /// reads it from the instrument registry). A zero max leverage, or a
    /// fractions venue's instrument without fractions, is a named refusal: a
    /// requirement read as zero would let the liquidation check skip a real
    /// shortfall.
    pub fn tiers(
        &self,
        instrument: &Instrument,
        table: &[(Decimal, u32)],
    ) -> Result<Vec<MaintenanceTier>> {
        match self {
            MarginSchedule::Tiered { maintenance } => tiered(&instrument.name, table, *maintenance),
            MarginSchedule::Fractions => Ok(vec![fractions_of(instrument)?.tier(&instrument.name)?]),
        }
    }

    /// The close-out requirement of `notional` of `instrument`: its close-out
    /// fraction of the notional. `None` under a tiered schedule, which
    /// defines no close-out level (a ladder that names one is refused by
    /// name, [`Level::crossed`]).
    pub fn close_out(&self, instrument: &Instrument, notional: Decimal) -> Result<Option<Decimal>> {
        match self {
            MarginSchedule::Fractions => Ok(Some(mul(
                notional,
                fractions_of(instrument)?.close_out,
                "close-out requirement",
            )?)),
            MarginSchedule::Tiered { .. } => Ok(None),
        }
    }
}

/// The fractions of an instrument a fractions venue margins (absent is a
/// named refusal, never a zero requirement).
fn fractions_of(instrument: &Instrument) -> Result<&Fractions> {
    instrument.fractions.as_ref().ok_or_else(|| Error::NotFound {
        what: format!("margin fractions for `{}` in the listing", instrument.name),
    })
}

/// The tiers of a leverage table: rate `share / max leverage`, continuous.
fn tiered(coin: &str, table: &[(Decimal, u32)], share: Share) -> Result<Vec<MaintenanceTier>> {
    let mut tiers: Vec<MaintenanceTier> = Vec::with_capacity(table.len());
    for &(lower_bound, max_leverage) in table {
        if max_leverage == 0 {
            return Err(Error::NotFound {
                what: format!("a positive max leverage for `{coin}` in the live meta"),
            });
        }
        let rate = div(
            Decimal::from(share.num),
            Decimal::from(u64::from(share.den) * u64::from(max_leverage)),
            "maintenance rate",
        )?;
        let deduction = match tiers.last() {
            None => Decimal::ZERO,
            Some(prev) => add(
                prev.deduction,
                mul(
                    lower_bound,
                    sub(rate, prev.rate, "tier rate step")?,
                    "tier deduction",
                )?,
                "tier deduction",
            )?,
        };
        tiers.push(MaintenanceTier {
            lower_bound,
            max_leverage,
            rate,
            deduction,
        });
    }
    Ok(tiers)
}

/// What a transfer out of a margined wallet must leave behind.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TransferRule {
    /// The larger of the initial margin and `notional` of the open notional.
    InitialOrNotional { notional: Decimal },
    /// The initial margin.
    Initial,
}

impl TransferRule {
    /// The margin that stays: `notional` is the open notional, `initial` its
    /// initial margin.
    pub fn floor(&self, notional: Decimal, initial: Decimal) -> Result<Decimal> {
        match self {
            TransferRule::InitialOrNotional { notional: share } => {
                let floor = mul(notional, *share, "transfer floor")?;
                Ok(initial.max(floor))
            }
            TransferRule::Initial => Ok(initial),
        }
    }
}

/// The liquidation ladder of one leg (a dex's cross side, or one isolated
/// position). It is walked only below the maintenance requirement; each
/// crossed rung's action runs in order, and the first that closes something
/// ends the walk. An action that closes nothing either escalates to the next
/// rung or defers the leg for `retry_after_ms`.
#[derive(Debug, Clone, PartialEq)]
pub struct Ladder {
    pub rungs: Vec<Rung>,
    pub retry_after_ms: u64,
}

/// One rung: below `below`, run `action`; when it closes nothing, `idle`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rung {
    pub below: Level,
    pub action: Action,
    pub idle: Idle,
}

/// The equity a rung is crossed below.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// A share of the leg's maintenance requirement.
    Maintenance(Share),
    /// The leg's close-out requirement (a [`MarginSchedule::Fractions`]
    /// venue's: the sum of its positions' close-out fractions of notional).
    CloseOut,
    /// Zero equity.
    Zero,
}

impl Level {
    /// Whether the leg is below this level.
    pub fn crossed(self, leg: &LegFigures) -> Result<bool> {
        match self {
            Level::Maintenance(share) => share.below(leg.equity, leg.maintenance),
            Level::CloseOut => {
                let close_out = leg.close_out.ok_or(Error::NotConfigured {
                    what: "a close-out level (the tiered margin schedule defines none)",
                })?;
                Ok(leg.equity < close_out)
            }
            Level::Zero => Ok(leg.equity < Decimal::ZERO),
        }
    }
}

/// One leg's figures a rung is judged on, read once before the walk (an
/// action that closed nothing changed nothing): its equity, its maintenance
/// requirement and its close-out requirement (`None` under a schedule that
/// defines none).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LegFigures {
    pub equity: Decimal,
    pub maintenance: Decimal,
    pub close_out: Option<Decimal>,
}

/// What a rung does to the leg.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Action {
    /// Cancel the account's resting orders on the leg's dex. Closes nothing.
    CancelAll,
    /// Close the leg's positions with orders to the book.
    BookClose(BookClose),
    /// The vault takes the leg's positions and margin over at the mark.
    Backstop(Backstop),
    /// Close against the opposite side's accounts, ranked and priced as
    /// named.
    Adl(Adl),
}

/// An auto-deleveraging: how the opposite side is ranked (highest first)
/// and the price both sides close at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Adl {
    pub price: AdlPrice,
    pub rank: AdlRank,
}

/// How ADL ranks the accounts on the opposite side, highest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdlRank {
    /// Hyperliquid's documented index, `(mark / entry) · (notional / account
    /// value)` at the ranking's mark (docs, Auto-deleveraging).
    ProfitTimesLeverage,
    /// Leverage (`notional / account value`) first, unrealized pnl at the
    /// ranking's mark breaking ties: Lighter's words ("ranks users based on
    /// their leverage and unrealized PnL") read in their order. Lighter
    /// publishes no formula.
    LeverageThenPnl,
}

/// A book close: at which price, in what slices, in what sequence, at what
/// fee.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BookClose {
    pub price: ClosePrice,
    /// The slicing of a large close; `None` closes the whole position.
    pub partial: Option<Partial>,
    pub sequence: Sequence,
    pub fee: CloseFee,
}

/// Which of the leg's positions one book close attempts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sequence {
    /// Every position of the leg, in one pass.
    Together,
    /// One position per pass, the largest maintenance requirement first
    /// (the next that lands, when one is refused); the next pass re-judges
    /// the leg before it closes another.
    OneByOne,
}

/// What a liquidation close is charged.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CloseFee {
    /// A rate on the close's notional (zero charges nothing), kept by no
    /// one.
    Notional(Decimal),
    /// Up to `cap` of the close's notional, out of what the fill improved on
    /// the limit (a fill at the limit pays nothing), paid to `to`.
    Improvement { cap: Decimal, to: AccountId },
}

/// The vault a backstop hands the leg to, and what it may refuse.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Backstop {
    pub vault: AccountId,
    pub guard: VaultGuard,
}

/// Which of the leg's positions the vault takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultGuard {
    /// All of them, with the leg's margin.
    TakesAll,
    /// Each in ascending order of unrealized pnl, only while the vault's
    /// account value stays at or above its initial margin after it; the
    /// account closes each taken position at the mark, and the leg's equity
    /// follows once every position is taken. A refused position stays with
    /// the account for the next rung.
    InitialMargin,
}

/// The price an ADL close is made at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdlPrice {
    /// The previous mark.
    PreviousMark,
    /// The underwater position's zero price on its leg.
    ZeroPrice,
}

/// The limit a book close is sent at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClosePrice {
    /// A market order: whatever the book gives.
    Market,
    /// An IOC at the position's zero price: a fill there keeps the leg's
    /// equity-to-maintenance ratio, so any fill only improves it.
    ZeroPrice,
}

/// A large close's slicing: above `above` of notional only `share` of the
/// position goes per attempt, and after a slice the next attempts are whole
/// for `cooldown_ms`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Partial {
    pub above: Decimal,
    pub share: Decimal,
    pub cooldown_ms: u64,
}

/// What a rung whose action closed nothing does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Idle {
    /// Try the next crossed rung.
    Escalate,
    /// Stop, and leave the leg alone for the ladder's `retry_after_ms`.
    Defer,
}

/// What trading costs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FeeSchedule {
    pub perp: Rates,
    pub spot: Rates,
    /// How a deployer-scaled market's fee follows from its scale.
    pub deployer: DeployerScale,
    /// The largest builder fee an order may carry, in tenths of a basis
    /// point (zero: no builder fee is accepted).
    pub builder_cap: u64,
}

/// A taker and a maker rate (fractions of the fill's notional).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rates {
    pub taker: Decimal,
    pub maker: Decimal,
}

/// The fee multiplier of a market a deployer scaled.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DeployerScale {
    /// Every market pays the base rates.
    Flat,
    /// A scale `s` multiplies the base by `1 + s` below 1 and by `2·s` from
    /// 1 up; a market in growth mode pays `growth` of that.
    Scaled { growth: Decimal },
}

impl DeployerScale {
    /// The multiplier of a market whose deployer set `scale` (`None`: the
    /// venue's own market), in growth mode or not.
    pub fn multiplier(&self, scale: Option<Decimal>, growth_mode: bool) -> Decimal {
        match (self, scale) {
            (DeployerScale::Flat, _) | (DeployerScale::Scaled { .. }, None) => Decimal::ONE,
            (DeployerScale::Scaled { growth }, Some(scale)) => {
                let factor = if scale < Decimal::ONE {
                    Decimal::ONE + scale
                } else {
                    scale * Decimal::TWO
                };
                if growth_mode {
                    factor * *growth
                } else {
                    factor
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Law: Lighter's cash is held in whole micro-USDC, each booking floored
    /// toward negative infinity as its Core floors funding: from a whole
    /// balance, a payment of 0.0200395 pays 0.020040 and a receipt of it
    /// gets 0.020039, so the balance's difference is the booked amount; a
    /// whole balance stays whole; the exact rule changes nothing.
    #[test]
    fn lighter_cash_is_whole_micro_each_booking_floored() {
        let lighter = Cash::BaseUnits { places: 6 };
        let balance = dec("1000.000000");
        assert_eq!(lighter.held(balance - dec("0.0200395")) - balance, dec("-0.020040"));
        assert_eq!(lighter.held(balance + dec("0.0200395")) - balance, dec("0.020039"));
        assert_eq!(lighter.held(balance), balance);
        assert_eq!(Cash::Exact.held(balance + dec("0.0200395")), dec("1000.0200395"));
    }

    fn dec(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    /// A share level compares by cross-multiplication: ⅔ of 3 is 2 exactly.
    #[test]
    fn a_share_is_compared_without_dividing() {
        let two_thirds = Share { num: 2, den: 3 };
        assert!(!two_thirds.below(dec("2"), dec("3")).unwrap());
        assert!(two_thirds.below(dec("1.999999999"), dec("3")).unwrap());
        assert!(Share::WHOLE.below(dec("2"), dec("3")).unwrap());
    }

    /// An instrument margined by fractions (Lighter's BTC/ETH: 5 % default,
    /// 2 % least initial, 1.2 % maintenance, 0.8 % close-out).
    fn market(name: &str, initial: &str) -> Instrument {
        Instrument {
            name: name.into(),
            sz_decimals: 4,
            price_decimals: Some(2),
            max_leverage: 50,
            margin_table: None,
            fractions: Some(Fractions {
                default_initial: dec("0.05"),
                initial: dec(initial),
                maintenance: dec("0.012"),
                close_out: dec("0.008"),
            }),
            isolation: crate::instrument::Isolation::Any,
            delisted: false,
            deployer_scale: None,
            growth_mode: false,
            fee_rates: None,
            liquidation_fee: None,
            minimums: None,
        }
    }

    /// A flat schedule is one tier of the instrument's own fractions: its
    /// maintenance fraction, no deduction, and the leverage its initial
    /// fraction allows (2 % → 50×, 3.33 % → 30×); the default setting is
    /// what the default fraction allows (5 % → 20×).
    #[test]
    fn a_flat_schedule_is_one_tier_of_the_instrument_s_fractions() {
        let flat = MarginSchedule::Fractions;
        let tiers = flat.tiers(&market("BTC", "0.02"), &[]).unwrap();
        assert_eq!(tiers.len(), 1);
        assert_eq!(tiers[0].rate, dec("0.012"));
        assert_eq!(tiers[0].max_leverage, 50);
        assert_eq!(
            flat.tiers(&market("X", "0.0333"), &[]).unwrap()[0].max_leverage,
            30
        );
        let fractions = market("BTC", "0.02").fractions.unwrap();
        assert_eq!(fractions.default_leverage("BTC").unwrap(), 20);
        assert!(
            flat.tiers(&market("X", "0"), &[]).is_err(),
            "a zero initial fraction is refused"
        );
        let unlisted = Instrument {
            fractions: None,
            ..market("X", "0.02")
        };
        assert!(
            flat.tiers(&unlisted, &[]).is_err(),
            "an instrument without fractions is refused, never margined at zero"
        );
    }

    /// The close-out requirement is the instrument's fraction of notional and
    /// the leg is judged against it; the tiered schedule has none and refuses
    /// by name rather than reading a level it lacks.
    #[test]
    fn the_close_out_level_belongs_to_the_flat_schedule() {
        let flat = MarginSchedule::Fractions;
        let close_out = flat.close_out(&market("ETH", "0.02"), dec("1000")).unwrap();
        assert_eq!(close_out, Some(dec("8.000")));
        let leg = |equity: &str| LegFigures {
            equity: dec(equity),
            maintenance: dec("12"),
            close_out,
        };
        assert!(Level::CloseOut.crossed(&leg("7.99")).unwrap());
        assert!(!Level::CloseOut.crossed(&leg("8")).unwrap());
        let tiered = MarginSchedule::Tiered {
            maintenance: Share { num: 1, den: 2 },
        };
        assert_eq!(tiered.close_out(&market("ETH", "0.02"), dec("1000")).unwrap(), None);
        let no_level = LegFigures {
            close_out: None,
            ..leg("1")
        };
        assert!(Level::CloseOut.crossed(&no_level).is_err());
    }

    /// The transfer floors: the larger of initial and a notional share, or
    /// the initial margin alone.
    #[test]
    fn the_transfer_floor_is_the_rule_s() {
        let share = TransferRule::InitialOrNotional {
            notional: dec("0.1"),
        };
        assert_eq!(share.floor(dec("1000"), dec("50")).unwrap(), dec("100"));
        assert_eq!(share.floor(dec("1000"), dec("200")).unwrap(), dec("200"));
        assert_eq!(
            TransferRule::Initial.floor(dec("1000"), dec("50")).unwrap(),
            dec("50")
        );
    }

    /// An order's cap is its tier's, the first whose leverage the instrument
    /// reaches, and a limit order's the multiple of it; no tier, no cap.
    #[test]
    fn an_orders_cap_is_its_leverage_tiers() {
        let caps = MaxValue {
            tiers: &[(25, 30_000_000), (10, 2_000_000), (0, 500_000)],
            limit_multiple: 10,
        };
        assert_eq!(caps.cap(40, false).unwrap(), Some(dec("30000000")));
        assert_eq!(caps.cap(25, false).unwrap(), Some(dec("30000000")));
        assert_eq!(caps.cap(20, false).unwrap(), Some(dec("2000000")));
        assert_eq!(caps.cap(3, true).unwrap(), Some(dec("5000000")));
        let from_ten = MaxValue {
            tiers: &[(10, 1)],
            limit_multiple: 10,
        };
        assert_eq!(from_ten.cap(5, true).unwrap(), None);
    }

    /// A flat fee schedule never scales; a scaled one follows the deployer.
    #[test]
    fn a_deployer_scale_multiplies_only_a_scaled_schedule() {
        let scaled = DeployerScale::Scaled { growth: dec("0.1") };
        assert_eq!(scaled.multiplier(Some(dec("1")), false), dec("2"));
        assert_eq!(scaled.multiplier(Some(dec("0.5")), false), dec("1.5"));
        assert_eq!(scaled.multiplier(Some(dec("1")), true), dec("0.2"));
        assert_eq!(scaled.multiplier(None, true), Decimal::ONE);
        assert_eq!(
            DeployerScale::Flat.multiplier(Some(dec("1")), true),
            Decimal::ONE
        );
    }
}
