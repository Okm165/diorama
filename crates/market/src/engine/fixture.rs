//! A venue with no live source, for the engine's own tests: one scope's
//! registry, a price plane the test quotes into, and a fixed clock. Any
//! venue's rules run over it; it names none.
use crate::book::{Book, Consumption, Level};
use crate::instrument::{Fractions, Instrument, Isolation, Registry};
use crate::market::{Market, SpotPair, SpotToken};
use crate::plane::{PricePlane, Quote};
use crate::Result;
use rust_decimal::Decimal;

/// The fixed instant every read is made at.
pub const NOW: u64 = 1_700_000_000_000;

/// The engine's clock under the fixture.
pub fn clock() -> u64 {
    NOW
}

/// The fixture's market (see the module docs).
pub struct Fixture {
    plane: PricePlane,
    registry: Registry,
}

impl Fixture {
    pub fn new(instruments: Vec<Instrument>) -> Self {
        Self {
            plane: PricePlane::default(),
            registry: Registry {
                instruments,
                collateral_token: 0,
            },
        }
    }

    /// Quote `coin` at `px` (mark and oracle) with a deep book `half` either
    /// side of it.
    pub fn quote(&self, coin: &str, px: &str, half: &str) {
        let (px, half) = (dec(px), dec(half));
        let quote = Quote {
            mark: px,
            oracle: px,
            funding: Decimal::ZERO,
        };
        self.plane.put_quote(coin, quote, NOW);
        let level = |px: Decimal| Level {
            px,
            sz: dec("1000000"),
            n: 1,
        };
        let book = Book {
            coin: coin.into(),
            time: NOW,
            levels: [vec![level(px - half)], vec![level(px + half)]],
            spread: None,
            clocks: None,
        };
        self.plane.put_book(book, NOW);
    }
}

/// A market margined by fractions: `[default initial, least initial,
/// maintenance, close-out]`.
pub fn fractions_market(name: &str, fractions: [&str; 4]) -> Instrument {
    let [default_initial, initial, maintenance, close_out] = fractions.map(dec);
    let fractions = Fractions {
        default_initial,
        initial,
        maintenance,
        close_out,
    };
    Instrument {
        name: name.into(),
        sz_decimals: 4,
        price_decimals: Some(2),
        max_leverage: fractions.tier(name).map_or(1, |tier| tier.max_leverage),
        margin_table: None,
        fractions: Some(fractions),
        isolation: Isolation::Any,
        delisted: false,
        deployer_scale: None,
        growth_mode: false,
        fee_rates: None,
        liquidation_fee: None,
        minimums: None,
    }
}

pub fn dec(text: &str) -> Decimal {
    text.parse().expect("a decimal literal")
}

impl Market for Fixture {
    fn plane(&self) -> &PricePlane {
        &self.plane
    }

    fn now_ms(&self) -> u64 {
        NOW
    }

    fn registry_of(&self, scope: &str) -> Option<Registry> {
        scope.is_empty().then(|| self.registry.clone())
    }

    fn collateral_token_of(&self, _scope: &str) -> u32 {
        0
    }

    fn collateral_tokens(&self) -> Vec<(String, u32)> {
        vec![(String::new(), 0)]
    }

    fn token_name(&self, index: u32) -> Option<String> {
        (index == 0).then(|| "USDC".into())
    }

    fn wei_decimals_of(&self, index: u32) -> Option<u32> {
        (index == 0).then_some(6)
    }

    fn open_interest_caps_of(&self, _scope: &str) -> Option<Vec<String>> {
        Some(Vec::new())
    }

    fn delisted_coins(&self) -> Vec<String> {
        Vec::new()
    }

    fn all_coins(&self) -> Vec<String> {
        self.registry
            .instruments
            .iter()
            .map(|i| i.name.clone())
            .collect()
    }

    fn spot_pair(&self, _coin: &str) -> Option<SpotPair> {
        None
    }

    fn spot_token(&self, _index: u32) -> Option<SpotToken> {
        None
    }

    fn token_of(&self, _coin: &str) -> Option<u32> {
        None
    }

    fn consume(&self, c: Consumption) -> Result<()> {
        self.plane.consume(c)
    }
}
