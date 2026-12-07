//! Hyperliquid's side of the market core's price authority
//! (`diorama_market::authority`): the venue names an asset's perp by the
//! asset's own name (a builder dex's `dex:COIN` included), and a hold is the
//! one the control routes always made — the mark and oracle held, the book
//! moved by the price's ratio and owned with the hold's posture, both
//! persisted with the feed.
use super::MarketFeed;
use crate::wire::L2Book;
use diorama_market::authority::PriceHolder;
use diorama_market::hold::Hold;
use diorama_market::plane::PriceOverride;
use rust_decimal::Decimal;

/// The venue's name in a request that names one.
pub const VENUE: &str = "hyperliquid";

impl MarketFeed {
    /// Hold `coin` at `moved`: mark, oracle and the whole book, with the
    /// hold's provenance. A price move owns the **whole perp market**, not
    /// only the mark/oracle. The liquidation lane closes a position against
    /// the book, so leaving the book at the old price let a 55% rally
    /// liquidate a short at the pre-shock price: the account value was
    /// unchanged and the product saw a vanished hedge with intact cash
    /// (measured 2026-10-29, the `0xde2c` 55% rally). Every level shifts by
    /// the same mark ratio, preserving the book's own basis to the mark;
    /// `basis-widen`/`basis-tighten` remain the book-only moves.
    pub(crate) fn hold_moved(&self, coin: &str, moved: Decimal, hold: Hold) -> crate::Result<()> {
        let mark = self.mark(coin);
        let price = PriceOverride {
            mark: moved,
            oracle: moved,
        };
        self.hold_price(coin, price, hold)?;
        let (Some(mark), Some(book)) = (mark, self.book(coin, crate::now_ms())) else {
            return Ok(());
        };
        self.own_move_book(&shifted(book, moved / mark))
    }
}

/// The book with every level's price scaled by `ratio`, stamped now.
fn shifted(mut book: L2Book, ratio: Decimal) -> L2Book {
    for side in &mut book.levels {
        for level in side {
            level.px *= ratio;
        }
    }
    book.time = crate::now_ms();
    book
}

/// A venue fault as the core's.
fn core(fault: &crate::Error) -> diorama_market::Error {
    diorama_market::Error::Venue {
        reason: fault.to_string(),
    }
}

impl PriceHolder for MarketFeed {
    fn venue_name(&self) -> &str {
        VENUE
    }

    fn instrument_of(&self, asset: &str) -> Option<String> {
        Some(asset.to_string())
    }

    fn instrument_mark(&self, instrument: &str) -> Option<Decimal> {
        self.mark(instrument)
    }

    fn hold_at(&self, instrument: &str, price: Decimal, hold: Hold) -> diorama_market::Result<()> {
        self.hold_moved(instrument, price, hold).map_err(|e| core(&e))
    }

    /// The move owned the book with the price (the 2026-10-29 rally lesson);
    /// the hand-back releases both. Leaving the book scripted after a
    /// hand-back made every venue quote for the coin refuse with the
    /// scenario-owned error until a second control cleared it (measured
    /// 2026-11-20: the LIQ-01 crash handed back, the HYPE book stayed owned,
    /// and MX-09's create refused on it).
    fn hand_back(&self, instrument: &str) -> diorama_market::Result<()> {
        self.clear_price(instrument).map_err(|e| core(&e))?;
        self.clear_book(instrument).map_err(|e| core(&e))
    }

    fn instrument_owned(&self, instrument: &str) -> bool {
        self.market_is_owned(instrument)
    }
}
