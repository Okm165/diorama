//! Laws of the mirror moment: a held plane shows nothing newer than its
//! moment, lands what it releases fresh, and leaves owned values and an
//! unheld plane as they were.
use super::*;
use crate::book::{BookAge, Level};
use crate::hold::Hold;
use crate::plane::{PriceOverride, PricePlane, Quote};

fn quote(mark: i64) -> Quote {
    Quote {
        mark: Decimal::from(mark),
        oracle: Decimal::from(mark),
        funding: Decimal::new(125, 7),
    }
}

fn book(coin: &str, px: i64) -> Book {
    Book {
        coin: coin.into(),
        time: 0,
        levels: [vec![Level { px: Decimal::from(px), sz: Decimal::ONE, n: 1 }], vec![]],
        spread: None,
        clocks: None,
    }
}

/// Law: a held plane shows nothing newer than its moment. With no moment it
/// shows nothing; a moment releases exactly the writes of the seconds before
/// it (a write of the moment's own second may be newer, so it waits); the
/// moment never moves back.
#[test]
fn a_held_plane_shows_nothing_newer_than_its_moment() {
    let plane = PricePlane::default();
    plane.hold_live();
    plane.put_quote("ETH", quote(1483), 10_500);
    plane.put_quote("ETH", quote(1466), 12_200);
    assert_eq!(plane.mark("ETH"), None, "no moment yet: nothing is shown");

    assert_eq!(plane.advance_moment(12_000, 40_000), 1);
    assert_eq!(plane.mark("ETH"), Some(Decimal::from(1483)), "the 12.2 s write is newer than the moment");

    plane.advance_moment(13_000, 41_000);
    assert_eq!(plane.mark("ETH"), Some(Decimal::from(1466)));

    plane.put_quote("ETH", quote(1470), 14_100);
    assert_eq!(plane.advance_moment(11_000, 42_000), 0, "the moment never moves back");
    assert_eq!(plane.moment(), Some((Some(13_000), 1, 0)));
}

/// Law: a released write lands stamped with its release, the instant it
/// becomes visible: a book observed long before is fresh when it lands, not
/// stale on arrival (the plane's tradable window counts from then).
#[test]
fn a_released_book_is_fresh_when_it_lands() {
    let plane = PricePlane::default();
    plane.hold_live();
    plane.put_book(book("ETH", 1466), 1_000);
    assert_eq!(plane.book_age("ETH", 90_000, PricePlane::MAX_STALE_MS), BookAge::Warming);
    plane.advance_moment(2_000, 90_000);
    assert_eq!(plane.book_age("ETH", 90_000, PricePlane::MAX_STALE_MS), BookAge::Fresh);
    assert_eq!(plane.book("ETH", 90_000).map(|b| b.time), Some(90_000));
}

/// Law: what is not the real venue's is never held. A scenario's owned
/// price is served at once under a hold, and a plane with no hold (a real
/// deployment's shape) lands every live write at once.
#[test]
fn owned_values_and_an_unheld_plane_land_at_once() {
    let held = PricePlane::default();
    held.hold_live();
    let owned = PriceOverride { mark: Decimal::from(1400), oracle: Decimal::from(1400) };
    held.hold_price("ETH", owned, Hold::owned("make price", 5), 5);
    assert_eq!(held.mark("ETH"), Some(Decimal::from(1400)));

    let unheld = PricePlane::default();
    unheld.put_quote("ETH", quote(1466), 5);
    assert_eq!(unheld.mark("ETH"), Some(Decimal::from(1466)));
    assert_eq!(unheld.advance_moment(1, 6), 0);
    assert_eq!(unheld.moment(), None);
}

/// Law: within one second a newer value of a coin replaces the queued one,
/// but never across a write touching that coin: an eviction between two
/// books keeps all three, in order.
#[test]
fn within_a_second_a_newer_value_replaces_an_older_one_but_order_holds() {
    let mut hold = LiveHold::default();
    hold.push(5_100, LiveWrite::Quote("SOL".into(), quote(60)));
    hold.push(5_900, LiveWrite::Quote("SOL".into(), quote(61)));
    hold.push(5_200, LiveWrite::Book(book("ETH", 1)));
    hold.push(5_300, LiveWrite::Evict("ETH".into()));
    hold.push(5_400, LiveWrite::Book(book("ETH", 2)));
    let landed = hold.release(6_000);
    let kinds: Vec<String> = landed
        .iter()
        .map(|w| match w {
            LiveWrite::Quote(c, q) => format!("quote {c} {}", q.mark),
            LiveWrite::Book(b) => format!("book {} {}", b.coin, b.levels[0][0].px),
            LiveWrite::Evict(c) => format!("evict {c}"),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(kinds, ["quote SOL 61", "book ETH 1", "evict ETH", "book ETH 2"]);
    assert_eq!(hold.backlog(), (0, 0));
}

/// Law: a stopped moment keeps at most an hour of seconds; older ones are
/// dropped, and counted.
#[test]
fn a_stopped_moment_drops_its_oldest_seconds_counted() {
    let mut hold = LiveHold::default();
    for second in 0..(MAX_HELD_SECONDS as u64 + 5) {
        hold.push(second * 1000, LiveWrite::Quote("ETH".into(), quote(1)));
    }
    assert_eq!(hold.backlog(), (MAX_HELD_SECONDS, 5));
}
