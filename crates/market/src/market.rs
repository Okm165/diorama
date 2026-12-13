//! A venue's market as the engine reads it: its price plane, its listing
//! (instrument registries per collateral scope, spot pairs and tokens, the
//! collateral tokens, open-interest caps) and the one write the engine makes
//! back (a consumed book level). Each venue's adapter implements [`Market`]
//! over what its live source follows; the engine never learns which venue it
//! reads. Reads that depend on time take `now_ms`: the core reads no clock.
use crate::book::{Book, BookAge, Consumption};
use crate::instrument::Registry;
use crate::plane::{PricePlane, Prices};
use crate::scope::scope_of;
use crate::Result;
use rust_decimal::Decimal;

/// One spot pair: its name (the engine's key) and its `[base, quote]`
/// tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotPair {
    pub name: String,
    pub tokens: [u32; 2],
}

/// A spot token as a balance row keys it: its index and its name, the two
/// that always travel together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenRef<'a> {
    pub index: u32,
    pub coin: &'a str,
}

/// One spot token: its name, its index, and its size and amount decimals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotToken {
    pub name: String,
    pub index: u32,
    /// The decimals an order size may carry.
    pub sz_decimals: u8,
    /// The decimals an amount of the token is held in.
    pub wei_decimals: u8,
}

/// One venue's market (see the module docs).
pub trait Market: Send + Sync {
    /// The venue's price plane.
    fn plane(&self) -> &PricePlane;

    /// The time the venue's values are read at (ms since the epoch): the
    /// adapter's clock, handed to the engine with its market.
    fn now_ms(&self) -> u64;

    /// One scope's registry (`""` = the default scope); `None` until it has
    /// landed.
    fn registry_of(&self, scope: &str) -> Option<Registry>;

    /// The token a scope's ledgers are denominated in.
    fn collateral_token_of(&self, scope: &str) -> u32;

    /// Every listed scope with its collateral token.
    fn collateral_tokens(&self) -> Vec<(String, u32)>;

    /// A spot token's name (`None` when the registry does not know it).
    fn token_name(&self, index: u32) -> Option<String>;

    /// The decimals an amount of the token is held in.
    fn wei_decimals_of(&self, index: u32) -> Option<u32>;

    /// One scope's open-interest cap list (`None` = not answered yet: the
    /// order lane refuses an increasing order rather than read "no caps").
    fn open_interest_caps_of(&self, scope: &str) -> Option<Vec<String>>;

    /// The delisted instruments (their positions settle).
    fn delisted_coins(&self) -> Vec<String>;

    /// Every instrument the venue lists or quotes.
    fn all_coins(&self) -> Vec<String>;

    /// The spot pair named `coin` (`None` = not a spot market).
    fn spot_pair(&self, coin: &str) -> Option<SpotPair>;

    /// The spot token at `index`.
    fn spot_token(&self, index: u32) -> Option<SpotToken>;

    /// The index of the spot token named `coin`.
    fn token_of(&self, coin: &str) -> Option<u32>;

    /// Record a level the engine's order took (the adapter persists it).
    fn consume(&self, c: Consumption) -> Result<()>;

    /// The registry a per-coin lookup resolves `coin` against: its scope's
    /// whether or not it lists the coin (an unknown coin of a known scope is
    /// unlisted, never warming), the default scope's when the coin's scope
    /// has not landed. `None` only while no registry has landed.
    fn registry_for_lookup(&self, coin: &str) -> Option<Registry> {
        self.registry_of(scope_of(coin))
            .or_else(|| self.registry_of(""))
    }

    /// The registry of `coin`'s scope when it lists the coin.
    fn registry_for_coin(&self, coin: &str) -> Option<Registry> {
        self.registry_of(scope_of(coin))
            .filter(|registry| registry.instrument(coin).is_some())
    }

    /// The name of the token a coin's fees are paid in (its scope's
    /// collateral).
    fn fee_token_of_coin(&self, coin: &str) -> String {
        let token = self.collateral_token_of(scope_of(coin));
        self.token_name(token).unwrap_or_else(|| token.to_string())
    }

    // The reads below forward to the plane and stay provided: every
    // implementation (both venues, the engine's fixture) answers them from
    // its plane unchanged, and the engine, which holds only `&dyn Market`,
    // reads them here; an implementation must not override one, because
    // `Arc<M>` forwards only the required methods above.

    /// The coin's mark (an owned price wins).
    fn mark(&self, coin: &str) -> Option<Decimal> {
        self.plane().mark(coin)
    }

    /// The coin's mark, or `fallback` when none has landed.
    fn mark_or(&self, coin: &str, fallback: Decimal) -> Decimal {
        self.plane().mark_or(coin, fallback)
    }

    /// The coin's oracle.
    fn oracle(&self, coin: &str) -> Option<Decimal> {
        self.plane().oracle(coin)
    }

    /// The prices the engine prices a coin from.
    fn required_prices(&self, coin: &str) -> Option<Prices> {
        self.plane().required_prices(coin)
    }

    /// The coin's published funding rate at `now_ms`.
    fn funding(&self, coin: &str, now_ms: u64) -> Option<Decimal> {
        self.plane().funding(coin, now_ms)
    }

    /// The live funding rate in force at `boundary_ms`.
    fn funding_at(&self, coin: &str, boundary_ms: u64) -> Option<Decimal> {
        self.plane().funding_at(coin, boundary_ms)
    }

    /// Whether a price input of `coin` is scenario-owned at `now_ms`.
    fn market_is_owned(&self, coin: &str, now_ms: u64) -> bool {
        self.plane().market_is_owned(coin, now_ms)
    }

    /// Whether `coin`'s funding rate is owned at `now_ms`.
    fn funding_is_owned(&self, coin: &str, now_ms: u64) -> bool {
        self.plane().funding_is_owned(coin, now_ms)
    }

    /// The coin's served book at `now_ms`.
    fn book(&self, coin: &str, now_ms: u64) -> Option<Book> {
        self.plane().book(coin, now_ms)
    }

    /// The served book's age at `now_ms`.
    fn book_age(&self, coin: &str, now_ms: u64, max_ms: u64) -> BookAge {
        self.plane().book_age(coin, now_ms, max_ms)
    }
}

/// A shared market is the market: every read forwards.
impl<M: Market + ?Sized> Market for std::sync::Arc<M> {
    fn plane(&self) -> &PricePlane {
        (**self).plane()
    }

    fn now_ms(&self) -> u64 {
        (**self).now_ms()
    }

    fn registry_of(&self, scope: &str) -> Option<Registry> {
        (**self).registry_of(scope)
    }

    fn collateral_token_of(&self, scope: &str) -> u32 {
        (**self).collateral_token_of(scope)
    }

    fn collateral_tokens(&self) -> Vec<(String, u32)> {
        (**self).collateral_tokens()
    }

    fn token_name(&self, index: u32) -> Option<String> {
        (**self).token_name(index)
    }

    fn wei_decimals_of(&self, index: u32) -> Option<u32> {
        (**self).wei_decimals_of(index)
    }

    fn open_interest_caps_of(&self, scope: &str) -> Option<Vec<String>> {
        (**self).open_interest_caps_of(scope)
    }

    fn delisted_coins(&self) -> Vec<String> {
        (**self).delisted_coins()
    }

    fn all_coins(&self) -> Vec<String> {
        (**self).all_coins()
    }

    fn spot_pair(&self, coin: &str) -> Option<SpotPair> {
        (**self).spot_pair(coin)
    }

    fn spot_token(&self, index: u32) -> Option<SpotToken> {
        (**self).spot_token(index)
    }

    fn token_of(&self, coin: &str) -> Option<u32> {
        (**self).token_of(coin)
    }

    fn consume(&self, c: Consumption) -> Result<()> {
        (**self).consume(c)
    }
}
