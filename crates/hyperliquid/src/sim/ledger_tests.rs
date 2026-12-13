//! The engine's `ledger` under Hyperliquid's fixtures (the tests moved out
//! of the market core with it: they read the venue's feed and wire).
use diorama_market::engine::ledger::*;
use crate::sim::test_prelude::*;
use crate::sim::account::{Account, FillFacts};
use crate::sim::order::Side;
use crate::sim::HyperliquidSim as _;
use alloy_primitives::Address;
use crate::sim::order::{Order, Tif};
use crate::sim::{Deal, DealClass};
use crate::wire::{L2Book, Level, Meta};

/// A book with the given (bids, asks) as (px, sz) pairs.
fn book(bids: &[(&str, &str)], asks: &[(&str, &str)]) -> L2Book {
    let level = |(px, sz): &(&str, &str)| Level {
        px: px.parse().unwrap(),
        sz: sz.parse().unwrap(),
        n: 1,
    };
    L2Book {
        coin: "ETH".into(),
        time: 0,
        levels: [
            bids.iter().map(level).collect(),
            asks.iter().map(level).collect(),
        ],
        spread: None,
    }
}

/// A live feed serving `book` with the best ask as the mark.
fn feed_with_book(book: L2Book, meta: Meta) -> crate::feed::MarketFeed {
    let feed = crate::feed::MarketFeed::memory(vec!["ETH".into()]);
    let now = crate::now_ms();
    feed.put_meta(meta, now);
    let mark = book.levels[1].first().map_or(Decimal::ONE, |l| l.px);
    feed.put_ctx(
        "ETH".into(),
        crate::wire::test_ctx(&mark.to_string(), &mark.to_string()),
        now,
    );
    feed.put_book(book, now);
    feed.put_oi_caps(Vec::new());
    feed
}

fn deal(sim: &Sim, feed: &crate::feed::MarketFeed, who: Address, amount: &str) {
    sim.deal(
        feed,
        &Deal {
            address: who,
            class: DealClass::Perp,
            coin: None,
            dex: None,
            amount: amount.parse().unwrap(),
        },
    )
    .unwrap();
}

fn market(is_buy: bool, sz: &str) -> Order {
    Order {
        coin: "ETH".into(),
        is_buy,
        size: sz.parse().unwrap(),
        limit_px: None,
        tif: Tif::Ioc,
        reduce_only: false,
        cloid: None,
        trigger: None,
    }
}

fn dec(s: &str) -> Decimal {
    s.parse().unwrap()
}

/// An open, then a partial close: the directions, the starting sizes, the
/// realized PnL of the closed part only, the fees the sim charged, and a
/// strictly increasing tid.
#[test]
fn open_then_partial_close_records_dir_start_position_and_closed_pnl() {
    let feed = feed_with_book(
        book(&[("110", "5")], &[("101", "5")]),
        crate::sim::meta_with("ETH", 10),
    );
    let sim = crate::sim::memory();
    let a = Address::repeat_byte(0xaa);
    deal(&sim, &feed, a, "10000");

    let open = sim.order(&feed, a, &market(true, "2")).unwrap();
    let close = sim.order(&feed, a, &market(false, "0.5")).unwrap();

    let fills = sim.user_fills(a).expect("a touched account");
    assert_eq!(fills.len(), 2);
    let (o, c) = (&fills[0], &fills[1]);
    assert_eq!(o.dir, "Open Long");
    assert_eq!(o.start_position, Decimal::ZERO);
    assert_eq!((o.side.as_str(), o.px, o.sz), ("B", dec("101"), dec("2")));
    assert_eq!(o.closed_pnl, Decimal::ZERO);
    assert!(o.crossed);
    assert_eq!(o.oid, open.oid);
    assert_eq!(
        o.fee,
        dec("2") * dec("101") * crate::sim::taker_fee()
    );
    assert_eq!(o.fee_token, "USDC");
    assert_eq!(o.twap_id, None);
    assert_eq!(c.dir, "Close Long");
    assert_eq!(c.start_position, dec("2"));
    assert_eq!((c.side.as_str(), c.px, c.sz), ("A", dec("110"), dec("0.5")));
    // (110 - 101) * 0.5, the part realized into the balance.
    assert_eq!(c.closed_pnl, dec("4.5"));
    assert_eq!(c.oid, close.oid);
    assert!(o.tid < c.tid);
    assert_eq!(o.hash.len(), 66);
    assert_ne!(o.hash, c.hash);
}

/// Selling through zero is one fill labelled `Long > Short`, realizing
/// only the closed (long) part; the reverse flip reads `Short > Long`; a
/// buy that reduces a short is `Close Short`.
#[test]
fn a_flip_is_labelled_and_realizes_only_the_closed_part() {
    let feed = feed_with_book(
        book(&[("110", "9")], &[("101", "9")]),
        crate::sim::meta_with("ETH", 10),
    );
    let sim = crate::sim::memory();
    let a = Address::repeat_byte(0xaa);
    deal(&sim, &feed, a, "10000");

    sim.order(&feed, a, &market(true, "1")).unwrap();
    sim.order(&feed, a, &market(false, "3")).unwrap();
    sim.order(&feed, a, &market(true, "1")).unwrap();
    sim.order(&feed, a, &market(true, "3")).unwrap();

    let fills = sim.user_fills(a).unwrap();
    let dirs: Vec<&str> = fills.iter().map(|f| f.dir.as_str()).collect();
    assert_eq!(
        dirs,
        ["Open Long", "Long > Short", "Close Short", "Short > Long"]
    );
    // Sold 3 at 110 against a long 1 at 101: only the 1 closed.
    assert_eq!(fills[1].start_position, dec("1"));
    assert_eq!(fills[1].closed_pnl, dec("9"));
    // Short 2 at 110, bought 1 at 101: (110 - 101) * 1.
    assert_eq!(fills[2].start_position, dec("-2"));
    assert_eq!(fills[2].closed_pnl, dec("9"));
    // Short 1 at 110, bought 3 at 101: the closed 1 realizes 9.
    assert_eq!(fills[3].start_position, dec("-1"));
    assert_eq!(fills[3].closed_pnl, dec("9"));
}

/// Both parties of an internal match are recorded: the resting maker
/// crossed=false at its own price with the maker fee, the taker true.
#[test]
fn a_resting_maker_fill_is_not_crossed() {
    // No served bids: the maker's resting bid is the only liquidity.
    let feed = feed_with_book(book(&[], &[("101", "5")]), crate::sim::meta_with("ETH", 10));
    let sim = crate::sim::memory();
    let maker = Address::repeat_byte(0xaa);
    let taker = Address::repeat_byte(0xbb);
    deal(&sim, &feed, maker, "1000");
    deal(&sim, &feed, taker, "1000");
    let cloid = alloy_primitives::B128::repeat_byte(0x11);
    let rest = Order {
        limit_px: Some(dec("100")),
        tif: Tif::Gtc,
        cloid: Some(cloid),
        ..market(true, "1")
    };
    let oid = sim.place(&feed, maker, &rest).unwrap().resting.unwrap();
    let hit = Order {
        limit_px: Some(dec("100")),
        ..market(false, "1")
    };
    sim.place(&feed, taker, &hit).unwrap();

    let m = &sim.user_fills(maker).unwrap()[0];
    assert!(!m.crossed);
    assert_eq!(
        (m.oid, m.px, m.sz, m.side.as_str()),
        (oid, dec("100"), dec("1"), "B")
    );
    assert_eq!(m.dir, "Open Long");
    assert_eq!(m.fee, dec("100") * crate::sim::maker_fee());
    assert_eq!(
        m.cloid.as_deref(),
        Some("0x11111111111111111111111111111111")
    );
    let t = &sim.user_fills(taker).unwrap()[0];
    assert!(t.crossed);
    assert_eq!(
        (t.px, t.side.as_str(), t.dir.as_str()),
        (dec("100"), "A", "Open Short")
    );
    assert!(t.cloid.is_none());
    assert!(m.tid != t.tid);
}

/// Law (QA #25: an order's timestamp came after its fill's, by 16-98 ms
/// and by 2.5 s and 17.2 s on some closes): an order and the fills it makes
/// carry one instant, the sim clock's, whatever its offset from the wall.
/// With the clock 17.2 s behind the wall: a taker's order row, its fill and
/// its terminal status read the same instant; a resting maker's row is
/// stamped at its placement, before its fill, and its fill and terminal
/// status at the taker's instant.
#[test]
fn an_order_and_its_fills_read_one_clock() {
    let feed = feed_with_book(book(&[], &[("101", "5")]), crate::sim::meta_with("ETH", 10));
    let sim = crate::sim::memory();
    sim.set_clock_offset(-17_200).unwrap();
    let maker = Address::repeat_byte(0xaa);
    let taker = Address::repeat_byte(0xbb);
    deal(&sim, &feed, maker, "1000");
    deal(&sim, &feed, taker, "1000");
    let rest = Order { limit_px: Some(dec("100")), tif: Tif::Gtc, ..market(true, "1") };
    let maker_oid = sim.place(&feed, maker, &rest).unwrap().resting.unwrap();
    let rested = sim.resting_orders(None).unwrap().into_iter().find(|r| r.oid == maker_oid).unwrap().placed_ms;
    let wall = crate::now_ms();
    assert!(rested + 17_000 <= wall, "the order row is on the sim clock, not the wall's");

    let hit = Order { limit_px: Some(dec("100")), ..market(false, "1") };
    sim.place(&feed, taker, &hit).unwrap();
    let t = &sim.user_fills(taker).unwrap()[0];
    let taker_row = sim.terminal_by_oid(taker, t.oid).unwrap().expect("the taker's order row");
    assert_eq!(taker_row.order.placed_ms, t.time, "the taker's order and its fill: one instant");
    assert_eq!(taker_row.status_ms, t.time);
    let m = &sim.user_fills(maker).unwrap()[0];
    assert_eq!(m.time, t.time, "both sides of one match");
    assert!(rested <= m.time, "the maker's order before its fill");
    let maker_row = sim.terminal_by_oid(maker, maker_oid).unwrap().expect("the maker's filled row");
    assert_eq!((maker_row.order.placed_ms, maker_row.status_ms), (rested, m.time));
}

/// A resting order the live book crosses fills passively on the tick: the
/// maker side again, not crossed.
#[test]
fn a_passive_tick_fill_is_not_crossed() {
    let feed = feed_with_book(
        book(&[("99", "5")], &[("101", "5")]),
        crate::sim::meta_with("ETH", 10),
    );
    let sim = crate::sim::memory();
    let a = Address::repeat_byte(0xaa);
    deal(&sim, &feed, a, "1000");
    let rest = Order {
        limit_px: Some(dec("100")),
        tif: Tif::Gtc,
        ..market(true, "1")
    };
    let oid = sim.place(&feed, a, &rest).unwrap().resting.unwrap();
    assert!(
        sim.user_fills(a).unwrap().is_empty(),
        "resting is not a fill"
    );
    // The ask falls through the order's price.
    feed.put_book(book(&[("99", "5")], &[("100", "5")]), crate::now_ms());
    sim.evaluate(&feed).unwrap();

    let fills = sim.user_fills(a).unwrap();
    assert_eq!(fills.len(), 1);
    assert!(!fills[0].crossed);
    assert_eq!(
        (fills[0].oid, fills[0].px, fills[0].sz),
        (oid, dec("100"), dec("1"))
    );
    assert_eq!(fills[0].fee, dec("100") * crate::sim::maker_fee());
}

/// A liquidation's book close is a fill of the liquidated account.
#[test]
fn a_liquidation_close_is_recorded() {
    let feed = feed_with_book(
        book(&[("100", "9")], &[("101", "9")]),
        crate::sim::meta_with("ETH", 10),
    );
    let sim = crate::sim::memory();
    let a = Address::repeat_byte(0xaa);
    deal(&sim, &feed, a, "1000");
    sim.order(&feed, a, &market(true, "2")).unwrap();
    let fill = sim
        .liquidate_position(
            &feed,
            a.into(),
            &crate::sim::order::LiquidationClose {
                coin: "ETH",
                size: dec("2"),
                limit: None,
                fee: diorama_market::rules::CloseFee::Notional(Decimal::ZERO),
            },
        )
        .unwrap();

    let fills = sim.user_fills(a).unwrap();
    assert_eq!(fills.len(), 2);
    assert_eq!(fills[1].dir, "Close Long");
    assert_eq!(fills[1].oid, fill.oid);
    assert_eq!(fills[1].fee, Decimal::ZERO, "no clearance fee");
    assert!(fills[1].crossed);
    assert_eq!(fills[1].closed_pnl, dec("-2"));
}

/// The wire shape: camelCase, nano-trimmed decimal strings, `null` for
/// the twap id, `cloid` omitted when absent; the funding delta likewise.
#[test]
fn the_serialized_shapes_match_the_venue() {
    let fill = UserFill {
        coin: "BTC".into(),
        px: dec("64173.0"),
        sz: dec("0.50"),
        side: "B".into(),
        time: 1,
        start_position: Decimal::ZERO,
        dir: "Open Long".into(),
        closed_pnl: Decimal::ZERO,
        hash: hash_of(7),
        oid: 9,
        crossed: true,
        fee: dec("0.1440"),
        builder_fee: None,
        tid: 7,
        cloid: None,
        liquidation: None,
        adl: None,
        fee_token: "USDC".into(),
        twap_id: None,
    };
    let v = serde_json::to_value(&fill).unwrap();
    assert_eq!(v["px"], "64173.0");
    assert_eq!(v["sz"], "0.5");
    assert_eq!(v["startPosition"], "0.0");
    assert_eq!(v["closedPnl"], "0.0");
    assert_eq!(v["fee"], "0.144");
    assert_eq!(v["feeToken"], "USDC");
    assert!(v["twapId"].is_null());
    assert!(v.get("cloid").is_none());
    assert!(v.get("liquidation").is_none());
    assert!(v.get("adl").is_none(), "an order's fill carries no ADL event");
    assert_eq!(v["hash"], format!("0x{}7", "0".repeat(63)));
    let back: UserFill = serde_json::from_value(v).unwrap();
    assert_eq!(back, fill);
    let funding = UserFunding {
        time: 3_600_000,
        coin: "BTC".into(),
        usdc: dec("-0.0012500"),
        szi: dec("1.0"),
        funding_rate: dec("0.0000125"),
        n_samples: None,
    };
    let v = serde_json::to_value(&funding).unwrap();
    assert_eq!(v["usdc"], "-0.00125");
    assert_eq!(v["fundingRate"], "0.0000125");
    assert!(v["nSamples"].is_null());
}

/// Both lists are bounded: the oldest entries drop first.
#[test]
fn the_ledger_is_bounded() {
    let mut account = Account::default();
    let mut next_tid = 0;
    let facts = FillFacts::close("ETH", Side::Sell, dec("1"), dec("1"), 1);
    let effect = FillEffect::of(dec("1"), dec("-1"), Decimal::ZERO);
    let fill = FillRecord {
        forced: None,
        facts: &facts,
        effect,
        oid: 1,
        cloid: None,
        liquidity: Liquidity::Taker,
        fee_token: "USDC",
    };
    for _ in 0..LEDGER_BOUND + 5 {
        record_fill(&mut account, &mut next_tid, 1, &fill);
        record_funding(
            &mut account.fundings,
            UserFunding {
                time: next_tid * 3_600_000,
                coin: "ETH".into(),
                usdc: Decimal::ONE,
                szi: Decimal::ONE,
                funding_rate: Decimal::ONE,
                n_samples: None,
            },
        );
    }
    assert_eq!(account.fills.len(), LEDGER_BOUND);
    assert_eq!(account.fundings.len(), LEDGER_BOUND);
    assert_eq!(
        account.fills.front().unwrap().tid,
        6,
        "the oldest five dropped"
    );
    assert_eq!(account.fills.back().unwrap().tid, LEDGER_BOUND as u64 + 5);
    assert_eq!(account.fundings.front().unwrap().time, 6 * 3_600_000);
}

/// A state file written before the ledger existed still loads (with an
/// empty ledger), and a ledger round-trips through the file.
#[test]
fn an_old_state_file_loads_and_the_ledger_round_trips() {
    let old = r#"{"epoch": 2, "next_oid": 5, "accounts": {
        "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa": {"perp_balance": "12"}}}"#;
    let mut state: crate::sim::SimState = serde_json::from_str(old).unwrap();
    // The load folds the legacy single balance and marks the account known.
    state.migrate();
    let a = Address::repeat_byte(0xaa);
    assert_eq!(state.next_tid, 0);
    assert!(state.accounts[&diorama_market::id::AccountId::from(a)].fills.is_empty());
    assert!(state.accounts[&diorama_market::id::AccountId::from(a)].fundings.is_empty());
    assert_eq!(state.accounts[&diorama_market::id::AccountId::from(a)].perp_balance(""), dec("12"));

    let mut next_tid = state.next_tid;
    let facts = FillFacts::close("ETH", Side::Buy, dec("1"), dec("2"), 1);
    let effect = FillEffect::of(dec("-1"), dec("1"), dec("3"));
    let fill = FillRecord {
        forced: None,
        facts: &facts,
        effect,
        oid: 4,
        cloid: None,
        liquidity: Liquidity::Maker,
        fee_token: "USDC",
    };
    let account = state.accounts.get_mut(&diorama_market::id::AccountId::from(a)).unwrap();
    record_fill(account, &mut next_tid, 9, &fill);
    record_funding(
        &mut account.fundings,
        UserFunding {
            time: 3_600_000,
            coin: "ETH".into(),
            usdc: dec("-1"),
            szi: dec("1"),
            funding_rate: dec("0.0000125"),
            n_samples: None,
        },
    );
    state.next_tid = next_tid;
    let json = serde_json::to_string(&state).unwrap();
    let mut back: crate::sim::SimState = serde_json::from_str(&json).unwrap();
    back.migrate();
    assert_eq!(back, state);
    assert_eq!(back.accounts[&diorama_market::id::AccountId::from(a)].perp_balance(""), dec("12"));
    assert_eq!(back.next_tid, 1);
    assert_eq!(back.accounts[&diorama_market::id::AccountId::from(a)].fills[0].dir, "Close Short");
}

/// Touched is the registry's notion: an address with no account answers
/// `None` on both reads (the caller passes through to the real venue); a
/// dealt account answers `Some`, empty until it trades; the funding read
/// filters by `start_ms`.
#[test]
fn an_untouched_address_is_none_a_touched_one_is_some() {
    let feed = feed_with_book(
        book(&[("100", "5")], &[("101", "5")]),
        crate::sim::meta_with("ETH", 10),
    );
    let sim = crate::sim::memory();
    let a = Address::repeat_byte(0xaa);
    assert!(sim.user_fills(a).is_none());
    assert!(sim.user_fundings(a, 0).is_none());
    deal(&sim, &feed, a, "100");
    assert_eq!(sim.user_fills(a), Some(Vec::new()));
    assert_eq!(sim.user_fundings(a, 0), Some(Vec::new()));
    assert!(sim.user_fills(Address::repeat_byte(0xbb)).is_none());

    sim.with_account(a, |account| {
        for hour in 1..=3 {
            record_funding(
                &mut account.fundings,
                UserFunding {
                    time: hour * 3_600_000,
                    coin: "ETH".into(),
                    usdc: Decimal::ONE,
                    szi: Decimal::ONE,
                    funding_rate: Decimal::ONE,
                    n_samples: None,
                },
            );
        }
        Ok(())
    })
    .unwrap();
    let times: Vec<u64> = sim
        .user_fundings(a, 2 * 3_600_000)
        .unwrap()
        .iter()
        .map(|f| f.time)
        .collect();
    assert_eq!(times, [7_200_000, 10_800_000]);
}
