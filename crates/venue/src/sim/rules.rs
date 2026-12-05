//! A venue's rules as data: how it margins, what a transfer must leave
//! behind, how it liquidates and what it charges. The engine (this `sim`)
//! reads one [`Rules`] value ([`super::Sim::rules`]) and never names a venue;
//! the adapter supplies the instance (Hyperliquid's: `crate::hyperliquid`).
//!
//! Every enum here is closed: a venue whose rule has a new shape adds a
//! variant, and the compiler lists every reader that must handle it. A
//! fraction a decision compares is a [`Share`], compared by
//! cross-multiplication and never divided. `docs/market-core.md` names the
//! concepts and the moves.
use super::account::{add, div, mul, sub, MaintenanceTier};
use crate::error::{Error, Result};
use alloy_primitives::Address;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;

/// One venue's rules: the four schedules the engine reads.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Rules {
    pub margin: MarginSchedule,
    pub transfer: TransferRule,
    pub ladder: Ladder,
    pub fees: FeeSchedule,
}

/// A fraction `num / den` of a requirement. A decision compares it by
/// cross-multiplication, so a level like ⅔ is never rounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Share {
    pub num: u32,
    pub den: u32,
}

impl Share {
    /// The whole requirement.
    pub(crate) const WHOLE: Share = Share { num: 1, den: 1 };

    /// Whether `value < share · of` (`value · den < of · num`; the whole
    /// share compares the two directly).
    pub(crate) fn below(self, value: Decimal, of: Decimal) -> Result<bool> {
        if self.num == self.den {
            return Ok(value < of);
        }
        Ok(mul(value, Decimal::from(self.den), "ladder level")?
            < mul(of, Decimal::from(self.num), "ladder level")?)
    }
}

/// How an instrument's maintenance requirement follows from its notional.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum MarginSchedule {
    /// The instrument's leverage table: each tier's initial rate is one over
    /// its max leverage and its maintenance rate `maintenance` of that; the
    /// deduction keeps the requirement continuous across tiers
    /// (`deduction(n) = deduction(n−1) + lower_bound(n)·(rate(n) − rate(n−1))`).
    Tiered { maintenance: Share },
    /// Three fractions of notional, one flat tier: the initial, the
    /// maintenance and the close-out requirement (`close_out < maintenance <
    /// initial`). The close-out fraction defines the ladder's
    /// [`Level::CloseOut`].
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "a Lighter shape: built by the tests until its adapter lands"
        )
    )]
    Fractions(Fractions),
}

/// The three requirements of a [`MarginSchedule::Fractions`] venue, as
/// fractions of notional.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Fractions {
    pub initial: Decimal,
    pub maintenance: Decimal,
    pub close_out: Decimal,
}

impl MarginSchedule {
    /// The maintenance tiers of `coin`, whose leverage table is `table`:
    /// `(lower bound, max leverage)` ascending from zero (the caller reads it
    /// from the instrument registry). A zero max leverage is a named refusal:
    /// a requirement read as zero would let the liquidation check skip a real
    /// shortfall.
    pub(crate) fn tiers(
        &self,
        coin: &str,
        table: &[(Decimal, u32)],
    ) -> Result<Vec<MaintenanceTier>> {
        match self {
            MarginSchedule::Tiered { maintenance } => tiered(coin, table, *maintenance),
            MarginSchedule::Fractions(fractions) => Ok(vec![fractions.tier(coin)?]),
        }
    }

    /// The share of a leg's maintenance requirement its close-out requirement
    /// is (`close_out / maintenance` of a flat schedule), compared as
    /// `equity · maintenance < requirement · close_out`. A tiered schedule
    /// has no close-out level: a ladder that names one is refused by name.
    fn close_out_below(&self, equity: Decimal, maintenance: Decimal) -> Result<bool> {
        match self {
            MarginSchedule::Fractions(f) => Ok(mul(equity, f.maintenance, "close-out level")?
                < mul(maintenance, f.close_out, "close-out level")?),
            MarginSchedule::Tiered { .. } => Err(Error::NotConfigured {
                what: "a close-out level (the tiered margin schedule defines none)",
            }),
        }
    }
}

impl Fractions {
    /// The one flat tier: the maintenance fraction as the rate, no
    /// deduction, and the max leverage the initial fraction allows.
    fn tier(&self, coin: &str) -> Result<MaintenanceTier> {
        if self.initial <= Decimal::ZERO || self.initial > Decimal::ONE {
            return Err(Error::NotFound {
                what: format!("an initial margin fraction in (0, 1] for `{coin}`"),
            });
        }
        let max_leverage = div(Decimal::ONE, self.initial, "max leverage")?
            .floor()
            .to_u32()
            .ok_or(Error::Overflow {
                what: "max leverage",
            })?;
        Ok(MaintenanceTier {
            lower_bound: Decimal::ZERO,
            max_leverage,
            rate: self.maintenance,
            deduction: Decimal::ZERO,
        })
    }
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
pub(crate) enum TransferRule {
    /// The larger of the initial margin and `notional` of the open notional.
    InitialOrNotional { notional: Decimal },
    /// The initial margin.
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "a Lighter shape: built by the tests until its adapter lands"
        )
    )]
    Initial,
}

impl TransferRule {
    /// The margin that stays: `notional` is the open notional, `initial` its
    /// initial margin.
    pub(crate) fn floor(&self, notional: Decimal, initial: Decimal) -> Result<Decimal> {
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
pub(crate) struct Ladder {
    pub rungs: Vec<Rung>,
    pub retry_after_ms: u64,
}

/// One rung: below `below`, run `action`; when it closes nothing, `idle`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Rung {
    pub below: Level,
    pub action: Action,
    pub idle: Idle,
}

/// The equity a rung is crossed below.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Level {
    /// A share of the leg's maintenance requirement.
    Maintenance(Share),
    /// The close-out requirement of a [`MarginSchedule::Fractions`] venue.
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "a Lighter shape: built by the tests until its adapter lands"
        )
    )]
    CloseOut,
    /// Zero equity.
    Zero,
}

impl Level {
    /// Whether a leg of `equity` against `maintenance` is below this level.
    pub(crate) fn crossed(
        self,
        margin: &MarginSchedule,
        equity: Decimal,
        maintenance: Decimal,
    ) -> Result<bool> {
        match self {
            Level::Maintenance(share) => share.below(equity, maintenance),
            Level::CloseOut => margin.close_out_below(equity, maintenance),
            Level::Zero => Ok(equity < Decimal::ZERO),
        }
    }
}

/// What a rung does to the leg.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Action {
    /// Cancel the account's resting orders on the leg's dex. Closes nothing.
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "a Lighter shape: built by the tests until its adapter lands"
        )
    )]
    CancelAll,
    /// Close the leg's positions with orders to the book.
    BookClose(BookClose),
    /// The vault takes the leg's positions and margin over at the mark.
    Backstop { vault: Address },
    /// Close against the opposite side's accounts at the previous mark.
    Adl,
}

/// A book close: at which price, in what slices, at what fee.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct BookClose {
    pub price: ClosePrice,
    /// The slicing of a large close; `None` closes the whole position.
    pub partial: Option<Partial>,
    /// The fee on the close's notional (a rate; zero charges nothing).
    pub fee: Decimal,
}

/// The limit a book close is sent at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClosePrice {
    /// A market order: whatever the book gives.
    Market,
    /// An IOC at the position's zero price: a fill there keeps the leg's
    /// equity-to-maintenance ratio, so any fill only improves it.
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "a Lighter shape: built by the tests until its adapter lands"
        )
    )]
    ZeroPrice,
}

/// A large close's slicing: above `above` of notional only `share` of the
/// position goes per attempt, and after a slice the next attempts are whole
/// for `cooldown_ms`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Partial {
    pub above: Decimal,
    pub share: Decimal,
    pub cooldown_ms: u64,
}

/// What a rung whose action closed nothing does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Idle {
    /// Try the next crossed rung.
    Escalate,
    /// Stop, and leave the leg alone for the ladder's `retry_after_ms`.
    Defer,
}

/// What trading costs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct FeeSchedule {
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
pub(crate) struct Rates {
    pub taker: Decimal,
    pub maker: Decimal,
}

/// The fee multiplier of a market a deployer scaled.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum DeployerScale {
    /// Every market pays the base rates.
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "a Lighter shape: built by the tests until its adapter lands"
        )
    )]
    Flat,
    /// A scale `s` multiplies the base by `1 + s` below 1 and by `2·s` from
    /// 1 up; a market in growth mode pays `growth` of that.
    Scaled { growth: Decimal },
}

impl DeployerScale {
    /// The multiplier of a market whose deployer set `scale` (`None`: the
    /// venue's own market), in growth mode or not.
    pub(crate) fn multiplier(&self, scale: Option<Decimal>, growth_mode: bool) -> Decimal {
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

    /// A flat schedule is one tier: its maintenance fraction, no deduction,
    /// and the leverage its initial fraction allows (2 % → 50×, 3.33 % → 30×).
    #[test]
    fn a_flat_schedule_is_one_tier() {
        let lighter = |initial: &str| {
            MarginSchedule::Fractions(Fractions {
                initial: dec(initial),
                maintenance: dec("0.012"),
                close_out: dec("0.008"),
            })
        };
        let tiers = lighter("0.02").tiers("BTC", &[]).unwrap();
        assert_eq!(tiers.len(), 1);
        assert_eq!(tiers[0].rate, dec("0.012"));
        assert_eq!(tiers[0].max_leverage, 50);
        assert_eq!(
            lighter("0.0333").tiers("X", &[]).unwrap()[0].max_leverage,
            30
        );
        assert!(
            lighter("0").tiers("X", &[]).is_err(),
            "a zero initial fraction is refused"
        );
    }

    /// The close-out level is the flat schedule's; the tiered schedule has
    /// none and refuses by name rather than reading a level it lacks.
    #[test]
    fn the_close_out_level_belongs_to_the_flat_schedule() {
        let flat = MarginSchedule::Fractions(Fractions {
            initial: dec("0.02"),
            maintenance: dec("0.012"),
            close_out: dec("0.008"),
        });
        // Maintenance 12 on a 1000 notional: close-out is 8.
        assert!(Level::CloseOut
            .crossed(&flat, dec("7.99"), dec("12"))
            .unwrap());
        assert!(!Level::CloseOut.crossed(&flat, dec("8"), dec("12")).unwrap());
        let tiered = MarginSchedule::Tiered {
            maintenance: Share { num: 1, den: 2 },
        };
        assert!(Level::CloseOut
            .crossed(&tiered, dec("1"), dec("12"))
            .is_err());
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
