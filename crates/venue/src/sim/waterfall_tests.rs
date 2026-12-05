//! The engine's `waterfall` under Hyperliquid's fixtures (the tests moved out
//! of the market core with it: they read the venue's feed and wire).
use diorama_market::engine::waterfall::*;
use crate::sim::test_prelude::*;
use crate::sim::account;
use diorama_market::rules::{Action, BookClose, Partial};
use crate::feed::MarketFeed;
use alloy_primitives::Address;
use crate::hyperliquid::BACKSTOP;

/// Hyperliquid's book close partial rule (the first rung's).
fn hl_partial() -> Partial {
    match crate::sim::hl().ladder.rungs[0].action {
        Action::BookClose(BookClose {
            partial: Some(partial),
            ..
        }) => partial,
        other => panic!("Hyperliquid's first rung is a sliced book close, not {other:?}"),
    }
}
use crate::sim::{feed_with, meta_of, meta_with};

/// The waterfall's attempt sizes (docs): 20 % above the $100k partial
/// threshold, the full size below it and during the 30 s cooldown.
#[test]
fn liquidation_attempts_follow_the_partial_rules() {
    let full = Decimal::from(10);
    let Attempt::Partial(sz) = attempt_size(
        Some(&hl_partial()),
        full,
        Decimal::from(120_000),
        PartialCooldown::Elapsed,
    )
    .unwrap() else {
        panic!("above the threshold the attempt is partial");
    };
    assert_eq!(sz, Decimal::from(2));
    let Attempt::Full(sz) = attempt_size(
        Some(&hl_partial()),
        full,
        Decimal::from(120_000),
        PartialCooldown::Active,
    )
    .unwrap() else {
        panic!("the cooldown switches to the full size");
    };
    assert_eq!(sz, full);
    let Attempt::Full(sz) = attempt_size(
        Some(&hl_partial()),
        full,
        Decimal::from(50_000),
        PartialCooldown::Elapsed,
    )
    .unwrap() else {
        panic!("below the threshold the attempt is full");
    };
    assert_eq!(sz, full);
}

/// The waterfall's fixture: one account holding a single position.
fn put_position(
    sim: &Sim,
    address: Address,
    coin: &str,
    facts: (Decimal, Decimal, Decimal, u32),
) {
    let (balance, entry, szi, leverage) = facts;
    sim.with_account(address, |acc| {
        *acc.perp_balance_mut("") = balance;
        acc.positions.insert(
            coin.into(),
            crate::sim::account::Position {
                szi,
                entry_px: entry,
                leverage: crate::wire::LeverageType::Cross,
                leverage_value: leverage,
                margin_used: Decimal::ZERO,
                isolated_margin: Decimal::ZERO,
                funding_all_time: Decimal::ZERO,
                funding_since_open: Decimal::ZERO,
                funding_since_change: Decimal::ZERO,
            },
        );
        Ok(())
    })
    .unwrap();
}

/// The ETH shorthand the older fixtures use.
fn put_account(sim: &Sim, address: Address, facts: (Decimal, Decimal, Decimal, u32)) {
    put_position(sim, address, "ETH", facts);
}

/// Below ⅔ of the maintenance requirement the backstop takes the position
/// and the margin over: the vault holds the same side, the trader ends at
/// zero equity (docs).
#[test]
fn the_backstop_takes_the_position_below_two_thirds() {
    let feed = feed_with(&[("ETH", "40", "40")]);
    feed.put_meta(meta_with("ETH", 10), crate::now_ms());
    let sim = crate::sim::memory();
    let a = Address::repeat_byte(0xaa);
    // Equity 0 (10 + (40 − 50)), maintenance 40/10/2 = 2, ⅔ of it 1.33.
    put_account(
        &sim,
        a,
        (Decimal::from(10), Decimal::from(50), Decimal::ONE, 10),
    );
    let out = sim.check_all(&feed, crate::now_ms()).unwrap();
    assert_eq!(out.len(), 1, "one liquidation record");
    let a_acc = sim.account(a).unwrap().unwrap();
    assert!(a_acc
        .positions
        .get("ETH")
        .map(|p| p.szi.is_zero())
        .unwrap_or(true));
    assert_eq!(
        a_acc.perp_balance(""),
        Decimal::ZERO,
        "the maintenance is not returned"
    );
    let vault = sim
        .account(BACKSTOP)
        .unwrap()
        .expect("the vault is touched");
    assert_eq!(
        vault.positions.get("ETH").map(|p| p.szi),
        Some(Decimal::ONE),
        "the vault takes the same side over"
    );
    assert_eq!(
        sim.metrics
            .backstop_liquidations_total
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
}

/// **A unified account's spot collateral backs the cross leg.** The same
/// perp position that is liquidated in standard mode is solvent when the
/// account is unified and holds spot USDC — the order lane trades against
/// that balance, so the waterfall must not close it.
#[test]
fn a_unified_spot_balance_backs_the_cross_leg() {
    let feed = feed_with(&[("ETH", "100", "100")]);
    feed.put_meta(meta_with("ETH", 10), crate::now_ms());
    let sim = crate::sim::memory();
    let a = Address::repeat_byte(0xaa);
    put_account(
        &sim,
        a,
        (Decimal::ZERO, Decimal::from(100), -Decimal::ONE, 10),
    );
    sim.with_account(a, |acc| {
        acc.mode = crate::wire::UserAbstraction::UnifiedAccount;
        acc.spot.insert(
            0,
            account::SpotEntry {
                coin: "USDC".into(),
                total: Decimal::from(1000),
                hold: Decimal::ZERO,
                entry_ntl: Decimal::ZERO,
            },
        );
        Ok(())
    })
    .unwrap();
    let out = sim.check_all(&feed, crate::now_ms()).unwrap();
    assert!(
        out.is_empty(),
        "spot collateral covers the perp maintenance: {out:?}"
    );
    assert!(
        sim.account(a)
            .unwrap()
            .unwrap()
            .positions
            .get("ETH")
            .is_some_and(|p| !p.szi.is_zero()),
        "the position survives"
    );

    // The same position in standard mode has no margin and is liquidated.
    let b = Address::repeat_byte(0xbb);
    put_account(
        &sim,
        b,
        (Decimal::ZERO, Decimal::from(100), -Decimal::ONE, 10),
    );
    let out = sim.check_all(&feed, crate::now_ms()).unwrap();
    assert!(!out.is_empty(), "standard spot is not margin");
}

/// A negative account value goes to ADL — after the book's attempt
/// (the fixture has no book, so it cannot act): the opposite side
/// (ranked by (mark/entry)·(notional/account_value)) is closed at the
/// previous mark, and the platform stays solvent (docs).
#[test]
fn adl_closes_the_opposite_side_at_the_previous_mark() {
    let feed = feed_with(&[("ETH", "100", "100")]);
    feed.put_meta(meta_with("ETH", 10), crate::now_ms());
    let sim = crate::sim::memory();
    let a = Address::repeat_byte(0xaa); // long 1 @ 100, thin
    let b = Address::repeat_byte(0xbb); // short 1 @ 100, in profit
    put_account(
        &sim,
        a,
        (Decimal::from(10), Decimal::from(100), Decimal::ONE, 10),
    );
    put_account(
        &sim,
        b,
        (Decimal::from(10), Decimal::from(100), -Decimal::ONE, 10),
    );
    // The previous mark is 90; the mark then falls to 80: A's equity = −10.
    feed.put_ctx(
        "ETH".into(),
        crate::wire::test_ctx("90", "90"),
        crate::now_ms(),
    );
    sim.record_marks(&feed).unwrap();
    feed.put_ctx(
        "ETH".into(),
        crate::wire::test_ctx("80", "80"),
        crate::now_ms(),
    );
    let out = sim.check_all(&feed, crate::now_ms()).unwrap();
    assert_eq!(out.len(), 1, "one liquidation record");
    let a_acc = sim.account(a).unwrap().unwrap();
    assert!(a_acc
        .positions
        .get("ETH")
        .map(|p| p.szi.is_zero())
        .unwrap_or(true));
    // A closed at 90: (90 − 100)·1 = −10 → balance 0 (solvent, no bad debt).
    assert_eq!(a_acc.perp_balance(""), Decimal::ZERO);
    let b_acc = sim.account(b).unwrap().unwrap();
    assert!(b_acc
        .positions
        .get("ETH")
        .map(|p| p.szi.is_zero())
        .unwrap_or(true));
    // B bought back at the previous mark 90: (100 − 90)·1 = +10.
    assert_eq!(b_acc.perp_balance(""), Decimal::from(20));
    assert_eq!(
        sim.metrics
            .adl_closes_total
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
}
/// The docs' sequence, first step: below the maintenance requirement the
/// book is attempted — a negative value included ("the positions are
/// first attempted to be entirely closed by sending market orders to the
/// book"). With liquidity the close lands at the book, the account ends
/// negative, and ADL is not reached (found by the local run: the
/// negative account skipped the book and stuck in ADL with no
/// counterparties, while the docs' first step would have closed it).
#[test]
fn a_negative_value_is_book_closed_first() {
    let now = crate::now_ms();
    let feed = MarketFeed::memory(vec!["BTC".to_string()]);
    feed.put_meta(meta_with("BTC", 10), now);
    feed.put_ctx("BTC".into(), crate::wire::test_ctx("80", "80"), now);
    let level = |px: &str, sz: &str| crate::wire::Level {
        px: px.parse().unwrap(),
        sz: sz.parse().unwrap(),
        n: 1,
    };
    feed.put_book(
        crate::wire::L2Book {
            coin: "BTC".into(),
            time: now,
            levels: [vec![level("80", "2")], vec![level("81", "2")]],
            spread: None,
        },
        now,
    );
    let sim = crate::sim::memory();
    let a = Address::repeat_byte(0xaa); // long 1 @ 100, balance 10 → equity −10
    put_position(
        &sim,
        a,
        "BTC",
        (Decimal::from(10), Decimal::from(100), Decimal::ONE, 10),
    );
    let out = sim.check_all(&feed, now).unwrap();
    assert_eq!(out.len(), 1, "one liquidation record");
    assert_eq!(out[0].positions_closed, vec!["BTC".to_string()]);
    let acc = sim.account(a).unwrap().unwrap();
    assert!(acc.positions.is_empty(), "the book closed the position");
    // The close at the book's 80: (80 − 100)·1 = −20 → balance −10.
    assert_eq!(acc.perp_balance(""), Decimal::from(-10));
    assert_eq!(
        sim.metrics
            .adl_closes_total
            .load(std::sync::atomic::Ordering::Relaxed),
        0,
        "ADL is not reached: the book acted"
    );
}

/// The waterfall's fixture for an isolated leg: one isolated position
/// carrying its own margin (the mode switch parks it there).
fn put_isolated(
    sim: &Sim,
    address: Address,
    coin: &str,
    facts: (Decimal, Decimal, u32, Decimal),
) {
    let (entry, szi, leverage, margin) = facts;
    sim.with_account(address, |acc| {
        acc.positions.insert(
            coin.into(),
            crate::sim::account::Position {
                szi,
                entry_px: entry,
                leverage: crate::wire::LeverageType::Isolated,
                leverage_value: leverage,
                margin_used: margin,
                isolated_margin: margin,
                funding_all_time: Decimal::ZERO,
                funding_since_open: Decimal::ZERO,
                funding_since_change: Decimal::ZERO,
            },
        );
        Ok(())
    })
    .unwrap();
}

/// The legs are independent (docs: "Liquidations in that asset do not
/// affect other isolated positions or cross positions"): an isolated
/// position below its own maintenance goes to the vault alone — "the
/// user's cross margin and positions are untouched".
#[test]
fn an_isolated_leg_goes_to_the_vault_alone() {
    let feed = feed_with(&[("ETH", "100", "100"), ("BTC", "100", "100")]);
    feed.put_meta(meta_of(&[("ETH", 10), ("BTC", 10)]), crate::now_ms());
    let sim = crate::sim::memory();
    let a = Address::repeat_byte(0xaa);
    put_account(
        &sim,
        a,
        (Decimal::from(10), Decimal::from(100), Decimal::ONE, 10),
    );
    // BTC isolated: margin 1, maintenance 100/10/2 = 5 → 3·1 < 2·5: the
    // vault (the fixture has no book, so the book cannot act first).
    put_isolated(
        &sim,
        a,
        "BTC",
        (Decimal::from(100), Decimal::ONE, 10, Decimal::ONE),
    );
    let out = sim.check_all(&feed, crate::now_ms()).unwrap();
    assert_eq!(out.len(), 1, "one liquidation record");
    assert_eq!(out[0].positions_closed, vec!["BTC".to_string()]);
    let acc = sim.account(a).unwrap().unwrap();
    assert_eq!(
        acc.positions.get("ETH").map(|p| p.szi),
        Some(Decimal::ONE),
        "the cross side is untouched"
    );
    assert_eq!(
        acc.perp_balance(""),
        Decimal::from(10),
        "the cross balance is untouched"
    );
    assert!(
        !acc.positions.contains_key("BTC"),
        "the isolated position is gone"
    );
    let vault = sim
        .account(BACKSTOP)
        .unwrap()
        .expect("the vault is touched");
    assert_eq!(
        vault.positions.get("BTC").map(|p| p.szi),
        Some(Decimal::ONE)
    );
    assert_eq!(
        vault.perp_balance(""),
        Decimal::ONE,
        "the isolated margin moved with it"
    );
}

/// A cross backstop transfers the cross positions and the cross margin
/// only (docs: "the trader's cross positions and cross margin are all
/// transferred"); the trader keeps the isolated position and its margin —
/// "if the trader has no isolated positions, the trader ends up with zero
/// account equity" implies the isolated margin stays otherwise.
#[test]
fn the_cross_backstop_leaves_isolated_positions() {
    let feed = feed_with(&[("ETH", "100", "100"), ("BTC", "100", "100")]);
    feed.put_meta(meta_of(&[("ETH", 10), ("BTC", 10)]), crate::now_ms());
    let sim = crate::sim::memory();
    let a = Address::repeat_byte(0xaa);
    // Cross: balance 3, ETH long 1 @ 100 → cross value 3 < 5 and
    // 3·3 < 2·5 → the vault (no book in the fixture: the book cannot
    // act first).
    put_account(
        &sim,
        a,
        (Decimal::from(3), Decimal::from(100), Decimal::ONE, 10),
    );
    // BTC isolated, margin 6: 6 >= maintenance 5 → solvent.
    put_isolated(
        &sim,
        a,
        "BTC",
        (Decimal::from(100), Decimal::ONE, 10, Decimal::from(6)),
    );
    let out = sim.check_all(&feed, crate::now_ms()).unwrap();
    assert_eq!(out.len(), 1, "one liquidation record");
    assert_eq!(out[0].positions_closed, vec!["ETH".to_string()]);
    let acc = sim.account(a).unwrap().unwrap();
    assert!(
        !acc.positions.contains_key("ETH"),
        "the vault took the cross position"
    );
    assert_eq!(
        acc.perp_balance(""),
        Decimal::ZERO,
        "the cross margin moved with it"
    );
    let btc = acc
        .positions
        .get("BTC")
        .expect("the isolated position stays");
    assert_eq!(
        btc.isolated_margin,
        Decimal::from(6),
        "its margin stays with it"
    );
    let vault = sim
        .account(BACKSTOP)
        .unwrap()
        .expect("the vault is touched");
    assert_eq!(
        vault.positions.get("ETH").map(|p| p.szi),
        Some(Decimal::ONE)
    );
    assert!(
        !vault.positions.contains_key("BTC"),
        "the vault did not touch the isolated leg"
    );
}

/// Closing an isolated position returns its margin to the cross balance:
/// the margin is the trader's collateral, only the position is gone.
#[test]
fn closing_an_isolated_position_returns_its_margin() {
    let sim = crate::sim::memory();
    let a = Address::repeat_byte(0xaa);
    put_isolated(
        &sim,
        a,
        "ETH",
        (Decimal::from(100), Decimal::ONE, 10, Decimal::from(4)),
    );
    sim.with_account(a, |acc| {
        let facts = crate::sim::account::FillFacts::close(
            "ETH",
            crate::sim::order::Side::Sell,
            Decimal::ONE,
            Decimal::from(100),
            10,
        );
        crate::sim::account::apply_fill(acc, &facts, None)
    })
    .unwrap();
    let acc = sim.account(a).unwrap().unwrap();
    assert!(acc.positions.is_empty(), "the position is closed");
    assert_eq!(
        acc.perp_balance(""),
        Decimal::from(4),
        "the isolated margin came back"
    );
}

/// A strict isolated asset (docs: "the margin cannot be removed. Margin is
/// proportionally removed as the position is closed"): removal is refused
/// by name, and a half close releases half the margin.
#[test]
fn strict_isolated_margin_is_not_removable_and_releases_proportionally() {
    let feed = feed_with(&[("ETH", "100", "100")]);
    let mut meta = meta_with("ETH", 10);
    meta.universe[0].only_isolated = Some(true);
    feed.put_meta(meta, crate::now_ms());
    let sim = crate::sim::memory();
    let a = Address::repeat_byte(0xaa);
    put_isolated(
        &sim,
        a,
        "ETH",
        (Decimal::from(100), Decimal::from(2), 10, Decimal::from(8)),
    );
    let refused = sim.update_isolated_margin(a, "ETH", -1_000_000, &feed);
    assert!(refused.is_err(), "strict isolated margin cannot be removed");
    assert_eq!(
        sim.account(a).unwrap().unwrap().positions["ETH"].isolated_margin,
        Decimal::from(8),
        "the refused removal left the margin alone"
    );
    // A half close releases half the margin (4), keeping the other 4.
    sim.with_account(a, |acc| {
        let facts = crate::sim::account::FillFacts::close(
            "ETH",
            crate::sim::order::Side::Sell,
            Decimal::ONE,
            Decimal::from(100),
            10,
        );
        crate::sim::account::apply_fill(acc, &facts, feed.registry_of("").as_ref())
    })
    .unwrap();
    let acc = sim.account(a).unwrap().unwrap();
    let p = acc.positions.get("ETH").expect("half the position remains");
    assert_eq!(p.szi, Decimal::ONE);
    assert_eq!(
        p.isolated_margin,
        Decimal::from(4),
        "released proportionally"
    );
    assert_eq!(
        acc.perp_balance(""),
        Decimal::from(4),
        "the released half landed in the cross balance"
    );
}

/// `updateLeverage` moves the initial margin across the boundary: to
/// isolated parks it on the position, back to cross returns it.
#[test]
fn switching_to_isolated_parks_and_back_returns_the_margin() {
    let sim = crate::sim::memory();
    let a = Address::repeat_byte(0xaa);
    put_account(
        &sim,
        a,
        (Decimal::from(50), Decimal::from(100), Decimal::ONE, 10),
    );
    sim.set_leverage(
        a,
        "ETH",
        account::LeverageSetting {
            mode: crate::wire::LeverageType::Isolated,
            leverage: 10,
        },
        None,
    )
    .unwrap();
    let acc = sim.account(a).unwrap().unwrap();
    assert_eq!(
        acc.positions.get("ETH").map(|p| p.isolated_margin),
        Some(Decimal::from(10)),
        "the initial margin is parked on the position"
    );
    assert_eq!(acc.perp_balance(""), Decimal::from(40));
    sim.set_leverage(
        a,
        "ETH",
        account::LeverageSetting {
            mode: crate::wire::LeverageType::Cross,
            leverage: 10,
        },
        None,
    )
    .unwrap();
    let acc = sim.account(a).unwrap().unwrap();
    assert_eq!(
        acc.positions.get("ETH").map(|p| p.isolated_margin),
        Some(Decimal::ZERO)
    );
    assert_eq!(acc.perp_balance(""), Decimal::from(50), "the margin came back");
}

/// The measured served identities with an isolated leg (probe: two live
/// accounts): the total carries the isolated margin as cash —
/// `accountValue = totalRawUsd + Σ sign·positionValue` holds with it
/// included — the cross value is the total minus the margin, and the
/// cross raw subtracts the margin and adds the isolated signed value.
#[test]
fn the_isolated_margin_rides_the_totals() {
    let feed = feed_with(&[("ETH", "100", "100"), ("BTC", "100", "100")]);
    feed.put_meta(meta_of(&[("ETH", 10), ("BTC", 10)]), crate::now_ms());
    let sim = crate::sim::memory();
    let a = Address::repeat_byte(0xaa);
    put_account(
        &sim,
        a,
        (Decimal::from(50), Decimal::from(100), Decimal::ONE, 10),
    );
    put_isolated(
        &sim,
        a,
        "BTC",
        (Decimal::from(100), Decimal::ONE, 10, Decimal::from(6)),
    );
    let acc = sim.account(a).unwrap().unwrap();
    let v = crate::sim::account::view(&acc, &feed, &crate::sim::hl(), "").unwrap();
    // Total: cash 50 + 6, cost basis 200, signed 200 → value 56, raw −144.
    assert_eq!(v.margin_summary.account_value, Decimal::from(56));
    assert_eq!(v.margin_summary.total_raw_usd, Decimal::from(-144));
    assert_eq!(
        v.margin_summary.total_raw_usd + Decimal::from(200),
        v.margin_summary.account_value,
        "the consumer's identity holds with the isolated margin in the total"
    );
    // Cross: 56 − 6 = 50; raw −144 − 6 + 100 = −50.
    assert_eq!(v.cross_margin_summary.account_value, Decimal::from(50));
    assert_eq!(v.cross_margin_summary.total_raw_usd, Decimal::from(-50));
    let state =
        crate::render::clearinghouse(&acc, &feed, &crate::sim::hl(), "", 0).unwrap();
    assert!(crate::render::identity_holds(&state));
}
