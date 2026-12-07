//! The reference this venue serves (`MarketFeed::reference`, the rows of
//! `GET /control/references`): what a scenario's hold, a basis move and a
//! silent plane make of it.
use super::hold::{Hold, Posture, Scope};
use super::{MarketFeed, PriceOverride};
use crate::wire::test_ctx;
use rust_decimal::Decimal;

const NOW: u64 = 1_795_640_000_000;

fn d(s: &str) -> Decimal {
    s.parse().expect("a decimal")
}

/// HYPE's oracle at 61.932, heard at `NOW`.
fn hype() -> MarketFeed {
    let feed = MarketFeed::memory(vec!["HYPE".into()]);
    feed.put_ctx("HYPE".into(), test_ctx("61.932", "61.932"), NOW);
    feed
}

fn hold(posture: Posture, scope: Scope) -> Hold {
    Hold {
        posture,
        scope,
        since_ms: NOW,
        reason: "make price ASSET=WHYPE PCT=-10".into(),
        book: false,
    }
}

fn at(price: &str) -> PriceOverride {
    PriceOverride {
        mark: d(price),
        oracle: d(price),
    }
}

/// A scenario that owns the market is the reference: its price, still the
/// reference an hour on with the live plane long silent (the scenario's
/// present); handed back, the live oracle is the reference again.
#[test]
fn an_owned_price_is_the_reference_until_it_is_handed_back() {
    let feed = hype();
    feed.own_price("HYPE", at("55.7388")).expect("owned");
    assert_eq!(feed.reference("HYPE", NOW), Some(d("55.7388")));
    assert_eq!(feed.reference("HYPE", NOW + 3_600_000), Some(d("55.7388")));
    feed.clear_price("HYPE").expect("handed back");
    feed.put_ctx("HYPE".into(), test_ctx("61.5", "61.5"), NOW + 3_600_000);
    assert_eq!(feed.reference("HYPE", NOW + 3_600_000), Some(d("61.5")));
}

/// The controlled-test posture is followed exactly like the owned one: a
/// market-mode hold of the whole asset is the reference.
#[test]
fn a_market_mode_asset_hold_is_the_reference() {
    let feed = hype();
    feed.hold_price("HYPE", at("55.7388"), hold(Posture::Market, Scope::Asset)).expect("held");
    assert_eq!(feed.reference("HYPE", NOW), Some(d("55.7388")));
}

/// A basis move holds the perp alone: the reference stays the live market
/// underneath (the pool is not traded toward the perp), and so does the oracle
/// a print follows.
#[test]
fn a_perp_only_hold_leaves_the_reference_on_the_live_market() {
    let feed = hype();
    feed.hold_price("HYPE", at("62.427456"), hold(Posture::Market, Scope::Perp)).expect("held");
    assert_eq!(feed.reference("HYPE", NOW), Some(d("61.932")));
    feed.put_ctx("HYPE".into(), test_ctx("61.0", "61.0"), NOW + 2_000);
    let row = feed.reference_row("HYPE", NOW + 2_000);
    assert_eq!((row.reference, row.oracle, row.oracle_live), (Some(d("61.0")), Some(d("61.0")), true));
}

/// A venue nobody is hearing is no reference: the last oracle ages out of the
/// staleness window, and its row says the oracle is not live.
#[test]
fn a_silent_plane_is_no_reference() {
    let feed = hype();
    let stale = NOW + MarketFeed::MAX_STALE_MS + 1;
    assert_eq!(feed.reference("HYPE", stale), None);
    assert!(!feed.reference_row("HYPE", stale).oracle_live);
    assert_eq!(feed.reference("BTC", NOW), None, "a market the venue does not carry");
}
