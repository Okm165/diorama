//! The margin math every venue shares: an instrument's maintenance tiers,
//! the requirement of a notional, the price at which a leg meets its
//! requirement (the liquidation price), and the zero price a liquidation
//! close may not be worse than.
use crate::money::{add, div, mul, sub};
use crate::side::Direction;
use crate::{Error, Result};
use rust_decimal::Decimal;

/// One maintenance tier of an instrument: the rate is the margin schedule's
/// (Hyperliquid's: half the initial margin rate at the tier's max leverage;
/// a flat schedule has one tier), and the deduction keeps the requirement
/// continuous across tier boundaries:
/// `maintenance = notional·rate − deduction`, with
/// `deduction(0) = 0` and `deduction(n) = deduction(n−1) + lower_bound(n)·(rate(n) − rate(n−1))`.
/// Measured live: an account holding a notional above the first boundary served
/// exactly the deducted figure, not the flat higher rate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MaintenanceTier {
    pub lower_bound: Decimal,
    /// The tier's max leverage (the served position's `maxLeverage` at a
    /// notional in this tier: measured live, a 24M position of a 10x asset
    /// whose second tier is 5x serves 5).
    pub max_leverage: u32,
    pub rate: Decimal,
    pub deduction: Decimal,
}

/// The tier a notional sits in (the last whose lower bound it reaches).
pub fn tier_at(tiers: &[MaintenanceTier], notional: Decimal) -> MaintenanceTier {
    tiers
        .iter()
        .rev()
        .find(|tier| tier.lower_bound <= notional)
        .or_else(|| tiers.first())
        .copied()
        .unwrap_or(MaintenanceTier {
            lower_bound: Decimal::ZERO,
            max_leverage: 1,
            rate: Decimal::ZERO,
            deduction: Decimal::ZERO,
        })
}

/// The maintenance requirement of a notional: `notional·rate − deduction`
/// of its tier, never below zero.
pub fn maintenance_of(tiers: &[MaintenanceTier], notional: Decimal) -> Result<Decimal> {
    let tier = tier_at(tiers, notional);
    Ok(sub(
        mul(notional, tier.rate, "maintenance margin")?,
        tier.deduction,
        "maintenance margin",
    )?
    .max(Decimal::ZERO))
}

/// One margin leg's liquidation inputs for a single position: the leg's
/// equity and the maintenance of everything *else* on the leg, both at the
/// current marks. An isolated leg has no "else" (its own margin plus its own
/// pnl against its own maintenance); a cross leg's others are the dex's other
/// cross positions.
pub struct LiquidationLeg<'a> {
    pub tiers: &'a [MaintenanceTier],
    pub equity: Decimal,
    pub other_maintenance: Decimal,
    pub direction: Direction,
    pub size: Decimal,
    pub mark: Decimal,
}

/// The liquidation price (docs): the price `p` of the position at which the
/// leg's equity equals its maintenance requirement,
/// `equity + side·size·(p − mark) = other + maintenance(size·p)`. With one
/// flat rate `l` this is the docs' closed form
/// `p = mark − side·(equity − maintenance)/size/(1 − l·side)`
/// (the docs' live isolated example, `2866.26936529`, is the regression pin:
/// the maintenance already owed cannot also absorb a loss). A margin-tiered
/// asset uses the tier the position value has *at the liquidation price*: the
/// requirement is piecewise linear and continuous, so the equation is solved
/// per tier and the root whose own tier contains it is the answer (the
/// function is strictly monotone, so there is exactly one).
///
/// `None` when the root is not a positive price: a long the equity covers all
/// the way to zero never liquidates (the venue serves `null`).
pub fn solve_liquidation_px(leg: &LiquidationLeg<'_>) -> Result<Option<Decimal>> {
    let mut nearest: Option<(Decimal, Decimal)> = None;
    for index in 0..leg.tiers.len() {
        let root = tier_root(leg, index)?;
        // The tier's range is `[lower, upper)`: a root at the upper bound
        // belongs to the next tier (they agree there: continuity).
        if root.miss.is_zero() && root.upper.is_none_or(|u| root.price < u) {
            return Ok((root.price > Decimal::ZERO).then_some(root.price));
        }
        // Rounding at a tier boundary can leave the root a hair outside every
        // tier: the nearest tier's root, clamped into it, is that boundary.
        if nearest.is_none_or(|(best, _)| root.miss < best) {
            nearest = Some((root.miss, root.clamped()));
        }
    }
    Ok(nearest.and_then(|(_, price)| (price > Decimal::ZERO).then_some(price)))
}

/// One tier's root of the liquidation equation and how far it lies outside the
/// tier's own price range `[lower, upper)` (zero when it is inside).
struct TierRoot {
    price: Decimal,
    lower: Decimal,
    upper: Option<Decimal>,
    miss: Decimal,
}

impl TierRoot {
    /// The root pulled into the tier's range.
    fn clamped(&self) -> Decimal {
        let price = self.price.max(self.lower);
        self.upper.map_or(price, |u| price.min(u))
    }
}

/// Solve `equity + side·size·(p − mark) = other + size·p·rate − deduction`
/// for the tier at `index`.
fn tier_root(leg: &LiquidationLeg<'_>, index: usize) -> Result<TierRoot> {
    let tier = &leg.tiers[index];
    let side = match leg.direction {
        Direction::Long => Decimal::ONE,
        Direction::Short => -Decimal::ONE,
    };
    let denominator = mul(
        leg.size,
        sub(side, tier.rate, "liquidation denominator")?,
        "liquidation denominator",
    )?;
    if denominator.is_zero() {
        return Err(Error::DivideByZero {
            what: "liquidation denominator",
        });
    }
    let signed_notional = mul(
        mul(side, leg.size, "liquidation signed size")?,
        leg.mark,
        "liquidation signed notional",
    )?;
    let numerator = sub(
        add(
            sub(
                leg.other_maintenance,
                tier.deduction,
                "liquidation numerator",
            )?,
            signed_notional,
            "liquidation numerator",
        )?,
        leg.equity,
        "liquidation numerator",
    )?;
    let price = div(numerator, denominator, "liquidation price")?;
    let lower = div(tier.lower_bound, leg.size, "liquidation tier bound")?;
    let upper = match leg.tiers.get(index + 1) {
        Some(next) => Some(div(next.lower_bound, leg.size, "liquidation tier bound")?),
        None => None,
    };
    let below = (lower - price).max(Decimal::ZERO);
    let above = upper.map_or(Decimal::ZERO, |u| (price - u).max(Decimal::ZERO));
    Ok(TierRoot {
        price,
        lower,
        upper,
        miss: below + above,
    })
}

/// One position's zero-price inputs: its direction, mark and size, its own
/// maintenance requirement, and its leg's equity and maintenance.
pub struct ZeroPriceLeg {
    pub direction: Direction,
    pub mark: Decimal,
    pub size: Decimal,
    pub own_maintenance: Decimal,
    pub equity: Decimal,
    pub maintenance: Decimal,
}

/// The zero price (Lighter's docs, Liquidations & LLP): the price at which
/// closing the position keeps the leg's equity-to-maintenance ratio,
/// `mark·(1 ∓ Mᵢ·equity/maintenance)` with `Mᵢ` the position's maintenance
/// over its notional (− for a long, + for a short) — so a close at least as
/// good only raises the ratio, and closing every position at its zero price
/// leaves the leg at zero. Here `mark·Mᵢ = own maintenance / size`. `None`
/// when the leg carries no maintenance (no ratio to keep) or the price is not
/// positive.
pub fn zero_price(leg: &ZeroPriceLeg) -> Result<Option<Decimal>> {
    if leg.maintenance.is_zero() || leg.size.is_zero() {
        return Ok(None);
    }
    let shift = div(
        mul(leg.own_maintenance, leg.equity, "zero price")?,
        mul(leg.size, leg.maintenance, "zero price")?,
        "zero price",
    )?;
    let price = match leg.direction {
        Direction::Long => sub(leg.mark, shift, "zero price")?,
        Direction::Short => add(leg.mark, shift, "zero price")?,
    };
    Ok((price > Decimal::ZERO).then_some(price))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::{MarginSchedule, Share};

    fn dec(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    /// The zero price keeps the leg's equity-to-maintenance ratio: closing
    /// one of two positions there leaves the ratio where it was (Lighter's
    /// docs, Liquidations & LLP).
    #[test]
    fn a_close_at_the_zero_price_keeps_the_ratio() {
        // Long 10 at 100 and short 5 at 200, 1.2 % each: 12 + 12 of
        // maintenance, equity 12 (ratio ½).
        let long = ZeroPriceLeg {
            direction: Direction::Long,
            mark: dec("100"),
            size: dec("10"),
            own_maintenance: dec("12"),
            equity: dec("12"),
            maintenance: dec("24"),
        };
        let px = zero_price(&long).unwrap().unwrap();
        assert_eq!(px, dec("99.4"));
        let equity = dec("12") + dec("10") * (px - dec("100"));
        assert_eq!(
            equity / dec("12"),
            dec("0.5"),
            "the short's 12 is all that remains"
        );
        let short = ZeroPriceLeg {
            direction: Direction::Short,
            mark: dec("200"),
            size: dec("5"),
            ..long
        };
        assert_eq!(zero_price(&short).unwrap(), Some(dec("201.2")));
        let flat = ZeroPriceLeg {
            maintenance: Decimal::ZERO,
            ..long
        };
        assert_eq!(zero_price(&flat).unwrap(), None, "no ratio to keep");
    }

    /// A tiered requirement is continuous at a tier boundary: the deduction
    /// makes both tiers agree there (20x then 10x above 10 000: 250 either
    /// side of the boundary).
    #[test]
    fn the_requirement_is_continuous_across_tiers() {
        let schedule = MarginSchedule::Tiered {
            maintenance: Share { num: 1, den: 2 },
        };
        let btc = crate::instrument::Instrument {
            name: "BTC".into(),
            sz_decimals: 5,
            price_decimals: None,
            max_leverage: 20,
            margin_table: None,
            fractions: None,
            isolation: crate::instrument::Isolation::Any,
            delisted: false,
            deployer_scale: None,
            growth_mode: false,
            fee_rates: None,
            liquidation_fee: None,
            minimums: None,
        };
        let tiers = schedule
            .tiers(&btc, &[(Decimal::ZERO, 20), (dec("10000"), 10)])
            .unwrap();
        let below = tiers[0].rate * dec("10000") - tiers[0].deduction;
        let at = maintenance_of(&tiers, dec("10000")).unwrap();
        assert_eq!(below, dec("250"));
        assert_eq!(at, dec("250"));
        assert_eq!(maintenance_of(&tiers, dec("20000")).unwrap(), dec("750"));
    }
}
