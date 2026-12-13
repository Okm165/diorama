//! An order book as the engine reads it: two sides of price levels (bids
//! first, best first), each with its size and order count, and the record of
//! what the engine's own orders took from a level ([`Consumption`] — the
//! copy-on-write analogue: the engine owns the sizes it took, the live feed
//! keeps refreshing every other level).
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// One book: `levels[0]` the bids, `levels[1]` the asks, best first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Book {
    pub coin: String,
    /// The instant the book describes (its last update; a scripted book is
    /// stamped when it is served).
    pub time: u64,
    pub levels: [Vec<Level>; 2],
    /// The venue's quoted spread, when it publishes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spread: Option<Decimal>,
    /// The venue's own clocks for the book, when it states them with it
    /// ([`VenueClocks`]); `time` above stays the holder's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clocks: Option<VenueClocks>,
}

/// The clocks a venue states with a book, kept as received and in the
/// venue's own units (its adapter names them): they travel with the book's
/// content wherever it is held or queued, so what is served can carry the
/// venue's own word for how old that content is, apart from when the sim
/// received it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VenueClocks {
    /// When the venue last changed the book's content.
    pub updated: u64,
    /// When the venue sent the push that carried it.
    pub sent: u64,
}

/// One price level: its price, the size resting there and how many orders.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Level {
    pub px: Decimal,
    pub sz: Decimal,
    pub n: u64,
}

/// One consumed book level (per-level ownership + consumption deltas).
/// Level-scoped: a live update that no longer carries the price prunes it
/// (pruned, never re-owned); the mark is never moved by a consumption.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Consumption {
    pub coin: String,
    /// The book side: 0 = bids, 1 = asks (the order of [`Book::levels`]).
    pub side: u8,
    pub price: Decimal,
    /// The size the engine took at this level (summed across orders).
    pub size: Decimal,
}

/// The book's staleness for a freshness gate: a scripted book's present is
/// never stale; a coin whose live base has not landed yet is warming (a
/// different fault — absence, not staleness); a live book is fresh within
/// the window or stale past it, carrying its age.
#[derive(Debug, PartialEq, Eq)]
pub enum BookAge {
    Scripted,
    Warming,
    Fresh,
    Stale(u64),
}

/// The served book: the base book minus the consumed sizes — level-scoped, so
/// a level the engine never touched serves the live size verbatim. A fully
/// consumed level leaves the book (a served book never carries a zero size);
/// the order count `n` stays the live level's (a consumption takes size, not
/// orders).
#[must_use]
pub fn apply_consumptions(mut book: Book, consumptions: &[Consumption]) -> Book {
    for side in 0..2usize {
        for level in &mut book.levels[side] {
            let taken: Decimal = consumptions
                .iter()
                .filter(|c| {
                    c.coin == book.coin && usize::from(c.side) == side && c.price == level.px
                })
                .map(|c| c.size)
                .sum();
            if taken > Decimal::ZERO {
                level.sz = (level.sz - taken).max(Decimal::ZERO);
            }
        }
        book.levels[side].retain(|l| l.sz > Decimal::ZERO);
    }
    book
}

#[cfg(test)]
mod tests {
    use super::*;

    fn level(px: i64, sz: i64) -> Level {
        Level {
            px: Decimal::from(px),
            sz: Decimal::from(sz),
            n: 1,
        }
    }

    /// A consumption takes size from its own level only, and a level taken
    /// whole leaves the served book.
    #[test]
    fn a_consumption_takes_size_from_its_level_only() {
        let book = Book {
            coin: "ETH".into(),
            time: 1,
            levels: [vec![level(99, 5), level(98, 5)], vec![level(101, 5)]],
            spread: None,
            clocks: None,
        };
        let taken = [
            Consumption {
                coin: "ETH".into(),
                side: 0,
                price: Decimal::from(99),
                size: Decimal::from(5),
            },
            Consumption {
                coin: "ETH".into(),
                side: 1,
                price: Decimal::from(101),
                size: Decimal::from(2),
            },
        ];
        let served = apply_consumptions(book, &taken);
        assert_eq!(served.levels[0], vec![level(98, 5)]);
        assert_eq!(served.levels[1], vec![level(101, 3)]);
    }
}
