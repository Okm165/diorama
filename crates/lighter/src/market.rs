//! The Lighter venue's market as the engine reads it: one price plane (the
//! followed marks, index prices and books, with the scenario's owned values
//! on top), the registry of the followed perp markets, and USDC as the one
//! collateral. It is also the venue's side of the price authority: an asset
//! is the market Lighter lists under the asset's symbol, and a hold moves the
//! market's mark, index and book together, as Hyperliquid's does.
//!
//! The owned values and the scenario journal persist in the venue's own file
//! (the live values never do: a stale file would masquerade as fresh data).
use crate::error::Result;
use crate::listing::{Listing, USDC, USDC_DECIMALS};
use diorama_market::authority::PriceHolder;
use diorama_market::book::{Book, Consumption};
use diorama_market::hold::{Hold, JournalEntry};
use diorama_market::instrument::Registry;
use diorama_market::market::{Market, SpotPair, SpotToken};
use diorama_market::plane::{Overrides, PriceOverride, PricePlane};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError, RwLock};

/// What persists: the owned values and the journal.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Persisted {
    #[serde(default)]
    overrides: Overrides,
    #[serde(default)]
    journal: VecDeque<JournalEntry>,
}

const ARTIFACT: &str = "lighter market overrides";

/// The venue's market (see the module docs).
pub struct LighterMarket {
    plane: PricePlane,
    listing: RwLock<Option<(Listing, Registry)>>,
    followed: Vec<String>,
    store: Option<PathBuf>,
    persist_lock: Mutex<()>,
}

impl LighterMarket {
    /// The market resuming the owned values persisted at `path`.
    pub fn load(path: PathBuf, followed: Vec<String>) -> Result<Self> {
        let persisted = diorama_devnet::store::load::<Persisted>(&path, ARTIFACT)?.unwrap_or_default();
        Ok(Self {
            plane: PricePlane::new(persisted.overrides, persisted.journal),
            store: Some(path),
            ..Self::memory(followed)
        })
    }

    /// A market that persists nothing.
    #[must_use]
    pub fn memory(followed: Vec<String>) -> Self {
        Self {
            plane: PricePlane::default(),
            listing: RwLock::new(None),
            followed,
            store: None,
            persist_lock: Mutex::new(()),
        }
    }

    /// The markets whose books the venue keeps.
    #[must_use]
    pub fn followed(&self) -> &[String] {
        &self.followed
    }

    /// A new listing from the source.
    pub fn put_listing(&self, listing: Listing) {
        let registry = listing.registry(&self.followed);
        *self.listing.write().unwrap_or_else(PoisonError::into_inner) = Some((listing, registry));
    }

    /// The listing (`None` until the source has answered).
    #[must_use]
    pub fn listing(&self) -> Option<Listing> {
        self.listing
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|(listing, _)| listing.clone())
    }

    /// Hold `symbol` at `moved`: mark and index held, the book moved by the
    /// same ratio and owned with the hold's posture.
    pub fn hold_moved(&self, symbol: &str, moved: Decimal, hold: Hold) -> Result<()> {
        let now = crate::now_ms();
        let mark = self.plane.mark(symbol);
        let price = PriceOverride {
            mark: moved,
            oracle: moved,
        };
        let entry = self.plane.hold_price(symbol, price, hold, now);
        if let (Some(mark), Some(book)) = (mark, self.plane.book(symbol, now)) {
            self.plane.script_book(&shifted(book, moved / mark, now), true);
        }
        self.plane.record(entry);
        self.persist()
    }

    /// Hand `symbol`'s price and book back to the source.
    pub fn release(&self, symbol: &str) -> Result<()> {
        if let Some(entry) = self.plane.clear_price(symbol, crate::now_ms()) {
            self.plane.record(entry);
        }
        self.plane.clear_book(symbol);
        self.persist()
    }

    /// Write the owned values and the journal.
    fn persist(&self) -> Result<()> {
        let Some(path) = &self.store else {
            return Ok(());
        };
        let _serial = self.persist_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let persisted = Persisted {
            overrides: self.plane.overrides(),
            journal: self.plane.journal().into(),
        };
        diorama_devnet::store::save(path, &persisted, ARTIFACT)?;
        Ok(())
    }
}

/// The book with every level's price scaled by `ratio`, stamped `now`.
fn shifted(mut book: Book, ratio: Decimal, now: u64) -> Book {
    for side in &mut book.levels {
        for level in side {
            level.px *= ratio;
        }
    }
    book.time = now;
    book
}

impl Market for LighterMarket {
    fn plane(&self) -> &PricePlane {
        &self.plane
    }

    fn now_ms(&self) -> u64 {
        crate::now_ms()
    }

    fn registry_of(&self, scope: &str) -> Option<Registry> {
        if !scope.is_empty() {
            return None;
        }
        self.listing
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|(_, registry)| registry.clone())
    }

    fn collateral_token_of(&self, _scope: &str) -> u32 {
        USDC
    }

    fn collateral_tokens(&self) -> Vec<(String, u32)> {
        vec![(String::new(), USDC)]
    }

    fn token_name(&self, index: u32) -> Option<String> {
        (index == USDC).then(|| "USDC".to_string())
    }

    fn wei_decimals_of(&self, index: u32) -> Option<u32> {
        (index == USDC).then_some(USDC_DECIMALS)
    }

    /// Lighter's open-interest limits are not read: no cap refuses an order.
    fn open_interest_caps_of(&self, _scope: &str) -> Option<Vec<String>> {
        Some(Vec::new())
    }

    fn delisted_coins(&self) -> Vec<String> {
        self.registry_of("")
            .map(|r| r.instruments.into_iter().filter(|i| i.delisted).map(|i| i.name).collect())
            .unwrap_or_default()
    }

    fn all_coins(&self) -> Vec<String> {
        self.followed.clone()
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

    fn consume(&self, c: Consumption) -> diorama_market::Result<()> {
        self.plane.consume(c)?;
        self.persist().map_err(|e| core(&e))
    }
}

/// A venue fault as the core's.
fn core(fault: &crate::Error) -> diorama_market::Error {
    match fault {
        crate::Error::Market(inner) => inner.clone(),
        other => diorama_market::Error::Venue {
            reason: other.to_string(),
        },
    }
}

impl PriceHolder for LighterMarket {
    fn venue_name(&self) -> &str {
        crate::VENUE
    }

    /// Lighter lists an asset's perp under the asset's own symbol; only a
    /// followed market is held.
    fn instrument_of(&self, asset: &str) -> Option<String> {
        self.followed.iter().find(|s| *s == asset).cloned()
    }

    fn instrument_mark(&self, instrument: &str) -> Option<Decimal> {
        self.plane.mark(instrument)
    }

    fn hold_at(&self, instrument: &str, price: Decimal, hold: Hold) -> diorama_market::Result<()> {
        self.hold_moved(instrument, price, hold).map_err(|e| core(&e))
    }

    fn hand_back(&self, instrument: &str) -> diorama_market::Result<()> {
        self.release(instrument).map_err(|e| core(&e))
    }

    fn instrument_owned(&self, instrument: &str) -> bool {
        self.plane.market_is_owned(instrument, crate::now_ms())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use diorama_market::book::Level;
    use diorama_market::hold::Hold;
    use diorama_market::plane::Quote;

    /// A market quoting ETH at 100 with a book at 99 / 101.
    pub(crate) fn quoted() -> LighterMarket {
        let market = LighterMarket::memory(vec!["ETH".to_string()]);
        market.put_listing(crate::listing::tests::listing());
        let now = crate::now_ms();
        let px = Decimal::from(100);
        market.plane().put_quote("ETH", Quote { mark: px, oracle: px, funding: Decimal::ZERO }, now);
        let level = |px: i64| Level { px: Decimal::from(px), sz: Decimal::ONE, n: 1 };
        let book = Book { coin: "ETH".into(), time: now, levels: [vec![level(99)], vec![level(101)]], spread: None };
        market.plane().put_book(book, now);
        market
    }

    /// A hold moves the mark, the index and the book by one ratio, and the
    /// hand-back gives all three back; an unfollowed asset is not this
    /// venue's to hold.
    #[test]
    fn a_hold_moves_the_whole_market_and_the_hand_back_releases_it() {
        let market = quoted();
        market.hold_at("ETH", Decimal::from(80), Hold::owned("test", 1)).unwrap();
        assert_eq!(market.mark("ETH"), Some(Decimal::from(80)));
        assert_eq!(market.oracle("ETH"), Some(Decimal::from(80)));
        let book = market.book("ETH", crate::now_ms()).unwrap();
        assert_eq!(book.levels[0][0].px, "79.2".parse::<Decimal>().unwrap());
        assert!(market.instrument_owned("ETH"));
        market.hand_back("ETH").unwrap();
        assert_eq!(market.mark("ETH"), Some(Decimal::from(100)));
        assert!(!market.instrument_owned("ETH"));
        assert_eq!(market.instrument_of("BTC"), None);
        assert_eq!(market.plane().journal().len(), 2, "the hold and its release are journaled");
    }
}
