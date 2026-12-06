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

/// How a missing book side is seeded around the mark: the best level's
/// distance from the mark and the step between levels (basis points), the
/// number of levels, and each level's notional in USD. A deployment's values
/// (a config section), never per market: every market seeds from its own
/// mark, so one rule serves them all.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BookSeed {
    pub best_bps: u32,
    pub step_bps: u32,
    pub levels: u32,
    pub size_usd: Decimal,
}

impl Book {
    /// The book with every **empty** side filled around `mark` from `seed`:
    /// bids below the mark (best first, descending), asks above it (ascending),
    /// `seed.levels` a side, each at `seed.size_usd / px`. A side the source
    /// already carries is left untouched — the live depth is the venue's, the
    /// seed only stands in for a side it did not send (the live sim's
    /// one-sided ETH book). The result is the same [`Book`] the plane stores
    /// and the order lane trades against, so the served and executable books
    /// agree.
    #[must_use]
    pub fn seed_empty_sides(mut self, mark: Decimal, seed: &BookSeed) -> Book {
        if mark <= Decimal::ZERO || seed.levels == 0 || seed.size_usd <= Decimal::ZERO {
            return self;
        }
        if self.levels[0].is_empty() {
            self.levels[0] = seeded_side(mark, seed, false);
        }
        if self.levels[1].is_empty() {
            self.levels[1] = seeded_side(mark, seed, true);
        }
        self
    }
}

/// One seeded side: `levels` around `mark`, `best_bps` away from it and
/// `step_bps` apart, sized `size_usd / px`. Bids descend, asks ascend, so the
/// best level is first on both.
fn seeded_side(mark: Decimal, seed: &BookSeed, ask: bool) -> Vec<Level> {
    let ten_thousand = Decimal::from(10_000);
    let mut levels = Vec::with_capacity(seed.levels as usize);
    for i in 0..seed.levels {
        let bps = seed.best_bps.saturating_add(seed.step_bps.saturating_mul(i));
        let distance = Decimal::from(bps) / ten_thousand;
        let px = if ask {
            mark * (Decimal::ONE + distance)
        } else {
            mark * (Decimal::ONE - distance)
        };
        if px <= Decimal::ZERO {
            continue;
        }
        levels.push(Level {
            px,
            sz: seed.size_usd / px,
            n: 1,
        });
    }
    levels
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

    /// An empty side is seeded around the mark, best first, and a side the
    /// source sent is left untouched; both empty seeds both.
    #[test]
    fn an_empty_side_is_seeded_around_the_mark() {
        let seed = BookSeed {
            best_bps: 10,
            step_bps: 10,
            levels: 3,
            size_usd: Decimal::from(1_000),
        };
        let one_sided = Book {
            coin: "ETH".into(),
            time: 1,
            levels: [Vec::new(), vec![level(101, 5)]],
            spread: None,
        };
        let seeded = one_sided.clone().seed_empty_sides(Decimal::from(100), &seed);
        assert_eq!(seeded.levels[0].len(), 3);
        assert_eq!(seeded.levels[1], vec![level(101, 5)], "the source's ask stays");
        assert!(
            seeded.levels[0].windows(2).all(|w| w[0].px > w[1].px),
            "bids descend"
        );
        assert_eq!(seeded.levels[0][0].px, "99.9".parse::<Decimal>().unwrap());
        let empty = Book {
            levels: [Vec::new(), Vec::new()],
            ..one_sided
        };
        let seeded = empty.seed_empty_sides(Decimal::from(100), &seed);
        assert_eq!(seeded.levels[0].len(), 3);
        assert_eq!(seeded.levels[1].len(), 3);
        assert!(seeded.levels[0][0].px < Decimal::from(100));
        assert!(seeded.levels[1][0].px > Decimal::from(100));
        assert!(
            seeded.levels[1].windows(2).all(|w| w[0].px < w[1].px),
            "asks ascend"
        );
    }
}
