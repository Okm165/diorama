//! A funding rate derived from the book's premium over the index (Lighter's
//! docs, Funding: <https://docs.lighter.xyz/trading/funding>). Once a minute
//! the premium is sampled from the impact prices,
//! `(max(0, impact_bid − index) − max(0, index − impact_ask)) / index`; at
//! the hour the samples' average, scaled by the market's premium multiplier,
//! is pulled towards the interest rate by the small clamp, bounded by the big
//! clamp and divided by 8:
//!
//! ```text
//! premium   = average(premium_t) × multiplier
//! small     = small_clamp × multiplier
//! clamped   = premium + clamp(interest − premium, −small, +small)
//! rate      = clamp(clamped, −big_clamp, +big_clamp) / 8
//! ```
//!
//! The rate is per hour, and a position pays `−size × index × rate` at the
//! boundary (the engine's funding lane). The docs do not give the impact
//! notional the impact prices are taken at: it is the caller's
//! ([`impact_price`]). Pure: the caller samples on its own clock.
use crate::book::Level;
use crate::money::{add, div, mul, sub};
use crate::Result;
use rust_decimal::Decimal;

/// One market's funding parameters, as fractions (Lighter's
/// `orderBookDetails`: `base_interest_rate`, `funding_clamp_small`,
/// `funding_clamp_big` in percent; `funding_premium_multiplier` in
/// hundredths).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PremiumRule {
    pub interest: Decimal,
    pub small_clamp: Decimal,
    pub big_clamp: Decimal,
    pub multiplier: Decimal,
}

/// What the hour's premium is divided by: the docs spread it over 8 hours.
const SPREAD_HOURS: u32 = 8;

impl PremiumRule {
    /// The hourly rate of an average premium (see the module docs).
    pub fn rate(&self, average: Decimal) -> Result<Decimal> {
        let premium = mul(average, self.multiplier, "funding premium")?;
        let small = mul(self.small_clamp, self.multiplier, "funding small clamp")?;
        let pull = sub(self.interest, premium, "funding pull")?.clamp(-small, small);
        let clamped = add(premium, pull, "funding premium")?;
        let bounded = clamped.clamp(-self.big_clamp, self.big_clamp);
        div(bounded, Decimal::from(SPREAD_HOURS), "funding rate")
    }
}

/// One sample's premium from the impact prices and the index (`None`: a
/// side too thin to fill the impact notional, or no index).
pub fn premium(impact_bid: Decimal, impact_ask: Decimal, index: Decimal) -> Result<Option<Decimal>> {
    if index <= Decimal::ZERO {
        return Ok(None);
    }
    let above = sub(impact_bid, index, "funding premium")?.max(Decimal::ZERO);
    let below = sub(index, impact_ask, "funding premium")?.max(Decimal::ZERO);
    Ok(Some(div(sub(above, below, "funding premium")?, index, "funding premium")?))
}

/// The average price at which `notional` fills against one side of a book,
/// best level first (`None` when the side holds less than `notional`).
pub fn impact_price(side: &[Level], notional: Decimal) -> Result<Option<Decimal>> {
    let (mut left, mut units) = (notional, Decimal::ZERO);
    for level in side {
        if left <= Decimal::ZERO {
            break;
        }
        let value = mul(level.px, level.sz, "impact value")?;
        let take = left.min(value);
        units = add(units, div(take, level.px, "impact size")?, "impact size")?;
        left = sub(left, take, "impact value")?;
    }
    if left > Decimal::ZERO || units.is_zero() {
        return Ok(None);
    }
    Ok(Some(div(notional, units, "impact price")?))
}

/// The premium samples of the hour in progress: the running average the
/// rate is read from, restarted at each hour boundary.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PremiumWindow {
    hour: u64,
    sum: Decimal,
    count: u32,
}

/// One hour in milliseconds.
const HOUR_MS: u64 = 3_600_000;

impl PremiumWindow {
    /// Add the sample taken at `at_ms`; a sample from a later hour starts
    /// that hour's window.
    pub fn sample(&mut self, at_ms: u64, premium: Decimal) -> Result<()> {
        let hour = at_ms / HOUR_MS;
        if hour != self.hour {
            *self = Self {
                hour,
                ..Self::default()
            };
        }
        self.sum = add(self.sum, premium, "premium sum")?;
        self.count = self.count.saturating_add(1);
        Ok(())
    }

    /// The hour's average so far (`None` before its first sample).
    pub fn average(&self) -> Result<Option<Decimal>> {
        if self.count == 0 {
            return Ok(None);
        }
        Ok(Some(div(self.sum, Decimal::from(self.count), "premium average")?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dec(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    /// Lighter's crypto defaults: 0.01 % interest, 0.05 % and 4 % clamps.
    fn crypto(multiplier: &str) -> PremiumRule {
        PremiumRule {
            interest: dec("0.0001"),
            small_clamp: dec("0.0005"),
            big_clamp: dec("0.04"),
            multiplier: dec(multiplier),
        }
    }

    /// The docs' example: a 0.1 % premium on a crypto market pays
    /// 0.00625 % an hour; a premium within the small clamp of the interest
    /// pays the interest over 8; the big clamp bounds a wild one at 0.5 %.
    #[test]
    fn the_rate_follows_the_docs_example_and_its_clamps() {
        assert_eq!(crypto("1").rate(dec("0.001")).unwrap(), dec("0.0000625"));
        assert_eq!(crypto("1").rate(dec("0.0003")).unwrap(), dec("0.0000125"));
        assert_eq!(crypto("1").rate(dec("0.5")).unwrap(), dec("0.005"));
        assert_eq!(crypto("1").rate(dec("-0.5")).unwrap(), dec("-0.005"));
        // An RWA market (½) halves the premium and the small clamp.
        assert_eq!(crypto("0.5").rate(dec("0.001")).unwrap(), dec("0.00003125"));
    }

    /// The premium is zero while the index sits between the impact prices,
    /// and the side that crosses it sets its sign.
    #[test]
    fn the_premium_is_the_impact_prices_crossing_of_the_index() {
        assert_eq!(premium(dec("99"), dec("101"), dec("100")).unwrap(), Some(Decimal::ZERO));
        assert_eq!(premium(dec("100.1"), dec("100.3"), dec("100")).unwrap(), Some(dec("0.001")));
        assert_eq!(premium(dec("99.5"), dec("99.8"), dec("100")).unwrap(), Some(dec("-0.002")));
    }

    /// The impact price walks the side best first; a side too thin for the
    /// notional has none.
    #[test]
    fn the_impact_price_walks_the_side() {
        let level = |px: &str, sz: &str| Level {
            px: dec(px),
            sz: dec(sz),
            n: 1,
        };
        let asks = [level("100", "1"), level("110", "1")];
        assert_eq!(impact_price(&asks, dec("100")).unwrap(), Some(dec("100")));
        // 100 at 100 and 110 at 110: 2 units for 210.
        assert_eq!(impact_price(&asks, dec("210")).unwrap(), Some(dec("105")));
        assert_eq!(impact_price(&asks, dec("211")).unwrap(), None);
    }

    /// The window averages the hour's samples and restarts at the boundary.
    #[test]
    fn the_window_averages_one_hour() {
        let mut window = PremiumWindow::default();
        window.sample(HOUR_MS, dec("0.001")).unwrap();
        window.sample(HOUR_MS + 60_000, dec("0.003")).unwrap();
        assert_eq!(window.average().unwrap(), Some(dec("0.002")));
        window.sample(2 * HOUR_MS, dec("0.0005")).unwrap();
        assert_eq!(window.average().unwrap(), Some(dec("0.0005")));
    }
}
