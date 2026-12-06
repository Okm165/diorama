//! An instrument: what the engine knows about one market — its name, its
//! size scale, its leverage bounds and margin table or margin fractions, how
//! it may be margined, whether it still trades, and how its fees scale. A
//! [`Registry`] is one
//! collateral scope's listing: its instruments and the token they margin
//! against. Each venue's adapter builds its registries from the venue's own
//! listing (Hyperliquid's `meta`, Lighter's `orderBookDetails`).
//!
//! The registry keeps the engine's three readings of a coin apart: no
//! registry yet (the market plane is warming), a registry without the coin
//! (unlisted: a permanent refusal), and a listed instrument.
use crate::margin::MaintenanceTier;
use crate::money::div;
use crate::rules::Rates;
use crate::{Error, Result};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;

/// One market as the engine margins and trades it.
#[derive(Debug, Clone, PartialEq)]
pub struct Instrument {
    /// The engine's key for the market (`scope:name`, the default scope
    /// unprefixed; see [`crate::scope`]).
    pub name: String,
    /// The decimals a size may carry.
    pub sz_decimals: u8,
    /// The decimals a price may carry when the market lists its own
    /// (Lighter's `price_decimals`); `None`: the venue's significant-figure
    /// rule decides ([`crate::engine::validate::validate_tick_lot`]).
    pub price_decimals: Option<u8>,
    /// The most leverage a position may take (the bottom tier's, when the
    /// instrument has a table).
    pub max_leverage: u32,
    /// The leverage table `(lower bound of notional, max leverage)`, as the
    /// venue lists it (unsorted; `None`: the instrument has none).
    pub margin_table: Option<Vec<(Decimal, u32)>>,
    /// The market's own margin fractions, read by a
    /// [`crate::rules::MarginSchedule::Fractions`] venue (`None`: the venue
    /// margins by leverage table).
    pub fractions: Option<Fractions>,
    pub isolation: Isolation,
    /// Delisted: positions are settled and no new order is accepted.
    pub delisted: bool,
    /// The deployer's fee scale of a deployer-scaled market (`None`: the
    /// venue's own market, the base rates).
    pub deployer_scale: Option<Decimal>,
    /// A deployer-scaled market in growth mode (it pays the schedule's growth
    /// share of its scaled fee).
    pub growth_mode: bool,
    /// The market's own taker and maker rates when its listing names them
    /// (Lighter's per-market `taker_fee`/`maker_fee`); `None`: the venue's
    /// schedule decides ([`crate::engine::order::perp_rates`]).
    pub fee_rates: Option<Rates>,
    /// The market's own liquidation fee, as the cap of the improvement a
    /// close may pay (Lighter's per-market `liquidation_fee`, in percent;
    /// MKR lists 0). `None`: the ladder's fee applies.
    pub liquidation_fee: Option<Decimal>,
    /// The least an order that may rest carries, when the market lists it
    /// (Lighter's per-market minimums); read under the venue's
    /// [`crate::rules::Admission`]. `None`: no listed minimum.
    pub minimums: Option<Minimums>,
}

/// A market's least order: its size and its value at its price (Lighter's
/// `min_base_amount` and `min_quote_amount`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Minimums {
    pub base: Decimal,
    pub quote: Decimal,
}

/// One market's margin requirements as fractions of its notional (Lighter's
/// `orderBookDetails`: `default_initial_margin_fraction`,
/// `min_initial_margin_fraction`, `maintenance_margin_fraction`,
/// `closeout_margin_fraction`; docs.lighter.xyz, Liquidations & LLP:
/// `C_i < M_i < I_i`). The initial fraction a position pays is the larger of
/// the account's setting and `initial`; `default_initial` is the setting of
/// an account that made none.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fractions {
    pub default_initial: Decimal,
    /// The smallest initial fraction the market allows (its max leverage).
    pub initial: Decimal,
    pub maintenance: Decimal,
    pub close_out: Decimal,
}

impl Fractions {
    /// The one flat tier: the maintenance fraction as the rate, no
    /// deduction, and the max leverage the initial fraction allows.
    pub fn tier(&self, coin: &str) -> Result<MaintenanceTier> {
        Ok(MaintenanceTier {
            lower_bound: Decimal::ZERO,
            max_leverage: leverage_of(coin, self.initial)?,
            rate: self.maintenance,
            deduction: Decimal::ZERO,
        })
    }

    /// The leverage of an account that set none: what the default initial
    /// fraction allows.
    pub fn default_leverage(&self, coin: &str) -> Result<u32> {
        leverage_of(coin, self.default_initial)
    }
}

/// The leverage an initial fraction in `(0, 1]` allows (`⌊1 / fraction⌋`); any
/// other fraction is a named refusal, never a leverage read from nothing.
fn leverage_of(coin: &str, fraction: Decimal) -> Result<u32> {
    if fraction <= Decimal::ZERO || fraction > Decimal::ONE {
        return Err(Error::NotFound {
            what: format!("an initial margin fraction in (0, 1] for `{coin}`"),
        });
    }
    div(Decimal::ONE, fraction, "max leverage")?
        .floor()
        .to_u32()
        .ok_or(Error::Overflow {
            what: "max leverage",
        })
}

/// How an instrument may be margined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Isolation {
    /// Cross or isolated, the account's choice.
    Any,
    /// Isolated only; its margin may be moved by hand.
    IsolatedOnly,
    /// Isolated only, and its margin cannot be removed: it is released in
    /// proportion as the position closes.
    Strict,
}

impl Isolation {
    /// Only isolated margin is allowed.
    #[must_use]
    pub fn isolated_only(self) -> bool {
        matches!(self, Isolation::IsolatedOnly | Isolation::Strict)
    }

    /// The margin cannot be removed by hand.
    #[must_use]
    pub fn strict(self) -> bool {
        matches!(self, Isolation::Strict)
    }
}

/// One collateral scope's listing.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Registry {
    pub instruments: Vec<Instrument>,
    /// The spot token the scope's ledgers are denominated in.
    pub collateral_token: u32,
}

impl Registry {
    /// The listed instrument named `name` (the first, if a listing repeats a
    /// name).
    #[must_use]
    pub fn instrument(&self, name: &str) -> Option<&Instrument> {
        self.instruments.iter().find(|i| i.name == name)
    }

    /// The instrument's leverage table (`None`: unlisted, or no table).
    #[must_use]
    pub fn margin_table(&self, name: &str) -> Option<&[(Decimal, u32)]> {
        self.instrument(name)?.margin_table.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Strict isolation is isolated-only; the other two readings differ.
    #[test]
    fn strict_isolation_is_isolated_only() {
        assert!(Isolation::Strict.isolated_only() && Isolation::Strict.strict());
        assert!(Isolation::IsolatedOnly.isolated_only() && !Isolation::IsolatedOnly.strict());
        assert!(!Isolation::Any.isolated_only() && !Isolation::Any.strict());
    }
}
