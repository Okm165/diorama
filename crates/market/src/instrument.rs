//! An instrument: what the engine knows about one market — its name, its
//! size scale, its leverage bounds and margin table, how it may be margined,
//! whether it still trades, and how its fees scale. A [`Registry`] is one
//! collateral scope's listing: its instruments and the token they margin
//! against. Each venue's adapter builds its registries from the venue's own
//! listing (Hyperliquid's `meta`, Lighter's `orderBookDetails`).
//!
//! The registry keeps the engine's three readings of a coin apart: no
//! registry yet (the market plane is warming), a registry without the coin
//! (unlisted: a permanent refusal), and a listed instrument.
use rust_decimal::Decimal;

/// One market as the engine margins and trades it.
#[derive(Debug, Clone, PartialEq)]
pub struct Instrument {
    /// The engine's key for the market (`scope:name`, the default scope
    /// unprefixed; see [`crate::scope`]).
    pub name: String,
    /// The decimals a size may carry.
    pub sz_decimals: u8,
    /// The most leverage a position may take (the bottom tier's, when the
    /// instrument has a table).
    pub max_leverage: u32,
    /// The leverage table `(lower bound of notional, max leverage)`, as the
    /// venue lists it (unsorted; `None`: the instrument has none).
    pub margin_table: Option<Vec<(Decimal, u32)>>,
    pub isolation: Isolation,
    /// Delisted: positions are settled and no new order is accepted.
    pub delisted: bool,
    /// The deployer's fee scale of a deployer-scaled market (`None`: the
    /// venue's own market, the base rates).
    pub deployer_scale: Option<Decimal>,
    /// A deployer-scaled market in growth mode (it pays the schedule's growth
    /// share of its scaled fee).
    pub growth_mode: bool,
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
