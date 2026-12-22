//! The engine's `order` under Hyperliquid's fixtures (the tests moved out
//! of the market core with it: they read the venue's feed and wire).
use diorama_market::engine::order::*;
use crate::sim::test_prelude::*;
use crate::sim::HyperliquidSim as _;
use crate::feed::MarketFeed;
use crate::wire::L2Book;
use crate::sim::{meta_of, meta_with, Deal, DealClass};
use crate::wire::{Level, Meta};

/// A book with the given (bids, asks) as (px, sz) pairs.
fn book(coin: &str, bids: &[(&str, &str)], asks: &[(&str, &str)]) -> L2Book {
    let level = |(px, sz): &(&str, &str)| Level {
        px: px.parse().unwrap(),
        sz: sz.parse().unwrap(),
        n: 1,
    };
    L2Book {
        coin: coin.into(),
        time: 0,
        levels: [
            bids.iter().map(level).collect(),
            asks.iter().map(level).collect(),
        ],
        spread: None,
    }
}

/// A feed serving the book with a live mark (the best ask, else 1) — the
/// margin check values positions against it.
fn feed_with_book(book: L2Book, meta: Meta) -> MarketFeed {
    let feed = live_feed(book, meta);
    // The venue has answered with an empty cap set (known, nothing capped).
    feed.put_oi_caps(Vec::new());
    feed
}

/// The same feed before `perpsAtOpenInterestCap` has answered: the cap
/// set is unknown.
fn live_feed(book: L2Book, meta: Meta) -> MarketFeed {
    let feed = MarketFeed::memory(vec!["ETH".to_string()]);
    // Honest stamps: the lane's freshness gate reads the ctx age, and a
    // fixture stamped at the epoch would read as permanently stale.
    let now = crate::now_ms();
    feed.put_meta(meta, now);
    let mark = book.levels[1].first().map(|l| l.px).unwrap_or(Decimal::ONE);
    feed.put_ctx(
        "ETH".into(),
        crate::wire::test_ctx(&mark.to_string(), &mark.to_string()),
        now,
    );
    feed.put_book(book, now);
    feed
}

/// A sim with `amount` USDC dealt to a fresh account.
fn funded_sim(feed: &MarketFeed, amount: &str) -> (Sim, Address) {
    let sim = crate::sim::memory();
    let a = Address::repeat_byte(0xaa);
    sim.deal(
        feed,
        &Deal {
            address: a,
            class: DealClass::Perp,
            coin: None,
            dex: None,
            amount: amount.parse().unwrap(),
        },
    )
    .unwrap();
    (sim, a)
}

/// An IOC order on ETH.
fn ioc(side: Side, sz: &str) -> Order {
    Order {
        coin: "ETH".into(),
        is_buy: side.is_buy(),
        size: sz.parse().unwrap(),
        limit_px: None,
        tif: Tif::Ioc,
        reduce_only: false,
        cloid: None,
        trigger: None,
    }
}

/// The same, reduce-only.
fn reduce(side: Side, sz: &str) -> Order {
    Order {
        reduce_only: true,
        ..ioc(side, sz)
    }
}

fn spot_token(name: &str, index: u32, sz_decimals: u8) -> crate::wire::SpotToken {
    crate::wire::SpotToken {
        name: name.into(),
        sz_decimals,
        wei_decimals: 8,
        index,
        is_canonical: true,
        evm_contract: None,
        token_id: None,
        full_name: None,
        deployer_trading_fee_share: Decimal::ZERO,
    }
}

/// A spot feed: `PURR/USDC` (pair index 0, tokens `[PURR=1, USDC=0]`), a
/// two-sided book at 0.074/0.075 and the venue's `allMids` value.
fn spot_feed() -> MarketFeed {
    let now = crate::now_ms();
    let feed = MarketFeed::memory(Vec::new()).with_spot_markets(vec!["PURR/USDC".into()]);
    feed.put_spot_meta(crate::wire::SpotMeta {
        tokens: vec![spot_token("USDC", 0, 8), spot_token("PURR", 1, 2)],
        universe: vec![crate::wire::SpotPair {
            tokens: [1, 0],
            name: "PURR/USDC".into(),
            index: 0,
            is_canonical: true,
        }],
    });
    feed.put_mids(
        std::collections::BTreeMap::from([("PURR/USDC".into(), Decimal::new(75, 3))]),
        now,
    );
    feed.put_book(
        book("PURR/USDC", &[("0.074", "5000")], &[("0.075", "5000")]),
        now,
    );
    feed
}

fn spot_order(side: Side, sz: &str, px: Option<&str>) -> Order {
    Order {
        coin: "PURR/USDC".into(),
        is_buy: side.is_buy(),
        size: sz.parse().unwrap(),
        limit_px: px.map(|p| p.parse().unwrap()),
        tif: Tif::Ioc,
        reduce_only: false,
        cloid: None,
        trigger: None,
    }
}

/// A spot account funded with `usdc` (spot token 0).
fn spot_account(feed: &MarketFeed, usdc: &str) -> (Sim, Address) {
    let sim = crate::sim::memory();
    let a = Address::repeat_byte(0x5b);
    sim.deal(
        feed,
        &Deal {
            address: a,
            class: DealClass::Spot,
            coin: None,
            dex: None,
            amount: usdc.parse().unwrap(),
        },
    )
    .unwrap();
    (sim, a)
}

/// **A spot buy is a token trade, not a position.** The quote leaves the
/// balance, the base arrives net of the fee (charged in the received
/// token — the venue's spot rule), `entryNtl` carries the cost basis, and
/// no perp position exists afterwards.
#[test]
fn a_spot_ioc_buy_settles_quote_into_base() {
    let feed = spot_feed();
    let (sim, a) = spot_account(&feed, "1000");
    let placed = sim
        .place(&feed, a, &spot_order(Side::Buy, "1000", Some("0.08")))
        .expect("the book has size at 0.075");
    let fill = placed.fill.expect("a taker fill");
    assert_eq!(fill.avg_px, Decimal::new(75, 3));
    assert_eq!(fill.total_sz, Decimal::from(1000));

    let account = sim.account(a).unwrap().expect("the account exists");
    let purr = account.spot.get(&1).expect("base credited");
    // 75 USD of notional at 0.070 % is 0.0525 USD = 0.7 PURR at 0.075.
    assert_eq!(purr.total, Decimal::from(1000) - Decimal::new(7, 1));
    assert_eq!(purr.entry_ntl, Decimal::from(75));
    let usdc = account.spot.get(&0).expect("quote exists");
    assert_eq!(usdc.total, Decimal::from(1000) - Decimal::from(75));
    assert!(
        account.positions.is_empty(),
        "a spot fill never opens a perp position"
    );
    let fill = account.fills.back().expect("the fill is in the ledger");
    assert_eq!(fill.dir, "Buy");
    assert_eq!(fill.fee_token, "PURR");
    // **The fee and its token agree in units.** 1000 PURR at 7 bp is 0.7 PURR
    // received-token units; recording the quote value (70 USDC) under `PURR`
    // made every spot buy's cost read ~price× too large (2026-11-22).
    assert_eq!(fill.fee.round_dp(6), Decimal::new(7, 1), "the recorded fee is 0.7 PURR, not 70 USDC");
    assert_eq!(fill.closed_pnl, Decimal::ZERO, "spot realizes nothing at the trade");
}

/// A sell spends the base it owns and credits the quote net of the fee;
/// the cost basis shrinks pro rata.
#[test]
fn a_spot_ioc_sell_realizes_into_quote_and_shrinks_the_basis() {
    let feed = spot_feed();
    let (sim, a) = spot_account(&feed, "1000");
    sim.place(&feed, a, &spot_order(Side::Buy, "1000", Some("0.08")))
        .expect("buy first");
    sim.place(&feed, a, &spot_order(Side::Sell, "500", Some("0.07")))
        .expect("the bid has size at 0.074");

    let account = sim.account(a).unwrap().expect("the account exists");
    let purr = account.spot.get(&1).unwrap();
    // 999.3 PURR carried in (the buy's fee was charged in the base), less 500.
    assert_eq!(purr.total, Decimal::new(4993, 1));
    let expected_basis = (Decimal::from(75) * Decimal::new(4993, 1) / Decimal::new(9993, 1))
        .round_dp(6);
    assert_eq!(
        purr.entry_ntl.round_dp(6),
        expected_basis,
        "the basis leaves pro rata with the size"
    );
    let usdc = account.spot.get(&0).unwrap();
    // 500 × 0.074 = 37.0, fee 0.0259 → 36.9741 credited.
    assert_eq!(*usdc, {
        let mut expected = usdc.clone();
        expected.total = Decimal::from(1000) - Decimal::from(75) + Decimal::new(369_741, 4);
        expected
    });
    let fill = account.fills.back().expect("the fill is in the ledger");
    assert_eq!(fill.dir, "Sell");
    assert_eq!(fill.fee_token, "USDC");
}

/// A sell with no base balance is refused by name, not filled short (spot
/// has no short leg).
#[test]
fn a_spot_sell_without_the_base_balance_is_refused() {
    let feed = spot_feed();
    let (sim, a) = spot_account(&feed, "1000");
    let err = sim
        .place(&feed, a, &spot_order(Side::Sell, "1000", Some("0.07")))
        .expect_err("no PURR to sell");
    assert!(err.to_string().contains("Insufficient PURR"), "{err}");
}

/// A marketable-but-unfilled spot IOC is refused with the venue's own
/// no-match string, never `(no fill, no rest)` — which the wire rendered as
/// "an internal state" (measured 2026-11-23 on `@107`, while the same order
/// as Gtc filled).
#[test]
fn a_non_crossing_spot_ioc_names_the_no_match_not_an_internal_state() {
    let feed = spot_feed();
    let (sim, a) = spot_account(&feed, "1000");
    let mut req = spot_order(Side::Buy, "1000", Some("0.07"));
    req.tif = Tif::Ioc;
    let err = sim.place(&feed, a, &req).expect_err("below the bid, nothing matches");
    assert!(
        err.to_string().contains("could not immediately match"),
        "the refusal is the venue's no-match string, got {err}"
    );
}

/// A non-crossing spot Gtc rests with its balance **held**: a buy
/// reserves quote at its limit (the venue's spot `hold`), and a cancel
/// releases it exactly.
#[test]
fn a_resting_spot_buy_holds_its_quote_and_cancel_releases_it() {
    let feed = spot_feed();
    let (sim, a) = spot_account(&feed, "1000");
    let mut req = spot_order(Side::Buy, "1000", Some("0.07"));
    req.tif = Tif::Gtc;
    let placed = sim.place(&feed, a, &req).expect("below the bid, it rests");
    let oid = placed.resting.expect("the remainder rests");
    let account = sim.account(a).unwrap().expect("the account");
    let usdc = account.spot.get(&0).unwrap();
    assert_eq!(usdc.total, Decimal::from(1000), "a hold reserves, it does not debit");
    assert_eq!(usdc.hold, Decimal::from(70), "1000 PURR at 0.070 reserves 70 USDC");
    sim.cancel(a, "PURR/USDC", oid, CancelSpeed::Normal).expect("cancel");
    let account = sim.account(a).unwrap().expect("the account");
    let usdc = account.spot.get(&0).unwrap();
    assert_eq!(usdc.hold, Decimal::ZERO, "the cancel releases the hold");
}

/// A resting spot sell is filled by another account's crossing IOC: the
/// maker's hold converts into the quote proceeds net of the **maker** fee
/// (0.040 %), its ledger carries dir Sell / feeToken USDC, and the taker
/// receives the base net of the taker fee charged in the received token.
#[test]
fn a_resting_spot_sell_fills_as_the_maker_of_a_crossing_ioc() {
    let feed = spot_feed();
    let (sim, a) = spot_account(&feed, "1000");
    // A gets base to sell: buy 999.3 PURR first (IOC at the ask).
    sim.place(&feed, a, &spot_order(Side::Buy, "1000", Some("0.08")))
        .expect("the ask has size");
    // Rests inside the spread (below the 0.075 ask, above the 0.074 bid):
    // a worse price would never be hit.
    let mut sell = spot_order(Side::Sell, "500", Some("0.0745"));
    sell.tif = Tif::Gtc;
    let placed = sim.place(&feed, a, &sell).expect("inside the spread, it rests");
    let oid = placed.resting.expect("rests");
    let account = sim.account(a).unwrap().expect("the account");
    assert_eq!(account.spot.get(&1).unwrap().hold, Decimal::from(500));

    // B crosses it at the maker's price.
    let b = Address::repeat_byte(0x5c);
    sim.deal(
        &feed,
        &Deal {
            address: b,
            class: DealClass::Spot,
            coin: None,
            dex: None,
            amount: "1000".parse().unwrap(),
        },
    )
    .unwrap();
    let placed = sim
        .place(&feed, b, &spot_order(Side::Buy, "500", Some("0.0745")))
        .expect("crosses the resting sell");
    assert_eq!(placed.fill.expect("filled").total_sz, Decimal::from(500));

    // The maker: quote credited net of 0.040 % (37.25 × 0.9996 = 37.2351),
    // the base hold fully released into the fill, the order gone.
    let account = sim.account(a).unwrap().expect("the account");
    let purr = account.spot.get(&1).unwrap();
    let usdc = account.spot.get(&0).unwrap();
    assert_eq!(purr.hold, Decimal::ZERO);
    assert_eq!(usdc.total, Decimal::from(925) + Decimal::new(372_351, 4));
    assert_eq!(purr.total, Decimal::new(9993, 1) - Decimal::from(500));
    let fill = account.fills.back().unwrap();
    assert_eq!(fill.dir, "Sell");
    assert_eq!(fill.fee_token, "USDC");
    assert!(sim.resting_orders(None).unwrap().iter().all(|r| r.oid != oid));
}

/// A buy maker's base credit **creates** the balance entry: an account
/// that never held the base gets its served name (`coin: "PURR"`), not an
/// empty row — the maker path used to insert `{"coin": "", "token": 1}`
/// (measured live 2026-11-23). The economics are the venue's: the maker
/// buys 500 PURR at 0.0745, pays exactly the notional, and the 0.040 %
/// fee arrives net in the received token (0.2 PURR).
#[test]
fn a_spot_maker_credit_names_the_token_it_creates() {
    let feed = spot_feed();
    let (sim, a) = spot_account(&feed, "1000");
    let mut buy = spot_order(Side::Buy, "500", Some("0.0745"));
    buy.tif = Tif::Alo;
    let placed = sim.place(&feed, a, &buy).expect("inside the spread, it rests");
    let oid = placed.resting.expect("rests");

    // B crosses it as a taker sell (it buys base off the book first).
    let b = Address::repeat_byte(0x5d);
    sim.deal(
        &feed,
        &Deal {
            address: b,
            class: DealClass::Spot,
            coin: None,
            dex: None,
            amount: "1000".parse().unwrap(),
        },
    )
    .unwrap();
    sim.place(&feed, b, &spot_order(Side::Buy, "1000", Some("0.08")))
        .expect("the ask has size");
    let placed = sim
        .place(&feed, b, &spot_order(Side::Sell, "500", Some("0.0745")))
        .expect("crosses the resting bid");
    assert_eq!(placed.fill.expect("filled").total_sz, Decimal::from(500));

    let account = sim.account(a).unwrap().expect("the account");
    let purr = account.spot.get(&1).expect("the credit creates the base entry");
    assert_eq!(purr.coin, "PURR", "the served name rides the credit");
    assert_eq!(purr.hold, Decimal::ZERO);
    // 500 − 37.25 × 0.0004 / 0.0745 = 499.8 PURR; USDC debited 37.25.
    assert_eq!(purr.total, Decimal::from(500) - Decimal::new(2, 1));
    let usdc = account.spot.get(&0).unwrap();
    assert_eq!(usdc.total, Decimal::from(1000) - Decimal::new(3_725, 2));
    let fill = account.fills.back().unwrap();
    assert_eq!(fill.dir, "Buy");
    assert_eq!(fill.fee_token, "PURR");
    assert!(sim.resting_orders(None).unwrap().iter().all(|r| r.oid != oid));
}

/// **Post-only on a spot pair is the maker's promise.** An ALO that would
/// take is refused with the venue's string (it must never pay the 7 bp
/// taker fee by accident), and a non-crossing one rests with its balance
/// held exactly like a Gtc — with the same self-cross refusal.
#[test]
fn a_spot_post_only_order_refuses_to_take_and_rests_when_passive() {
    let feed = spot_feed();
    let (sim, a) = spot_account(&feed, "1000");
    let mut taking = spot_order(Side::Buy, "100", Some("0.075"));
    taking.tif = Tif::Alo;
    let err = sim.place(&feed, a, &taking).expect_err("the ask is 0.075");
    assert!(
        err.to_string()
            .contains("Post only order would have immediately matched"),
        "{err}"
    );
    let mut passive = spot_order(Side::Buy, "1000", Some("0.0745"));
    passive.tif = Tif::Alo;
    let placed = sim.place(&feed, a, &passive).expect("inside the spread it rests");
    assert!(placed.fill.is_none(), "a post-only order never takes");
    let oid = placed.resting.expect("it rests");
    let usdc = sim.account(a).unwrap().unwrap().spot.get(&0).cloned().unwrap();
    assert_eq!(usdc.hold, Decimal::new(745, 1), "1000 × 0.0745 held");
    // Crossing one's own resting buy is a match, so the sell is refused.
    let mut own_cross = spot_order(Side::Sell, "100", Some("0.0745"));
    own_cross.tif = Tif::Alo;
    let err = sim.place(&feed, a, &own_cross).expect_err("crosses its own buy");
    assert!(
        err.to_string()
            .contains("Post only order would have immediately matched"),
        "{err}"
    );
    assert!(
        sim.resting_by_oid(a, oid).unwrap().is_some(),
        "the refused sell did not disturb the resting buy"
    );
}

/// **The spot lane applies the venue's price rule.** PURR has 2 size
/// decimals, so a spot price carries at most 8 − 2 = 6 decimals and never
/// more than 5 significant figures. Both orders below would have crossed
/// the 0.075 ask and filled; the venue refuses them, and one sent through
/// CoreWriter is dropped there without a revert.
#[test]
fn a_spot_order_off_the_price_grid_is_refused() {
    let feed = spot_feed();
    let (sim, a) = spot_account(&feed, "1000");
    // Six significant figures.
    let err = sim
        .place(&feed, a, &spot_order(Side::Buy, "1000", Some("0.0800001")))
        .expect_err("7 decimals on a 6-decimal grid");
    assert!(err.to_string().contains("divisible by tick size"), "{err}");
    let err = sim
        .place(&feed, a, &spot_order(Side::Buy, "1000", Some("0.123456")))
        .expect_err("6 significant figures");
    assert!(err.to_string().contains("5 significant figures"), "{err}");
    // On the grid: 5 significant figures, 6 decimals — it fills.
    let placed = sim
        .place(&feed, a, &spot_order(Side::Buy, "1000", Some("0.080001")))
        .expect("a price on the grid is served");
    assert!(placed.fill.is_some());
    // An integer price is always valid, whatever its length.
    let placed = sim
        .place(&feed, a, &spot_order(Side::Buy, "200", Some("1234567")))
        .expect("an integer price is always on the grid");
    assert!(placed.fill.is_some());
}

/// The venue's $10 minimum applies to spot too.
#[test]
fn a_spot_order_below_the_minimum_value_is_refused() {
    let feed = spot_feed();
    let (sim, a) = spot_account(&feed, "1000");
    let err = sim
        .place(&feed, a, &spot_order(Side::Buy, "10", Some("0.08")))
        .expect_err("10 PURR is 0.75 USD");
    assert!(err.to_string().contains("too small"), "{err}");
}

/// A fill's leverage is the position's, the account's setting, or the
/// live asset's max — never a fabricated 20× when the meta is missing or
/// the coin is unknown.
#[test]
fn leverage_requires_the_live_meta_for_a_flat_account() {
    let feed = feed_with_book(
        book("ETH", &[("100", "2")], &[("101", "2")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    assert_eq!(
        sim.leverage_for(a, "ETH", feed.registry_of("").as_ref()).unwrap(),
        10
    );
    let err = sim
        .leverage_for(a, "NOPE", feed.registry_of("").as_ref())
        .unwrap_err();
    assert!(matches!(err, Error::NotFound { .. }), "{err}");
    let err = sim.leverage_for(a, "ETH", None).unwrap_err();
    assert!(matches!(err, Error::Warming), "{err}");
}

/// An order for an account the sim has never seen is refused by name: a
/// resting order with no margin check would later fill unmargined.
#[test]
fn an_order_for_an_unsimulated_account_is_refused() {
    let feed = feed_with_book(
        book("ETH", &[("100", "2")], &[("101", "2")]),
        meta_with("ETH", 10),
    );
    let sim = crate::sim::memory();
    let a = Address::repeat_byte(0xaa);
    let order = Order {
        limit_px: Some("100".parse().unwrap()),
        tif: Tif::Gtc,
        ..ioc(Side::Buy, "1")
    };
    let err = sim.place(&feed, a, &order).unwrap_err();
    assert!(matches!(err, Error::BadRequest { .. }), "{err}");
    assert!(
        err.to_string().contains("not simulated"),
        "the refusal names the missing account: {err}"
    );
}

/// A resting order whose account vanished is never re-margined as if it
/// had margin: the match-time check cancels it instead.
#[test]
fn a_resting_order_without_an_account_is_not_remargined() {
    let feed = feed_with_book(
        book("ETH", &[("100", "2")], &[("101", "2")]),
        meta_with("ETH", 10),
    );
    let sim = crate::sim::memory();
    let resting = RestingOrder {
        oid: 1,
        account: Address::repeat_byte(0xaa).into(),
        coin: "ETH".into(),
        side: Side::Buy,
        px: "100".parse().unwrap(),
        sz: "1".parse().unwrap(),
        orig_sz: "1".parse().unwrap(),
        reduce: Reduce::Any,
        tif: Tif::Gtc,
        cloid: None,
        trigger: None,
        placed_ms: 0,
        filled_sz: Decimal::ZERO,
        filled_ntl: Decimal::ZERO,
        builder: None,
        spot_hold: None,
    };
    assert!(!sim.remargin_ok(&feed, &resting).unwrap());
}

/// An unknown coin refuses by name (404), never the warming shape: a
/// name the meta does not carry cannot warm up (measured: it read as
/// `503 warming up`, a transient shape that invites infinite retries). A
/// *configured* market with no served data keeps the warming shape — the
/// two faults stay distinct (the l2Book read's 200-null principle).
#[test]
fn an_unknown_coin_refuses_by_name_a_bare_market_still_warms() {
    let feed = feed_with_book(
        book("ETH", &[("100", "2")], &[("101", "2")]),
        meta_of(&[("ETH", 10), ("SOL", 10)]),
    );
    let (sim, a) = funded_sim(&feed, "1000");

    let err = sim
        .order(
            &feed,
            a,
            &Order {
                coin: "NOPE".into(),
                ..ioc(Side::Buy, "1")
            },
        )
        .unwrap_err();
    assert!(matches!(err, Error::NotFound { .. }), "{err:?}");

    let err = sim
        .order(
            &feed,
            a,
            &Order {
                coin: "SOL".into(),
                ..ioc(Side::Buy, "1")
            },
        )
        .unwrap_err();
    assert!(matches!(err, Error::Warming), "{err:?}");
}

/// I3: the fill moves the book and the position, never the mark.
#[test]
fn a_fill_moves_the_book_never_the_mark() {
    let feed = feed_with_book(
        book("ETH", &[("100", "2")], &[("101", "2")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    let mark_before = feed.mark("ETH").unwrap();

    let fill = sim.order(&feed, a, &ioc(Side::Buy, "1.5")).unwrap();
    assert_eq!(fill.total_sz, "1.5".parse().unwrap());
    assert_eq!(fill.avg_px, "101".parse().unwrap());
    // I3: the mark is untouched.
    assert_eq!(feed.mark("ETH").unwrap(), mark_before);
    // The position moved: size and the size-weighted entry.
    let account = sim.account(a).unwrap().unwrap();
    let p = account.positions.get("ETH").unwrap();
    assert_eq!(p.szi, "1.5".parse().unwrap());
    assert_eq!(p.entry_px, "101".parse().unwrap());
    // The identity the consumer gates on stays exact.
    let served =
        crate::render::clearinghouse(&account, &feed, &crate::sim::hl(), "", 0).unwrap();
    assert!(
        crate::render::identity_holds(&served),
        "the identity stays exact"
    );
}

/// I1: only the consumed levels are owned — a second order sees the first
/// one's impact, and an untouched level keeps its live size.
#[test]
fn consumption_is_level_scoped_and_accumulates() {
    let feed = feed_with_book(
        book("ETH", &[("100", "5")], &[("101", "1"), ("102", "1")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "10000");
    // Take the whole 101 ask; the 102 ask stays live.
    sim.order(&feed, a, &ioc(Side::Buy, "1")).unwrap();
    let served = feed.book("ETH", 0).unwrap();
    assert_eq!(served.levels[1].len(), 1, "the consumed ask left the book");
    assert_eq!(served.levels[1][0].px, "102".parse().unwrap());
    assert_eq!(
        served.levels[0][0].sz,
        "5".parse().unwrap(),
        "the bid is live"
    );
    assert_eq!(feed.owned_levels(), 1);
    // A second order walks into the next level.
    let fill = sim.order(&feed, a, &ioc(Side::Buy, "1")).unwrap();
    assert_eq!(fill.avg_px, "102".parse().unwrap());
    assert_eq!(feed.owned_levels(), 2);
}

/// I2/I6: a live update refreshes the unowned levels, keeps the owned
/// delta, and prunes the records the market moved past.
#[test]
fn live_updates_keep_the_delta_and_prune_stale_records() {
    let feed = feed_with_book(
        book("ETH", &[], &[("101", "1"), ("102", "1")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    sim.order(&feed, a, &ioc(Side::Buy, "1")).unwrap();
    // The live book refreshes 101 with a bigger size: the delta persists
    // (served = live − consumed) and the untouched 102 refreshes verbatim.
    feed.put_book(book("ETH", &[], &[("101", "3"), ("102", "7")]), 10);
    let served = feed.book("ETH", 0).unwrap();
    assert_eq!(
        served.levels[1][0].sz,
        "2".parse().unwrap(),
        "3 live − 1 consumed"
    );
    assert_eq!(served.levels[1][1].sz, "7".parse().unwrap());
    assert_eq!(feed.owned_levels(), 1);
    // The market moves past 101: the record is pruned, never re-owned.
    feed.put_book(book("ETH", &[], &[("102", "7")]), 20);
    assert_eq!(feed.owned_levels(), 0);
    let served = feed.book("ETH", 0).unwrap();
    assert_eq!(served.levels[1][0].px, "102".parse().unwrap());
}

/// I4: the book hand-back restores the live book exactly.
#[test]
fn hand_back_restores_the_live_book() {
    let feed = feed_with_book(book("ETH", &[], &[("101", "2")]), meta_with("ETH", 10));
    let (sim, a) = funded_sim(&feed, "1000");
    sim.order(&feed, a, &ioc(Side::Buy, "1")).unwrap();
    assert_eq!(
        feed.book("ETH", 0).unwrap().levels[1][0].sz,
        "1".parse().unwrap()
    );
    feed.clear_book("ETH").unwrap();
    assert_eq!(
        feed.book("ETH", 0).unwrap().levels[1][0].sz,
        "2".parse().unwrap()
    );
    assert_eq!(feed.owned_levels(), 0);
}

/// A reducing fill realizes its PnL into the perp balance.
#[test]
fn a_reduce_realizes_pnl() {
    let feed = feed_with_book(
        book("ETH", &[("100", "5")], &[("101", "5")]),
        meta_with("ETH", 10),
    );
    // The test is the PnL identity, not funding: the fills settle funding
    // (a sub-nano term with the fixture's tiny rate) — pin it to zero so
    // the assertion is exact.
    feed.own_funding("ETH", Decimal::ZERO, None).unwrap();
    let (sim, a) = funded_sim(&feed, "1000");
    sim.order(&feed, a, &ioc(Side::Buy, "2")).unwrap();
    let before = sim.account(a).unwrap().unwrap().perp_balance("");
    // Sell 1 at 100: closed 1·(100 − 101) = −1.
    sim.order(&feed, a, &reduce(Side::Sell, "1")).unwrap();
    let after = sim.account(a).unwrap().unwrap().perp_balance("");
    // Realized −1, minus the reduce's own taker fee (100 notional × 4.5 bps).
    let fee = Decimal::from(100) * taker_fee();
    assert_eq!(
        after,
        before - Decimal::ONE - fee,
        "realized −1 net of the fee"
    );
    // The position is 1 long at 101, still.
    let account = sim.account(a).unwrap().unwrap();
    let p = account.positions.get("ETH").unwrap();
    assert_eq!(p.szi, Decimal::ONE);
    assert_eq!(p.entry_px, "101".parse().unwrap());
}

/// The limit stops the walk (both directions), and the depth check is by
/// name.
#[test]
fn the_limit_stops_the_walk() {
    let feed = feed_with_book(
        book("ETH", &[("100", "1")], &[("101", "1")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    let mut o = ioc(Side::Buy, "1");
    o.limit_px = Some("100.5".parse().unwrap());
    let err = sim.order(&feed, a, &o).unwrap_err();
    assert!(
        format!("{err}").contains("could not immediately match"),
        "{err}"
    );
    let mut o = ioc(Side::Sell, "1");
    o.limit_px = Some("100.5".parse().unwrap());
    let err = sim.order(&feed, a, &o).unwrap_err();
    assert!(
        format!("{err}").contains("could not immediately match"),
        "{err}"
    );
}

/// A stale live book refuses by name; a scripted book for the same coin
/// is the scenario's present and fills.
#[test]
fn a_stale_live_book_refuses_but_a_scripted_one_fills() {
    let feed = feed_with_book(
        book("ETH", &[("100", "5")], &[("101", "5")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    // Age the live book (and its ctx) past the shared window. The book's
    // own stamp is the gate: a REST-only book stall leaves the ctx lane
    // advancing, so a ctx-only age would not refuse the stale book.
    let old = crate::now_ms() - MarketFeed::MAX_STALE_MS - 1_000;
    feed.put_ctx("ETH".into(), crate::wire::test_ctx("100", "100"), old);
    feed.put_book(book("ETH", &[("100", "5")], &[("101", "5")]), old);
    let err = sim.order(&feed, a, &ioc(Side::Buy, "0.1")).unwrap_err();
    assert!(format!("{err}").contains("stale"), "{err}");
    // The scenario scripts the coin: its present is never stale.
    feed.own_book(&book("ETH", &[("100", "5")], &[("101", "5")]))
        .unwrap();
    let fill = sim.order(&feed, a, &ioc(Side::Buy, "0.1")).unwrap();
    assert_eq!(fill.total_sz, "0.1".parse().unwrap());
}

/// The venue settles funding at the trade: a fill accrues to now on the
/// *pre-fill* size and restarts `cumFunding.sinceChange`.
#[test]
fn a_fill_settles_funding_and_restarts_since_change() {
    let feed = feed_with_book(
        book("ETH", &[("100", "5")], &[("101", "5")]),
        meta_with("ETH", 10),
    );
    // The shared fixture is rate-free (see `test_ctx`); this test is
    // about funding, so its ctx carries the published hourly rate.
    feed.put_ctx(
        "ETH".into(),
        crate::wire::funding_ctx("101", "101"),
        crate::now_ms(),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    sim.order(&feed, a, &ioc(Side::Buy, "0.1")).unwrap();
    // An hour passes, then a second fill: the pre-fill size pays the
    // hour, and the change restarts since-change.
    sim.advance(&feed, 3600, 1).unwrap();
    sim.order(&feed, a, &ioc(Side::Buy, "0.1")).unwrap();
    let p = sim
        .account(a)
        .unwrap()
        .unwrap()
        .positions
        .remove("ETH")
        .unwrap();
    assert_ne!(p.funding_all_time, Decimal::ZERO, "the hour was paid");
    assert_eq!(
        p.funding_since_change,
        Decimal::ZERO,
        "the size change restarts since-change"
    );
    assert_ne!(
        p.funding_since_open,
        Decimal::ZERO,
        "since-open keeps accruing"
    );
}

/// The venue's tick/lot rules and the $10 minimum refuse by name; an
/// integer price of any width is always valid.
#[test]
fn tick_lot_and_minimum_refuse_by_name() {
    let feed = feed_with_book(
        book("ETH", &[("100", "5")], &[("101", "5")]),
        meta_with("ETH", 4),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    // 5 decimals > szDecimals 4.
    let err = sim.order(&feed, a, &ioc(Side::Buy, "0.00001")).unwrap_err();
    assert!(format!("{err}").contains("szDecimals"), "{err}");
    // 3 decimals > 6 − 4: the venue's tick-size refusal.
    let mut o = ioc(Side::Buy, "1");
    o.limit_px = Some("100.123".parse().unwrap());
    let err = sim.order(&feed, a, &o).unwrap_err();
    assert!(format!("{err}").contains("divisible by tick size"), "{err}");
    // 6 significant figures.
    let mut o = ioc(Side::Buy, "1");
    o.limit_px = Some("12345.6".parse().unwrap());
    let err = sim.order(&feed, a, &o).unwrap_err();
    assert!(format!("{err}").contains("significant"), "{err}");
    // 1 × 5 = 5 < the $10 minimum.
    let mut o = ioc(Side::Buy, "1");
    o.limit_px = Some("5".parse().unwrap());
    let err = sim.order(&feed, a, &o).unwrap_err();
    assert!(format!("{err}").contains("minimum"), "{err}");
    // 0.1 × 101 = 10.1 ≥ the minimum: valid.
    let mut o = ioc(Side::Buy, "0.1");
    o.limit_px = Some("101".parse().unwrap());
    assert!(sim.order(&feed, a, &o).is_ok(), "a valid order fills");
}

/// The $10 minimum **exempts a reduce-only order that fully closes the
/// position** (exchange docs: "an order that exactly closes a position
/// with reduce-only bypasses this minimum"). Measured live 2026-11-22: a
/// `0.006 ETH` long worth `$9.98` could not be sold — the mirror stranded a
/// position the real venue lets out, and a dust liquidation would be
/// refused by the book and escalate to the vault.
#[test]
fn a_reduce_only_full_close_below_the_minimum_is_accepted() {
    let feed = feed_with_book(
        book("ETH", &[("98.6", "5")], &[("98.8", "5")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "100");
    // 0.1013 × 98.8 = 10.0104 ≥ $10 to open; at the bid it is 9.988.
    let mut open = ioc(Side::Buy, "0.1013");
    open.limit_px = Some("98.8".parse().unwrap());
    sim.order(&feed, a, &open).expect("the open clears the minimum");
    // A partial reduce-only is not a full close: the minimum still binds.
    let mut partial = ioc(Side::Sell, "0.05");
    partial.reduce_only = true;
    partial.limit_px = Some("98.6".parse().unwrap());
    let err = sim.order(&feed, a, &partial).unwrap_err();
    assert!(format!("{err}").contains("minimum"), "{err}");
    // A full close without the reduce-only flag is not the exempt shape.
    let mut close_any = ioc(Side::Sell, "0.1013");
    close_any.limit_px = Some("98.6".parse().unwrap());
    let err = sim.order(&feed, a, &close_any).unwrap_err();
    assert!(format!("{err}").contains("minimum"), "{err}");
    // The full reduce-only close is accepted and leaves the book flat.
    let mut close = ioc(Side::Sell, "0.1013");
    close.reduce_only = true;
    close.limit_px = Some("98.6".parse().unwrap());
    let fill = sim.order(&feed, a, &close).expect("the exempt close fills");
    assert_eq!(fill.total_sz, "0.1013".parse().unwrap());
    assert!(
        sim.account(a)
            .unwrap()
            .unwrap()
            .positions
            .get("ETH")
            .is_none_or(|p| p.szi.is_zero()),
        "the position is flat"
    );
}

/// **A reduce-only order larger than the position is capped to it, not
/// refused.** The real venue caps the close (its status carries `origSz` =
/// requested, `sz` = what the position allowed); the mirror used to walk
/// the requested size and then refuse the whole fill
/// (`fill.size > old.abs()`), so a flatten that sized from a stale read
/// could never complete. Now the walk sees the capped size, the position
/// closes exactly, and nothing flips.
#[test]
fn a_reduce_only_order_larger_than_the_position_is_capped_to_it() {
    let feed = feed_with_book(
        book("ETH", &[("100", "5")], &[("101", "5")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    sim.order(&feed, a, &ioc(Side::Buy, "0.1")).unwrap();
    let mut oversized = reduce(Side::Sell, "0.5");
    oversized.limit_px = Some("100".parse().unwrap());
    let fill = sim
        .order(&feed, a, &oversized)
        .expect("the capped close fills");
    assert_eq!(
        fill.total_sz,
        "0.1".parse().unwrap(),
        "the venue caps at the position"
    );
    assert!(
        sim.account(a)
            .unwrap()
            .unwrap()
            .positions
            .get("ETH")
            .is_none_or(|p| p.szi.is_zero()),
        "flat, never short"
    );
    // The same oversize in the position's own direction still refuses:
    // capping must not turn an increase into a close.
    sim.order(&feed, a, &ioc(Side::Buy, "0.1")).unwrap();
    let err = sim
        .order(&feed, a, &reduce(Side::Buy, "0.5"))
        .unwrap_err();
    assert!(
        format!("{err}").contains("Reduce only order would increase position."),
        "{err}"
    );
}

/// **A marketable GTC is refused whole, before it trades a slice.** A GTC
/// sized past the account's margin but crossing real depth used to take
/// its fill and *then* fail the remainder's margin check, so the client saw
/// "Insufficient margin to place order." after being filled (measured
/// 2026-11-23: a 120-lot SNDK GTC took 11.988 and errored). The venue
/// refuses an order it cannot carry without trading any of it: no fill, no
/// position, the balance untouched.
#[test]
fn a_marketable_gtc_is_refused_whole_before_it_trades() {
    // $10 of margin at 10x carries ~$100 of ETH at ~101: ~0.99 units. The
    // ask depth is 5 units, so a 3-unit GTC crosses ~$303 and cannot be
    // carried whole -- but it would fill ~1 unit before hitting the wall.
    let feed = feed_with_book(
        book("ETH", &[("100", "5")], &[("101", "5")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "10");
    let mut gtc = Order {
        coin: "ETH".into(),
        is_buy: true,
        size: "3".parse().unwrap(),
        limit_px: Some("101".parse().unwrap()),
        tif: Tif::Gtc,
        reduce_only: false,
        cloid: None,
        trigger: None,
    };
    let err = sim.place(&feed, a, &gtc).unwrap_err();
    assert!(
        format!("{err}").contains("Insufficient margin to place order."),
        "refused up front: {err}"
    );
    let account = sim.account(a).unwrap().unwrap();
    assert!(
        account.positions.get("ETH").is_none_or(|p| p.szi.is_zero()),
        "no slice traded before the refusal"
    );
    assert_eq!(
        account.perp_balance(""),
        "10".parse().unwrap(),
        "the balance is untouched"
    );
    // A GTC the account *can* carry the whole of still fills part and rests
    // the rest under one oid (the venue's rule, unchanged).
    gtc.size = "0.5".parse().unwrap();
    let placed = sim.place(&feed, a, &gtc).unwrap();
    assert!(placed.fill.is_some(), "the affordable GTC takes its slice");
}

/// **An order that never rests still ends, visibly.** A full IOC take left
/// no terminal row, so `orderStatus` could not answer for it and
/// `orderUpdates` never pushed `filled` (measured 2026-11-23: an IOC fill
/// produced zero `orderUpdates` frames while its `userFills` fired). The
/// venue records it terminal; the mirror now does too -- `Filled` for a
/// full take, `Canceled` for an IOC's unfilled remainder.
#[test]
fn an_order_that_never_rests_is_terminal_and_visible() {
    let feed = feed_with_book(
        book("ETH", &[("100", "5")], &[("101", "5")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    let placed = sim.place(&feed, a, &ioc(Side::Buy, "0.1")).unwrap();
    let fill = placed.fill.expect("the IOC takes the visible depth");
    let terminal = sim
        .terminal_by_oid(a, fill.oid)
        .unwrap()
        .expect("a full IOC take is terminal, not invisible");
    assert_eq!(terminal.status, TerminalStatus::Filled);
    assert_eq!(terminal.filled_sz, "0.1".parse().unwrap());
    assert!(terminal.avg_px > Decimal::ZERO);
    // An IOC that only partly fills records the unfilled remainder as
    // canceled, with what did fill kept.
    sim.place(&feed, a, &ioc(Side::Sell, "0.1")).unwrap();
    let mut partial = ioc(Side::Buy, "6");
    partial.limit_px = Some("101".parse().unwrap());
    let placed = sim.place(&feed, a, &partial).unwrap();
    let fill = placed.fill.expect("it takes the visible depth");
    assert!(fill.total_sz > Decimal::ZERO && fill.total_sz < "6".parse().unwrap());
    let terminal = sim
        .terminal_by_oid(a, fill.oid)
        .unwrap()
        .expect("the partial IOC is terminal too");
    assert_eq!(terminal.status, TerminalStatus::Canceled);
    assert_eq!(terminal.filled_sz, fill.total_sz);
    assert_eq!(
        terminal.order.sz,
        "6".parse::<Decimal>().unwrap() - fill.total_sz,
        "the unfilled remainder is the canceled size"
    );
}

/// **One order, one oid — even when it takes part and rests the rest.** A
/// marketable GTC used to fill under one oid and rest the remainder under a
/// second (measured 2026-11-23: fill oid 629, resting oid 630), so
/// `orderStatus(629)` — the oid handed back to the client — answered
/// `unknownOid`. The order's take and its remainder are the same order: the
/// oid is shared, `origSz` is the whole order, `sz` the remainder, and the
/// carried fill makes the eventual terminal average the order's true one.
#[test]
#[allow(clippy::too_many_lines)] // one order's whole lifecycle: take, rest, second-account fill, terminal
fn a_partial_take_and_its_remainder_are_one_order_one_oid() {
    // Ask depth 0.5 at 101: a 1.0 GTC buy takes 0.5 and rests 0.5.
    let feed = feed_with_book(
        book("ETH", &[("100", "5")], &[("101", "0.5")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    let gtc = Order {
        coin: "ETH".into(),
        is_buy: true,
        size: "1".parse().unwrap(),
        limit_px: Some("101".parse().unwrap()),
        tif: Tif::Gtc,
        reduce_only: false,
        cloid: None,
        trigger: None,
    };
    let placed = sim.place(&feed, a, &gtc).unwrap();
    let fill = placed.fill.expect("it takes the top level");
    let rest_oid = placed.resting.expect("the remainder rests");
    assert_eq!(
        fill.oid, rest_oid,
        "the take and the remainder share the order's oid"
    );
    assert_eq!(fill.total_sz, "0.5".parse().unwrap());
    let resting = sim
        .resting_by_oid(a, rest_oid)
        .unwrap()
        .expect("orderStatus finds the order by the oid it was handed");
    assert_eq!(resting.sz, "0.5".parse().unwrap(), "the remainder");
    assert_eq!(resting.orig_sz, "1".parse().unwrap(), "the whole order");
    assert_eq!(resting.filled_sz, "0.5".parse().unwrap(), "the take carried");
    // Still open, so it is not terminal yet.
    assert!(sim.terminal_by_oid(a, rest_oid).unwrap().is_none());
    // Another account sells into A's resting remainder (a self-trade would
    // expire it, so the taker must be distinct). A's order fills the rest
    // and terminalizes under the SAME oid with the whole order's size.
    let b = Address::repeat_byte(0xbb);
    sim.deal(
        &feed,
        &Deal {
            address: b,
            class: DealClass::Perp,
            coin: None,
            dex: None,
            amount: "1000".parse().unwrap(),
        },
    )
    .unwrap();
    sim.place(&feed, b, &Order {
        coin: "ETH".into(),
        is_buy: false,
        size: "0.5".parse().unwrap(),
        limit_px: Some("101".parse().unwrap()),
        tif: Tif::Ioc,
        reduce_only: false,
        cloid: None,
        trigger: None,
    })
    .unwrap();
    let terminal = sim
        .terminal_by_oid(a, rest_oid)
        .unwrap()
        .expect("the filled remainder terminalizes under the same oid");
    assert_eq!(terminal.status, TerminalStatus::Filled);
    assert_eq!(terminal.filled_sz, "1".parse().unwrap(), "the whole order");
    assert_eq!(terminal.order.orig_sz, "1".parse().unwrap());
}

/// The venue's order margin: a resting order reserves its own initial
/// margin at its price, and a placement the account cannot carry is
/// refused with the venue's own string.
#[test]
fn a_resting_order_reserves_its_margin() {
    let feed = feed_with_book(
        book("ETH", &[("100", "5")], &[("101", "5")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "5");
    // $500 notional at 10× needs $50: the thin account cannot rest it.
    let mut rest = ioc(Side::Buy, "5");
    rest.tif = Tif::Gtc;
    rest.limit_px = Some("100".parse().unwrap());
    let err = sim.place(&feed, a, &rest).unwrap_err();
    assert!(
        format!("{err}").contains("Insufficient margin to place order."),
        "{err}"
    );
    // A reduce-only order reserves nothing (it needs a position to
    // reduce: open one first, then rest the close above the market).
    let opened = sim.order(&feed, a, &ioc(Side::Buy, "0.2")).unwrap();
    assert_eq!(opened.total_sz, "0.2".parse().unwrap());
    let mut close = reduce(Side::Sell, "0.2");
    close.tif = Tif::Gtc;
    close.limit_px = Some("105".parse().unwrap());
    assert!(
        sim.place(&feed, a, &close).is_ok(),
        "reduce-only rests free"
    );
}

/// Law (E2-LEV-01, 22 Dec 2026): a post-only order is margined like any order
/// that rests. The venues refuse one the account cannot carry (HL:
/// "Insufficient margin to place order."; Lighter: 21739 at send) and rest
/// one it can. Mutation: the post-only path that only checked the cross
/// rested the $500 order on a $5 account.
#[test]
fn a_post_only_order_reserves_its_margin_like_any_resting_order() {
    let feed = feed_with_book(
        book("ETH", &[("100", "5")], &[("101", "5")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "5");
    // $500 notional at 10x needs $50: the thin account cannot rest it.
    let mut rest = ioc(Side::Buy, "5");
    rest.tif = Tif::Alo;
    rest.limit_px = Some("100".parse().unwrap());
    let err = sim.place(&feed, a, &rest).unwrap_err();
    assert!(format!("{err}").contains("Insufficient margin to place order."), "{err}");
    assert_eq!(err.refusal(), Some(diorama_market::Refusal::Margin));
    assert!(sim.resting_orders(Some(a.into())).unwrap().is_empty(), "nothing rests");
    // $40 at 10x needs $4: it rests.
    rest.size = "0.4".parse().unwrap();
    assert!(sim.place(&feed, a, &rest).is_ok(), "a post-only order the account can carry rests");
}

/// The venue's reduce-only placement rule (docs' error responses, `Order /
/// ReduceOnly`): an order that cannot reduce the position it names is
/// refused now, with the venue's string — never a resting order that can
/// only ever be refused at fill time.
#[test]
fn a_reduce_only_order_with_nothing_to_reduce_is_refused() {
    let feed = feed_with_book(
        book("ETH", &[("100", "5")], &[("101", "5")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    // Flat: nothing to reduce, in either direction.
    for side in [Side::Buy, Side::Sell] {
        let mut o = reduce(side, "0.2");
        o.tif = Tif::Gtc;
        o.limit_px = Some("105".parse().unwrap());
        let err = sim.place(&feed, a, &o).unwrap_err();
        assert!(
            format!("{err}").contains("Reduce only order would increase position."),
            "{err}"
        );
    }
    // Long: the same side would increase it; the other side reduces it.
    sim.order(&feed, a, &ioc(Side::Buy, "0.2")).unwrap();
    let mut same_side = reduce(Side::Buy, "0.2");
    same_side.tif = Tif::Gtc;
    same_side.limit_px = Some("99".parse().unwrap());
    let err = sim.place(&feed, a, &same_side).unwrap_err();
    assert!(
        format!("{err}").contains("Reduce only order would increase position."),
        "{err}"
    );
    let mut closing = reduce(Side::Sell, "0.2");
    closing.tif = Tif::Gtc;
    closing.limit_px = Some("105".parse().unwrap());
    assert!(sim.place(&feed, a, &closing).is_ok(), "the close rests");
}

/// A resting reduce-only order is canceled, not refused on every tick,
/// once its position is gone: the venue does not keep an order that can
/// never reduce anything.
#[test]
fn a_resting_reduce_only_order_is_canceled_when_its_position_is_gone() {
    let feed = feed_with_book(
        book("ETH", &[("100", "5")], &[("101", "5")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    sim.order(&feed, a, &ioc(Side::Buy, "0.2")).unwrap();
    // The close rests above the market (inside the ask, so a later book
    // move crosses it).
    let mut close = reduce(Side::Sell, "0.2");
    close.tif = Tif::Gtc;
    close.limit_px = Some("105".parse().unwrap());
    let oid = sim.place(&feed, a, &close).unwrap().resting.unwrap();
    // Another order closes the position while the close still rests.
    sim.order(&feed, a, &ioc(Side::Sell, "0.2")).unwrap();
    // The book crosses the resting close; the tick must cancel it.
    let crossed = book("ETH", &[("106", "5")], &[("108", "5")]);
    let crossed = feed_with_book(crossed, meta_with("ETH", 10));
    sim.run_resting(&crossed, crate::now_ms() + 1).unwrap();
    assert!(
        sim.resting_by_oid(a, oid).unwrap().is_none(),
        "a close with no position must not keep resting"
    );
}

/// **A unified account trades against its spot collateral.** The served
/// perp summary carries the spot-funded margin as cash (the real venue's
/// `hold + unrealized`), and the order lane's placement and post-fill
/// checks count the unified spot USDC. Without this, the product's unified
/// agent — whose note arrives in the spot class — cannot open its perp
/// hedge at all.
#[test]
#[allow(clippy::too_many_lines)] // the two ledgers and the standard arm in one test
fn a_unified_account_trades_against_its_spot_collateral() {
    let feed = feed_with_book(
        book("ETH", &[("100", "5")], &[("101", "5")]),
        meta_with("ETH", 10),
    );
    feed.put_spot_meta(crate::wire::SpotMeta {
        tokens: vec![crate::wire::SpotToken {
            name: "USDC".into(),
            sz_decimals: 8,
            wei_decimals: 8,
            index: 0,
            is_canonical: true,
            evm_contract: None,
            token_id: None,
            full_name: None,
            deployer_trading_fee_share: Decimal::ZERO,
        }],
        universe: vec![],
    });
    let sim = crate::sim::memory();
    let a = Address::repeat_byte(0xaa);
    sim.deal(
        &feed,
        &Deal {
            address: a,
            class: DealClass::Spot,
            coin: None,
            dex: None,
            amount: "1000".parse().unwrap(),
        },
    )
    .unwrap();
    sim.set_account(
        a,
        serde_json::from_str(r#"{"userAbstraction": "unifiedAccount"}"#).unwrap(),
    )
    .unwrap();

    // $50 notional at 10× needs $5; the spot collateral covers it.
    let fill = sim.order(&feed, a, &ioc(Side::Buy, "0.5")).unwrap();
    assert_eq!(fill.total_sz, "0.5".parse().unwrap());
    let account = sim.account(a).unwrap().unwrap();
    let view = crate::sim::account::view(&account, &feed, &crate::sim::hl(), "").unwrap();
    let hold = crate::sim::account::unified_hold(&account, &feed, 0).unwrap();
    assert!(
        hold > Decimal::ZERO,
        "the position's margin is held on the spot token"
    );
    assert_eq!(
        view.margin_summary.account_value,
        view.perp_account_value + hold,
        "the served unified summary is the perp cash plus the spot-funded margin"
    );
    // The margin is a hold on the one balance, not a debit of it; the
    // fill's fee is paid from that balance, and no perp class keeps it.
    let fee = sim
        .user_fills(a)
        .unwrap()
        .pop()
        .expect("the open's fill")
        .fee;
    assert!(fee > Decimal::ZERO, "the open pays the taker fee");
    assert_eq!(
        account.spot.get(&0).map(|e| e.total).unwrap_or_default(),
        Decimal::from(1000) - fee,
        "the spot balance pays the fee and nothing else"
    );
    assert_eq!(account.perp_balance(""), Decimal::ZERO);

    // The close at a loss (bought at 101, sold at 100): the realized pnl and
    // the second fee settle in the same balance, the perp summary reads
    // zero, and what may leave the venue is the whole spot balance.
    sim.order(&feed, a, &ioc(Side::Sell, "0.5")).unwrap();
    let close = sim.user_fills(a).unwrap().pop().expect("the close's fill");
    assert_eq!(close.closed_pnl, "-0.5".parse().unwrap());
    let flat = sim.account(a).unwrap().unwrap();
    let spot = flat.spot.get(&0).map(|e| e.total).unwrap_or_default();
    assert_eq!(
        spot,
        Decimal::from(1000) - fee + close.closed_pnl - close.fee
    );
    assert_eq!(flat.perp_balance(""), Decimal::ZERO);
    let view = crate::sim::account::view(&flat, &feed, &crate::sim::hl(), "").unwrap();
    assert_eq!(view.margin_summary.account_value, Decimal::ZERO);
    assert_eq!(view.margin_summary.total_raw_usd, Decimal::ZERO);
    assert_eq!(
        crate::render::available_after_maintenance(&flat, &feed, &crate::sim::hl())
            .unwrap(),
        vec![(0, spot)],
        "a flat unified account may send its whole spot balance"
    );

    // A standard account's spot holdings are not margin: the same balance
    // cannot open the same perp position.
    let sim = crate::sim::memory();
    let b = Address::repeat_byte(0xbb);
    sim.deal(
        &feed,
        &Deal {
            address: b,
            class: DealClass::Spot,
            coin: None,
            dex: None,
            amount: "1000".parse().unwrap(),
        },
    )
    .unwrap();
    let err = sim.order(&feed, b, &ioc(Side::Buy, "0.5")).unwrap_err();
    assert!(
        format!("{err}").contains("Insufficient margin to place order."),
        "{err}"
    );
}

/// The plan's rule: a resting order is re-margined at match time — a maker
/// that cannot carry its fill is canceled (the venue's `marginCanceled`),
/// never filled.
#[test]
#[allow(clippy::too_many_lines)] // one transition table: splitting it would hide the rule
fn a_breaching_maker_is_canceled_at_match_time() {
    // No bids in the served book: the maker's resting bid is the only
    // crossing liquidity, so its cancellation shows up as no fill.
    let feed = feed_with_book(book("ETH", &[], &[("101", "2")]), meta_with("ETH", 10));
    let (sim, maker) = funded_sim(&feed, "1000");
    let taker = Address::repeat_byte(0xbb);
    sim.deal(
        &feed,
        &Deal {
            address: taker,
            class: DealClass::Perp,
            coin: None,
            dex: None,
            amount: "1000".parse().unwrap(),
        },
    )
    .unwrap();
    // $500 notional at 10× needs $50: affordable at placement.
    let mut rest = ioc(Side::Buy, "5");
    rest.tif = Tif::Gtc;
    rest.limit_px = Some("100".parse().unwrap());
    let oid = sim
        .place(&feed, maker, &rest)
        .unwrap()
        .resting
        .expect("a Gtc order rests");
    // The account drains (a loss, a withdrawal — the oracle moved): the
    // match-time re-margin must refuse the fill.
    sim.deal(
        &feed,
        &Deal {
            address: maker,
            class: DealClass::Perp,
            coin: None,
            dex: None,
            amount: "-990".parse().unwrap(),
        },
    )
    .unwrap();
    // The taker crosses at the maker's price.
    let mut cross = ioc(Side::Sell, "1");
    cross.limit_px = Some("100".parse().unwrap());
    let err = sim.place(&feed, taker, &cross).unwrap_err();
    assert!(
        format!("{err}").contains("could not immediately match"),
        "{err}"
    );
    assert!(
        sim.resting_orders(None)
            .unwrap()
            .iter()
            .all(|r| r.oid != oid),
        "the breaching maker is off the book"
    );
    let st = sim.lock_state().unwrap();
    assert_eq!(
        st.terminal.get(&oid).map(|t| t.status),
        Some(TerminalStatus::MarginCanceled)
    );
}

/// The docs' self-trade rule: "Trades between the same address cancel
/// the resting order instead of causing a fill. No fees are deducted,
/// nor does the cancel show up in the trade feed." The taker's own
/// crossed order is expired and the walk continues against the
/// liquidity behind it.
#[test]
fn a_self_crossing_resting_order_expires_and_the_walk_continues() {
    // The user's own bid at 100 sits above the served bid at 98.
    let feed = feed_with_book(
        book("ETH", &[("98", "5")], &[("101", "2")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    let mut rest = ioc(Side::Buy, "1");
    rest.tif = Tif::Gtc;
    rest.limit_px = Some("100".parse().unwrap());
    let oid = sim
        .place(&feed, a, &rest)
        .unwrap()
        .resting
        .expect("a Gtc rests");
    // The same address sells through its own bid: expired, not filled;
    // the served bid behind it takes the fill.
    let sell = ioc(Side::Sell, "1");
    let fill = sim
        .place(&feed, a, &sell)
        .unwrap()
        .fill
        .expect("the served bid fills");
    assert_eq!(fill.total_sz, "1".parse().unwrap());
    assert_eq!(
        fill.avg_px,
        "98".parse().unwrap(),
        "behind the expired order"
    );
    assert!(
        sim.resting_orders(None)
            .unwrap()
            .iter()
            .all(|r| r.oid != oid),
        "the user's own order is off the book"
    );
    // Expired, not filled: the terminal history says canceled.
    let st = sim.lock_state().unwrap();
    assert_eq!(
        st.terminal.get(&oid).map(|t| t.status),
        Some(TerminalStatus::Canceled)
    );
}

/// The same docs sentence reaches the liquidation's close: the account's
/// own crossed resting orders are expired, not matched.
#[test]
fn a_liquidation_expires_the_accounts_own_crossing_order() {
    // The account's own bid at 100 sits above the served bid at 98.
    let feed = feed_with_book(
        book("ETH", &[("98", "5")], &[("101", "2")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    // A long position (the served ask), then a resting bid of its own.
    let mut open = ioc(Side::Buy, "1");
    open.limit_px = Some("101".parse().unwrap());
    sim.place(&feed, a, &open).unwrap();
    let mut rest = ioc(Side::Buy, "1");
    rest.tif = Tif::Gtc;
    rest.limit_px = Some("100".parse().unwrap());
    let oid = sim
        .place(&feed, a, &rest)
        .unwrap()
        .resting
        .expect("a Gtc rests");
    // The close: the account's own bid must be expired; the served bid
    // behind it takes the fill.
    let fill = sim
        .liquidate_position(
            &feed,
            a.into(),
            &LiquidationClose {
                coin: "ETH",
                size: "1".parse().unwrap(),
                limit: None,
                fee: diorama_market::rules::CloseFee::Notional(Decimal::ZERO),
            },
        )
        .unwrap();
    assert_eq!(
        fill.avg_px,
        "98".parse().unwrap(),
        "behind the expired order"
    );
    assert!(
        sim.resting_orders(None)
            .unwrap()
            .iter()
            .all(|r| r.oid != oid),
        "the account's own order is off the book"
    );
}

/// The docs' margining price: "The margin required to open a position is
/// `position_size * mark_price / leverage`" — a resting order reserves at
/// the *mark*, not at its own price (the fixture's mark is the best ask,
/// 101). A deep bid whose own-price margin would fit is refused.
#[test]
fn the_order_margin_reserves_at_the_mark() {
    let feed = feed_with_book(
        book("ETH", &[("50", "50")], &[("101", "50")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "100");
    // 15 × 50 / 10 = 75 at its own price — fits; 15 × 101 / 10 = 151.5 at
    // the mark — refused.
    let mut deep = ioc(Side::Buy, "15");
    deep.tif = Tif::Gtc;
    deep.limit_px = Some("50".parse().unwrap());
    let err = sim.place(&feed, a, &deep).unwrap_err();
    assert!(format!("{err}").contains("Insufficient margin"), "{err}");
    // A size the mark-margin can carry places.
    let mut ok = ioc(Side::Buy, "5");
    ok.tif = Tif::Gtc;
    ok.limit_px = Some("50".parse().unwrap());
    assert!(
        sim.place(&feed, a, &ok).is_ok(),
        "5 × 101 / 10 = 50.5 ≤ 100"
    );
}

/// The docs' transfer rule reaches the isolated margin transfer:
/// "transferring ... includes ... isolated margin transfers", and the
/// margin left must be at least max(initial, 10 % of the notional).
#[test]
fn an_isolated_removal_must_leave_the_transfer_margin() {
    let feed = feed_with_book(
        book("ETH", &[("100", "5")], &[("101", "5")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    sim.order(&feed, a, &ioc(Side::Buy, "1")).unwrap();
    sim.update_isolated_margin(a, "ETH", 200_000_000, &feed)
        .unwrap();
    // 1 ETH at the mark 101: initial = 10.1, the 10 % floor = 10.1 →
    // leaving 5 must refuse; leaving 11 may.
    let err = sim
        .update_isolated_margin(a, "ETH", -195_000_000, &feed)
        .unwrap_err();
    assert!(format!("{err}").contains("below the required"), "{err}");
    sim.update_isolated_margin(a, "ETH", -189_000_000, &feed)
        .unwrap();
    let margin = sim
        .account(a)
        .unwrap()
        .unwrap()
        .positions
        .get("ETH")
        .unwrap()
        .isolated_margin;
    assert_eq!(margin, Decimal::from(11));
}

/// The docs' delisting: "When an asset is delisted, all positions are
/// settled and open orders are cancelled ... After settlement, no new
/// orders will be accepted." The settlement closes at the served oracle
/// (the docs' 1 h TWAP spot oracle, a named simplification); no fee.
#[test]
fn a_delisted_asset_settles_and_refuses_new_orders() {
    let feed = feed_with_book(
        book("ETH", &[("100", "5")], &[("101", "5")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    sim.order(&feed, a, &ioc(Side::Buy, "1")).unwrap(); // long 1 at the ask 101
    let mut rest = ioc(Side::Sell, "1");
    rest.tif = Tif::Gtc;
    rest.limit_px = Some("120".parse().unwrap());
    let oid = sim
        .place(&feed, a, &rest)
        .unwrap()
        .resting
        .expect("a Gtc rests");
    let before = sim.account(a).unwrap().unwrap().perp_balance("");
    // The meta flips to delisted (the operator's act; the feed carries it
    // live) — the next tick settles.
    let mut meta = meta_with("ETH", 10);
    meta.universe[0].is_delisted = Some(true);
    feed.put_meta(meta, crate::now_ms());
    sim.evaluate(&feed).unwrap();
    assert!(
        sim.resting_orders(None)
            .unwrap()
            .iter()
            .all(|r| r.oid != oid),
        "the open order is cancelled"
    );
    let account = sim.account(a).unwrap().unwrap();
    assert!(!account.positions.contains_key("ETH"), "settled flat");
    // Entry 101, the oracle 101 (the fixture's ctx): zero PnL, no fee.
    assert_eq!(account.perp_balance(""), before);
    let err = sim.place(&feed, a, &ioc(Side::Buy, "1")).unwrap_err();
    assert!(format!("{err}").contains("no new orders"), "{err}");
}

/// The docs' open-order limit (the rate-limits page): the 1000th resting
/// order is the last; the next refuses by name (the volume bonus is not
/// modeled — the named simplification above the rule).
#[test]
fn the_open_order_limit_refuses_by_name() {
    let feed = feed_with_book(
        book("ETH", &[("100", "5")], &[("101", "5")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "100000");
    let mut rest = ioc(Side::Sell, "0.1");
    rest.tif = Tif::Gtc;
    rest.limit_px = Some("120".parse().unwrap());
    for i in 0..1000 {
        sim.place(&feed, a, &rest)
            .unwrap_or_else(|e| panic!("order {i}: {e}"));
    }
    let err = sim.place(&feed, a, &rest).unwrap_err();
    assert!(format!("{err}").contains("open-order limit"), "{err}");
}

/// The docs' margin modes and the leverage bound: a strict-isolated or
/// no-cross asset refuses cross leverage, and leverage cannot exceed the
/// asset's max ("any integer between 1 and the max leverage").
#[test]
fn margin_modes_and_the_leverage_bound_refuse_by_name() {
    use crate::wire::MarginMode;
    let mut meta = meta_with("ETH", 10);
    meta.universe[0].margin_mode = Some(MarginMode::StrictIsolated);
    let feed = feed_with_book(book("ETH", &[("100", "5")], &[("101", "5")]), meta);
    let (sim, a) = funded_sim(&feed, "1000");
    let setting = |mode, leverage| crate::sim::account::LeverageSetting { mode, leverage };
    let meta = feed.registry_of("");
    let err = sim
        .set_leverage(
            a,
            "ETH",
            setting(crate::wire::LeverageType::Cross, 10),
            meta.as_ref(),
        )
        .unwrap_err();
    assert!(format!("{err}").contains("does not allow cross"), "{err}");
    assert!(sim
        .set_leverage(
            a,
            "ETH",
            setting(crate::wire::LeverageType::Isolated, 10),
            meta.as_ref(),
        )
        .is_ok());
    let err = sim
        .set_leverage(
            a,
            "ETH",
            setting(crate::wire::LeverageType::Isolated, 999),
            meta.as_ref(),
        )
        .unwrap_err();
    assert!(format!("{err}").contains("max leverage"), "{err}");
}

/// The docs' band: a limit more than 80 % from the oracle is refused by
/// their own string, as the engine's `OracleBand` refusal.
#[test]
fn the_oracle_band_refuses_by_the_docs_string() {
    let feed = feed_with_book(
        book("ETH", &[("100", "5")], &[("101", "5")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    // 300 is ~197 % above the oracle (101): outside the band.
    let mut far = ioc(Side::Buy, "0.2");
    far.limit_px = Some("300".parse().unwrap());
    let err = sim.order(&feed, a, &far).unwrap_err();
    assert!(
        format!("{err}").contains("Order price too far from oracle"),
        "{err}"
    );
    // The kind, which `/exchange`'s pre-validation reads instead of the text.
    assert_eq!(err.refusal(), Some(diorama_market::Refusal::OracleBand));
    // 101 is inside the band.
    let mut ok = ioc(Side::Buy, "0.2");
    ok.limit_px = Some("101".parse().unwrap());
    assert!(sim.order(&feed, a, &ok).is_ok(), "inside the band fills");
}

/// An unknown cap set is not "nothing is capped": the order lane refuses
/// until the venue's `perpsAtOpenInterestCap` answer lands.
#[test]
fn an_unknown_open_interest_cap_set_refuses_orders() {
    let feed = live_feed(
        book("ETH", &[("100", "5")], &[("101", "5")]),
        meta_with("ETH", 25),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    let err = sim.place(&feed, a, &ioc(Side::Buy, "1")).unwrap_err();
    assert!(
        format!("{err}").contains("open-interest caps are not known"),
        "{err}"
    );
}

/// A known empty cap set allows the order (the venue said nothing is
/// capped).
#[test]
fn a_known_empty_open_interest_cap_set_allows_orders() {
    let feed = feed_with_book(
        book("ETH", &[("100", "5")], &[("101", "5")]),
        meta_with("ETH", 25),
    );
    assert_eq!(feed.open_interest_caps(), Some(Vec::new()));
    let (sim, a) = funded_sim(&feed, "1000");
    assert!(sim.place(&feed, a, &ioc(Side::Buy, "1")).is_ok());
}

/// The docs' max order value: $30M at ≥25× (a limit may be 10× that).
#[test]
fn the_order_value_cap_refuses() {
    let feed = feed_with_book(
        book("ETH", &[("100", "5")], &[("101", "5")]),
        meta_with("ETH", 25),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    // 4M ETH at $100 = $400M > 10 × $30M.
    let mut huge = ioc(Side::Buy, "4000000");
    huge.tif = Tif::Gtc;
    huge.limit_px = Some("100".parse().unwrap());
    let err = sim.place(&feed, a, &huge).unwrap_err();
    assert!(format!("{err}").contains("exceeds the maximum"), "{err}");
}

/// The docs' tier-limit string: the resulting notional may not exceed the
/// next tier down's lower bound at the position's leverage.
#[test]
fn the_margin_tier_limit_refuses() {
    let mut meta = meta_with("ETH", 40);
    meta.margin_tables.push((
        7,
        crate::wire::MarginTable {
            description: "test".into(),
            margin_tiers: vec![
                crate::wire::MarginTier {
                    lower_bound: Decimal::ZERO,
                    max_leverage: 40,
                },
                crate::wire::MarginTier {
                    lower_bound: Decimal::from(150_000_000),
                    max_leverage: 20,
                },
            ],
        },
    ));
    meta.universe[0].margin_table_id = Some(7);
    let feed = feed_with_book(book("ETH", &[("100", "5")], &[("101", "5")]), meta);
    let (sim, a) = funded_sim(&feed, "1000");
    // The venue's default leverage caps at 20x: the account sets the 40x.
    sim.set_leverage(
        a,
        "ETH",
        crate::sim::account::LeverageSetting {
            mode: crate::wire::LeverageType::Cross,
            leverage: 40,
        },
        feed.registry_of("").as_ref(),
    )
    .unwrap();
    // 2M ETH at $100 = $200M > the 40× tier's $150M bound (and inside the
    // 10× limit cap, so the tier rule is the one that fires).
    let mut huge = ioc(Side::Buy, "2000000");
    huge.tif = Tif::Gtc;
    huge.limit_px = Some("100".parse().unwrap());
    let err = sim.place(&feed, a, &huge).unwrap_err();
    assert!(
        format!("{err}").contains("exceed margin tier limit"),
        "{err}"
    );
}

/// `updateIsolatedMargin` moves USDC between the balance and the
/// position's margin; the isolated margin is the position's margin.
#[test]
fn isolated_margin_moves_onto_the_position() {
    let feed = feed_with_book(
        book("ETH", &[("100", "5")], &[("101", "5")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    sim.order(&feed, a, &ioc(Side::Buy, "1")).unwrap();
    let before = sim.account(a).unwrap().unwrap().perp_balance("");
    // $100 = 100_000_000 at the docs' 6 decimals.
    sim.update_isolated_margin(a, "ETH", 100_000_000, &feed)
        .unwrap();
    let account = sim.account(a).unwrap().unwrap();
    let p = account.positions.get("ETH").unwrap();
    assert_eq!(p.isolated_margin, Decimal::from(100));
    assert_eq!(p.margin_used, Decimal::from(100));
    assert_eq!(p.leverage, crate::wire::LeverageType::Isolated);
    assert_eq!(account.perp_balance(""), before - Decimal::from(100));
    // And back off the position.
    sim.update_isolated_margin(a, "ETH", -40_000_000, &feed)
        .unwrap();
    let account = sim.account(a).unwrap().unwrap();
    assert_eq!(
        account.positions.get("ETH").unwrap().isolated_margin,
        Decimal::from(60)
    );
    assert_eq!(account.perp_balance(""), before - Decimal::from(60));
}
/// The nonce floor (docs): "the 100 highest nonces are stored per address.
/// Every new transaction must have nonce larger than the smallest nonce in
/// this set and also never have been used before." A nonce pushed out of
/// the retained set must not be replayable.
#[test]
fn a_pruned_nonce_cannot_be_replayed() {
    let sim = crate::sim::memory();
    let signer = Address::repeat_byte(0xbb);
    let now = crate::now_ms();
    for i in 0..101u64 {
        sim.use_nonce(signer, now + i, now).unwrap();
    }
    // Only the 100 highest are kept: the first is below the floor now.
    let refused = sim.use_nonce(signer, now, now);
    assert!(
        refused.is_err(),
        "a nonce below the retained set is refused"
    );
    assert!(refused.unwrap_err().to_string().contains("too low"));
    // The most recent is still "already used", not "too low".
    let used = sim.use_nonce(signer, now + 100, now);
    assert!(used.is_err());
    assert!(used.unwrap_err().to_string().contains("already used"));
    // A fresh nonce above the floor passes.
    sim.use_nonce(signer, now + 101, now).unwrap();
}

/// The venue rejects a fast cancel that refers to a trigger order (docs);
/// a plain cancel of the same trigger succeeds.
#[test]
fn fast_cancel_refuses_trigger_orders() {
    let feed = feed_with_book(
        book("ETH", &[("100", "10")], &[("101", "10")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    let mut t = ioc(Side::Buy, "1");
    t.tif = Tif::Gtc;
    t.limit_px = Some("101".parse().unwrap());
    t.trigger = Some(Trigger {
        is_market: false,
        trigger_px: "110".parse().unwrap(),
        tpsl: Tpsl::Sl,
    });
    let oid = sim
        .place(&feed, a, &t)
        .unwrap()
        .resting
        .expect("the trigger armed");
    let refused = sim.cancel(a, "ETH", oid, CancelSpeed::Fast);
    assert!(refused.is_err(), "a fast cancel refuses the trigger");
    assert!(refused.unwrap_err().to_string().contains("trigger"));
    sim.cancel(a, "ETH", oid, CancelSpeed::Normal).unwrap();
}

/// The trigger direction rule (docs, stated for the stop/take market
/// orders): for a buy, a stop's trigger sits above the mid and a take's
/// below; for a sell, the reverse. A mis-sided trigger would fire
/// immediately, so the venue refuses it at placement.
#[test]
fn a_mis_sided_trigger_is_refused() {
    let feed = feed_with_book(
        book("ETH", &[("100", "10")], &[("101", "10")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    let trigger = |side: Side, tpsl: Tpsl, px: &str| {
        let mut o = ioc(side, "1");
        o.tif = Tif::Gtc;
        o.limit_px = Some("100".parse().unwrap());
        o.trigger = Some(Trigger {
            is_market: true,
            trigger_px: px.parse().unwrap(),
            tpsl,
        });
        o
    };
    // The mid is (100 + 101) / 2 = 100.5.
    let refused = sim.place(&feed, a, &trigger(Side::Buy, Tpsl::Sl, "99"));
    assert!(refused.is_err(), "a stop buy below the mid is refused");
    assert!(refused.unwrap_err().to_string().contains("wrong side"));
    sim.place(&feed, a, &trigger(Side::Buy, Tpsl::Sl, "110"))
        .unwrap();
    let refused = sim.place(&feed, a, &trigger(Side::Sell, Tpsl::Tp, "99"));
    assert!(refused.is_err(), "a take sell below the mid is refused");
    sim.place(&feed, a, &trigger(Side::Sell, Tpsl::Tp, "110"))
        .unwrap();
}

/// **A fired trigger ends its own oid with the venue's `triggered` status**,
/// not `canceled` (which reads as the user's own cancel). The fill belongs
/// to the resulting market order — which carries the trigger's cloid — so
/// `orderStatus(trigger_oid)` is the venue's `triggered` and the cloid
/// resolves to the fill (measured live 2026-11-23: the sim served
/// `canceled` before this).
#[test]
fn a_fired_trigger_reports_the_triggered_status() {
    let feed = feed_with_book(
        book("ETH", &[("100", "10")], &[("101", "10")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    sim.order(&feed, a, &ioc(Side::Buy, "1")).unwrap(); // long 1 at 101
    let mut stop = ioc(Side::Sell, "1");
    stop.tif = Tif::Gtc;
    stop.limit_px = Some("100".parse().unwrap());
    stop.reduce_only = true;
    stop.cloid = Some("0x00000000000000000000000000000077".parse().unwrap());
    stop.trigger = Some(Trigger {
        is_market: true,
        trigger_px: "99".parse().unwrap(),
        tpsl: Tpsl::Sl,
    });
    let oid = sim.place(&feed, a, &stop).unwrap().resting.expect("the stop arms");
    // The mark crosses the stop: the next tick fires it.
    let now = crate::now_ms();
    feed.put_ctx(
        "ETH".into(),
        crate::wire::test_ctx("98", "98"),
        now,
    );
    sim.evaluate(&feed).unwrap();

    let terminal = sim
        .terminal_by_oid(a, oid)
        .unwrap()
        .expect("the trigger's own row");
    assert_eq!(terminal.status, TerminalStatus::Triggered);
    assert_eq!(
        crate::api::info::terminal_status_label(terminal.status),
        "triggered",
        "the served orderStatus vocabulary"
    );
    let fill = sim.user_fills(a).unwrap().pop().expect("the close filled");
    assert_eq!(fill.dir, "Close Long");
    assert_eq!(
        fill.cloid,
        Some("0x00000000000000000000000000000077".parse().unwrap()),
        "the resulting order carries the trigger's cloid"
    );
}

/// The scheduled-cancel cap (docs): "The max number of triggers per day is
/// 10. This trigger count is reset at 00:00 UTC." The count increments
/// when one fires; the 11th schedule of the day is refused.
#[test]
fn scheduled_cancels_are_capped_per_day() {
    let sim = crate::sim::memory();
    let a = Address::repeat_byte(0xaa);
    sim.with_account(a, |acc| {
        *acc.perp_balance_mut("") = Decimal::from(100);
        Ok(())
    })
    .unwrap();
    let now = crate::now_ms();
    for i in 0..10u64 {
        let t = now + 6_000 + i * 1_000;
        sim.schedule_cancel(a, ScheduleCancel::At(t)).unwrap();
        sim.fire_scheduled_cancels(t).unwrap();
    }
    let refused = sim.schedule_cancel(a, ScheduleCancel::At(now + 60_000));
    assert!(refused.is_err(), "the 11th trigger of the day is refused");
    assert!(refused.unwrap_err().to_string().contains("per day"));
}

/// Name-based validation/margin resolves a HIP-3 coin from the
/// account-plane `margin_meta`, not the served default-dex meta: a
/// `xyz:*` order no longer reads as "not in the venue's meta".
#[test]
fn an_xyz_coin_validates_from_the_account_plane_meta() {
    let feed = MarketFeed::memory(vec!["BTC".into(), "xyz:NVDA".into()]);
    let now = crate::now_ms();
    feed.put_meta(meta_with("BTC", 20), now);
    feed.put_ctx("xyz:NVDA".into(), crate::wire::test_ctx("200", "201"), now);
    feed.put_book(book("xyz:NVDA", &[("200", "2")], &[("201", "2")]), now);
    feed.put_oi_caps(Vec::new());
    feed.put_oi_caps_of("xyz", Vec::new());
    let (sim, a) = funded_sim(&feed, "10000");
    let order = Order {
        coin: "xyz:NVDA".into(),
        ..ioc(Side::Buy, "1")
    };
    // Without the dex's meta the name is genuinely outside the venue's
    // universe.
    let err = sim.place(&feed, a, &order).unwrap_err();
    assert!(err.to_string().contains("not in the venue's meta"), "{err}");
    // Folded in, the same order validates and fills on the xyz book, on
    // xyz's own ledger.
    feed.put_dex_meta("xyz".into(), meta_with("xyz:NVDA", 10), now);
    sim.deal(
        &feed,
        &Deal {
            address: a,
            class: DealClass::Perp,
            coin: None,
            dex: Some("xyz".into()),
            amount: Decimal::from(10_000),
        },
    )
    .unwrap();
    let placed = sim.place(&feed, a, &order).unwrap();
    assert_eq!(
        placed.fill.expect("the order fills").avg_px,
        Decimal::from(201)
    );
    let account = sim.account(a).unwrap().unwrap();
    assert_eq!(account.positions["xyz:NVDA"].szi, Decimal::ONE);
}

fn dec(text: &str) -> Decimal {
    text.parse().unwrap()
}

/// The perp balance of a simulated account.
fn balance(sim: &Sim, who: Address) -> Decimal {
    sim.account(who).unwrap().unwrap().perp_balance("")
}

/// Fund `who` with `amount` USDC on the perp side.
fn fund(sim: &Sim, feed: &MarketFeed, who: Address, amount: &str) {
    sim.deal(
        feed,
        &Deal {
            address: who,
            class: DealClass::Perp,
            coin: None,
            dex: None,
            amount: dec(amount),
        },
    )
    .unwrap();
}

/// The builder-fee gate: not approved, above the approval, above the perp
/// cap, then accepted; a later approval overwrites (up or down) and 0
/// revokes.
#[test]
fn the_builder_gate_follows_the_approval_and_the_cap() {
    let sim = crate::sim::memory();
    let owner = Address::repeat_byte(0xaa);
    let builder = Address::repeat_byte(0xbb);
    let refusal = |f: u64| {
        sim.authorize_builder(owner, builder, f)
            .unwrap_err()
            .to_string()
    };
    assert_eq!(refusal(10), "Builder fee has not been approved.");
    assert_eq!(
        sim.max_builder_fee(owner, builder).unwrap(),
        None,
        "untouched"
    );

    sim.approve_builder_fee(owner, builder, 50).unwrap();
    assert_eq!(sim.max_builder_fee(owner, builder).unwrap(), Some(50));
    assert_eq!(
        sim.authorize_builder(owner, builder, 50).unwrap(),
        BuilderFee { builder, f: 50 }
    );
    assert!(
        refusal(51).contains("exceeds the 50 tenths of a basis point"),
        "{}",
        refusal(51)
    );
    // The perp cap is named even when the approval is larger (the agent
    // contract approves up to 1000, the venue's perp orders cap at 100).
    sim.approve_builder_fee(owner, builder, 1_000).unwrap();
    assert!(
        refusal(101).contains("perp builder fee cap of 100"),
        "{}",
        refusal(101)
    );
    assert!(sim.authorize_builder(owner, builder, 100).is_ok());
    // The venue sets the maximum: a later approval overwrites.
    sim.approve_builder_fee(owner, builder, 20).unwrap();
    assert_eq!(sim.max_builder_fee(owner, builder).unwrap(), Some(20));
    assert!(refusal(21).contains("exceeds the 20"));
    // Another builder is not approved; 0 revokes.
    let other = Address::repeat_byte(0xcc);
    assert_eq!(
        sim.authorize_builder(owner, other, 1)
            .unwrap_err()
            .to_string(),
        "Builder fee has not been approved."
    );
    sim.approve_builder_fee(owner, builder, 0).unwrap();
    assert_eq!(sim.max_builder_fee(owner, builder).unwrap(), Some(0));
    assert_eq!(refusal(1), "Builder fee has not been approved.");
}

/// A builder-deployed market's fee follows its deployer's scale (HIP-3):
/// scale 1.0 doubles the base tier, a growth-mode market pays a tenth of
/// that, a scale under 1 adds to it, and the default dex's coin (no scale)
/// pays the base tier. Measured on real fills: xyz growth-mode coins cost
/// 0.2 of the base, vntl's 2.0.
#[test]
fn a_builder_dex_fee_follows_the_deployers_scale_and_growth_mode() {
    let mut meta = meta_of(&[("a:X", 10), ("a:G", 10), ("a:LOW", 10), ("BASE", 10)]);
    meta.universe[0].deployer_fee_scale = Some("1.0".into());
    meta.universe[1].deployer_fee_scale = Some("1.0".into());
    meta.universe[1].growth_mode = Some("enabled".into());
    meta.universe[2].deployer_fee_scale = Some("0.5".into());
    let registry = crate::instruments::registry(&meta);
    let m = Some(&registry);
    assert_eq!(
        dex_fee_multiplier(&crate::rules::rules().fees.deployer, m, "a:X"),
        dec("2")
    );
    assert_eq!(
        dex_fee_multiplier(&crate::rules::rules().fees.deployer, m, "a:G"),
        dec("0.2")
    );
    assert_eq!(
        dex_fee_multiplier(&crate::rules::rules().fees.deployer, m, "a:LOW"),
        dec("1.5")
    );
    assert_eq!(
        dex_fee_multiplier(&crate::rules::rules().fees.deployer, m, "BASE"),
        dec("1")
    );
    assert_eq!(
        dex_fee_multiplier(&crate::rules::rules().fees.deployer, None, "a:X"),
        dec("1")
    );
}

/// The taker fee on a growth-mode builder coin is the base fee times its
/// multiplier, on the fill and on the account's balance alike.
#[test]
fn a_take_on_a_growth_mode_builder_coin_pays_the_scaled_fee() {
    let mut meta = meta_with("ETH", 10);
    meta.universe[0].deployer_fee_scale = Some("1.0".into());
    meta.universe[0].growth_mode = Some("enabled".into());
    let feed = feed_with_book(book("ETH", &[("100", "9")], &[("101", "9")]), meta);
    let (sim, a) = funded_sim(&feed, "1000");
    sim.place(&feed, a, &ioc(Side::Buy, "1")).unwrap();
    let fee = dec("101") * taker_fee() * dec("0.2");
    assert_eq!(balance(&sim, a), dec("1000") - fee);
    assert_eq!(sim.user_fills(a).unwrap().remove(0).fee, fee);
}

/// An immediate take with a builder charges `notional * f / 100_000` on
/// top of the taker fee, debits it from the placing account, credits a
/// simulated builder, and the ledger fill carries `builderFee`. An order
/// without a builder is exactly as before.
#[test]
fn a_builder_fee_is_charged_on_the_take_and_credited_to_the_builder() {
    let feed = feed_with_book(
        book("ETH", &[("100", "9")], &[("101", "9")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    let builder = Address::repeat_byte(0xbb);
    fund(&sim, &feed, builder, "10");
    sim.approve_builder_fee(a, builder, 100).unwrap();
    let carried = sim.authorize_builder(a, builder, 50).unwrap();

    // A plain order first: no builder fee anywhere.
    sim.place(&feed, a, &ioc(Side::Buy, "1")).unwrap();
    let taker = dec("101") * taker_fee();
    assert_eq!(balance(&sim, a), dec("1000") - taker);
    assert_eq!(balance(&sim, builder), dec("10"));
    let plain = sim.user_fills(a).unwrap().remove(0);
    assert_eq!(plain.builder_fee, None);
    assert!(serde_json::to_value(&plain)
        .unwrap()
        .get("builderFee")
        .is_none());

    // 2 at 101 = 202 notional; 50 tenths of a bp = 0.05% = 0.101.
    sim.place_with_builder(&feed, a.into(), &ioc(Side::Buy, "2"), Some(carried))
        .unwrap();
    let fee_taker = dec("202") * taker_fee();
    let fee_builder = dec("0.101");
    assert_eq!(
        balance(&sim, a),
        dec("1000") - taker - fee_taker - fee_builder
    );
    assert_eq!(balance(&sim, builder), dec("10") + fee_builder);
    let fill = sim.user_fills(a).unwrap().remove(1);
    assert_eq!(fill.fee, fee_taker, "the exchange fee is unchanged");
    assert_eq!(fill.builder_fee, Some(fee_builder));
    assert_eq!(
        serde_json::to_value(&fill).unwrap()["builderFee"],
        "0.101",
        "served as a decimal string"
    );
}

/// A builder that is not a simulated account is not credited anywhere (and
/// is not created), but the placing account still pays.
#[test]
fn an_unsimulated_builder_is_not_credited() {
    let feed = feed_with_book(
        book("ETH", &[("100", "9")], &[("101", "9")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    let builder = Address::repeat_byte(0xcc);
    let carried = BuilderFee { builder, f: 100 };
    sim.place_with_builder(&feed, a.into(), &ioc(Side::Buy, "1"), Some(carried))
        .unwrap();
    // 101 notional at 0.1% = 0.101.
    assert_eq!(
        balance(&sim, a),
        dec("1000") - dec("101") * taker_fee() - dec("0.101")
    );
    assert!(sim.account(builder).unwrap().is_none(), "never created");
}

/// A resting order keeps its builder: the maker fill that a later taker
/// makes charges it (with the maker fee), and the taker, who carried none,
/// pays none.
#[test]
fn a_resting_order_charges_its_builder_on_the_maker_fill() {
    // No served bids: the resting bid is the only liquidity.
    let feed = feed_with_book(book("ETH", &[], &[("101", "5")]), meta_with("ETH", 10));
    let (sim, maker) = funded_sim(&feed, "1000");
    let taker = Address::repeat_byte(0xdd);
    fund(&sim, &feed, taker, "1000");
    let builder = Address::repeat_byte(0xbb);
    fund(&sim, &feed, builder, "0");
    let carried = BuilderFee { builder, f: 20 };
    let rest = Order {
        limit_px: Some(dec("100")),
        tif: Tif::Gtc,
        ..ioc(Side::Buy, "1")
    };
    let oid = sim
        .place_with_builder(&feed, maker.into(), &rest, Some(carried))
        .unwrap()
        .resting
        .unwrap();
    assert_eq!(
        sim.resting_orders(Some(maker.into())).unwrap()[0].builder,
        Some(carried),
        "the resting order keeps its builder"
    );
    assert_eq!(balance(&sim, maker), dec("1000"), "resting charges nothing");

    let hit = Order {
        limit_px: Some(dec("100")),
        ..ioc(Side::Sell, "1")
    };
    sim.place(&feed, taker, &hit).unwrap();
    // 100 notional: maker fee 0.015, builder fee 100 * 20 / 100000 = 0.02.
    assert_eq!(
        balance(&sim, maker),
        dec("1000") - dec("100") * maker_fee() - dec("0.02")
    );
    assert_eq!(balance(&sim, builder), dec("0.02"));
    let m = sim.user_fills(maker).unwrap().remove(0);
    assert_eq!((m.oid, m.crossed), (oid, false));
    assert_eq!(m.builder_fee, Some(dec("0.02")));
    let t = sim.user_fills(taker).unwrap().remove(0);
    assert_eq!(t.builder_fee, None, "the taker carried no builder");
    assert_eq!(balance(&sim, taker), dec("1000") - dec("100") * taker_fee());
}

/// The tick's passive fill (the live book crossing a resting order)
/// charges the resting order's builder too.
#[test]
fn a_passive_tick_fill_charges_the_builder() {
    let feed = feed_with_book(
        book("ETH", &[("99", "5")], &[("101", "5")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    let builder = Address::repeat_byte(0xbb);
    fund(&sim, &feed, builder, "0");
    let carried = BuilderFee { builder, f: 100 };
    let rest = Order {
        limit_px: Some(dec("100")),
        tif: Tif::Gtc,
        ..ioc(Side::Buy, "1")
    };
    sim.place_with_builder(&feed, a.into(), &rest, Some(carried))
        .unwrap();
    feed.put_book(
        book("ETH", &[("99", "5")], &[("100", "5")]),
        crate::now_ms(),
    );
    sim.evaluate(&feed).unwrap();

    let fill = sim.user_fills(a).unwrap().remove(0);
    assert!(!fill.crossed);
    assert_eq!(fill.builder_fee, Some(dec("0.1")), "100 at 0.1%");
    assert_eq!(
        balance(&sim, a),
        dec("1000") - dec("100") * maker_fee() - dec("0.1")
    );
    assert_eq!(balance(&sim, builder), dec("0.1"));
}

/// The adversarial book drill (the roadmap's spoofing ask): a scripted
/// overlay that vanishes can never fill a resting order, and a re-staged
/// spoof fills exactly once. A passive fill consumes only the *served*
/// book at tick time, and a hand-back to live ([`MarketFeed::clear_book`],
/// I4) drops the coin's consumed deltas with the scenario-owned base — so
/// a level that existed only while scripted cannot credit a phantom fill
/// after it is gone, and the same price re-appearing live is fresh size.
#[test]
#[allow(clippy::too_many_lines)] // one drill: stage, fill, vanish, re-stage
fn a_vanished_spoof_never_fills_a_resting_order() {
    // Real depth: bid 99. The maker rests a sell at 100, above the touch.
    let feed = feed_with_book(
        book("ETH", &[("99", "5")], &[("101", "5")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    let rest = Order {
        limit_px: Some(dec("100")),
        tif: Tif::Gtc,
        ..ioc(Side::Sell, "1")
    };
    let oid = sim
        .place(&feed, a, &rest)
        .unwrap()
        .resting
        .expect("above the touch, it rests");

    // The spoof: a huge bid appears AT the maker's price. The next tick
    // fills the maker — the scenario owns the depth it staged.
    feed.own_book(&book("ETH", &[("100", "50")], &[("101", "5")])).unwrap();
    sim.evaluate(&feed).unwrap();
    let fills = sim.user_fills(a).expect("the account exists");
    assert_eq!(fills.len(), 1, "the spoofed level filled the maker once");
    assert_eq!(fills[0].px, dec("100"));
    assert!(!fills[0].crossed, "a passive fill is the maker side");

    // The spoof vanishes (hand-back to live): the bid is 99 again. No
    // further tick may fill anything at 100 — the level existed only
    // while scripted, and its consumed delta dropped with the overlay.
    feed.clear_book("ETH").unwrap();
    sim.evaluate(&feed).unwrap();
    sim.evaluate(&feed).unwrap();
    assert_eq!(
        sim.user_fills(a).expect("the account exists").len(),
        1,
        "a vanished spoof credits no phantom fill"
    );
    assert!(
        sim.resting_orders(None).unwrap().iter().all(|r| r.oid != oid),
        "the maker's order was consumed by its one real fill"
    );

    // The same price re-appearing **live** is fresh size, not the consumed
    // spoof: a new maker at 100 fills again against live depth exactly once.
    feed.put_book(
        book("ETH", &[("99", "5")], &[("101", "5")]),
        crate::now_ms(),
    );
    let rest2 = Order {
        limit_px: Some(dec("100")),
        tif: Tif::Gtc,
        ..ioc(Side::Sell, "1")
    };
    sim.place(&feed, a, &rest2).unwrap().resting.expect("rests");
    feed.put_book(
        book("ETH", &[("100", "50")], &[("101", "5")]),
        crate::now_ms(),
    );
    sim.evaluate(&feed).unwrap();
    let fills = sim.user_fills(a).expect("the account exists");
    assert_eq!(fills.len(), 2, "the live level filled the new maker once");
    assert_eq!(fills[0].px, dec("100"));
}

/// The 1:1 book symmetry: a resting maker's order is **in** the served
/// book (the venue's `l2Book` shows every participant's resting orders),
/// and a passive fill shrinks exactly that order — the live level at the
/// same price is untouched (the maker *provides* liquidity; it consumes
/// none). The old model consumed a live level as a display proxy for a
/// fill of an invisible order: with the maker displayed, that proxy ate
/// twice the liquidity one trade took.
#[test]
fn a_resting_maker_shows_in_the_served_book_and_its_fill_eats_only_itself() {
    let feed = feed_with_book(
        book("ETH", &[("99", "5")], &[("101", "5")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    let rest = Order {
        limit_px: Some(dec("100")),
        tif: Tif::Gtc,
        ..ioc(Side::Sell, "1")
    };
    sim.place(&feed, a, &rest)
        .unwrap()
        .resting
        .expect("above the touch, it rests");

    // The maker's order is part of the composed book: the ask side gains
    // a 100 @ 1 level the live feed never had.
    let base = feed.book("ETH", crate::now_ms()).expect("the book exists");
    let composed = crate::api::info::with_resting(base, &sim.resting_book("ETH"));
    let ask100 = composed.levels[1].iter().find(|l| l.px == dec("100"));
    assert_eq!(
        ask100.map(|l| (l.sz, l.n)),
        Some((dec("1"), 1)),
        "the resting maker is displayed liquidity"
    );

    // The live book crosses the maker. One tick fills it at its price;
    // the composed book then shows the maker gone and the live level at
    // 100 exactly as the feed delivered it (no consumed delta).
    feed.own_book(&book("ETH", &[("100", "5")], &[("101", "5")]))
        .unwrap();
    sim.evaluate(&feed).unwrap();
    assert_eq!(
        sim.user_fills(a).expect("the account exists").len(),
        1,
        "the cross filled the maker"
    );
    let base = feed.book("ETH", crate::now_ms()).expect("the book exists");
    let composed = crate::api::info::with_resting(base, &sim.resting_book("ETH"));
    assert!(
        !composed.levels[1].iter().any(|l| l.px == dec("100")),
        "the maker's order left the ask side with its fill"
    );
    assert_eq!(
        composed.levels[0].iter().find(|l| l.px == dec("100")).map(|l| l.sz),
        Some(dec("5")),
        "the live bid at the maker's price kept its full size: a maker fill consumes nothing"
    );
}

/// **A taker's flow consumes the live level before a devnet maker at the
/// same price.** The queue at a price belongs to the orders already
/// displayed; a maker that joined it is behind them. Measured 2026-11-22 on
/// `@151`: a maker rested `0.1` behind a live ask of `0.9755`, a `0.1` taker
/// buy filled the **maker** and left the live level untouched — a fill the
/// real queue could not give.
#[test]
fn a_taker_consumes_the_live_level_before_a_maker_at_the_same_price() {
    let feed = feed_with_book(
        book("ETH", &[("99", "5")], &[("100", "5")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    let rest = Order {
        limit_px: Some(dec("100")),
        tif: Tif::Gtc,
        ..ioc(Side::Sell, "1")
    };
    let oid = sim.place(&feed, a, &rest).unwrap().resting.expect("joins the ask");
    let b = Address::repeat_byte(0x5d);
    sim.deal(
        &feed,
        &Deal {
            address: b,
            class: DealClass::Perp,
            coin: None,
            dex: None,
            amount: dec("1000"),
        },
    )
    .unwrap();
    let fill = sim
        .order(&feed, b, &ioc(Side::Buy, "1"))
        .expect("the live level fills it");
    assert_eq!(fill.total_sz, dec("1"));
    assert_eq!(fill.avg_px, dec("100"));
    assert!(
        sim.user_fills(a).unwrap().is_empty(),
        "the maker behind the displayed level is not filled by flow the level absorbed"
    );
    assert!(
        sim.resting_by_oid(a, oid).unwrap().is_some(),
        "and its order still rests"
    );
}

/// **A maker behind a live level does not fill on a cross smaller than the
/// queue.** The crossing size is the opposite touch's size; only the part
/// above the queue ahead (the displayed size at the maker's own price) can
/// reach it.
#[test]
fn a_maker_behind_a_live_level_needs_a_cross_larger_than_the_queue() {
    let feed = feed_with_book(
        book("ETH", &[("99", "5")], &[("100", "5")]),
        meta_with("ETH", 10),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    let rest = Order {
        limit_px: Some(dec("100")),
        tif: Tif::Gtc,
        ..ioc(Side::Sell, "0.5")
    };
    sim.place(&feed, a, &rest).unwrap().resting.expect("joins the ask");
    // A 0.4 bid at 100 crosses, but the ask queue at 100 is still 5 deep:
    // the flow is smaller than what is ahead of the maker.
    feed.put_book(book("ETH", &[("100", "0.4")], &[("100", "5")]), crate::now_ms());
    sim.evaluate(&feed).unwrap();
    assert!(
        sim.user_fills(a).unwrap().is_empty(),
        "0.4 of flow cannot reach a maker behind a 5-deep level"
    );
    // 6 of flow leaves 1 above the queue: the maker fills fully.
    feed.put_book(book("ETH", &[("100", "6")], &[("100", "5")]), crate::now_ms());
    sim.evaluate(&feed).unwrap();
    let fills = sim.user_fills(a).unwrap();
    assert_eq!(fills.len(), 1, "the flow above the queue reaches the maker");
    assert_eq!(fills[0].sz, dec("0.5"));
    assert!(!fills[0].crossed);
}

/// The venue's default leverage for a coin the account never set (measured
/// on real `activeAssetData`): cross at min(max, 20), isolated on an
/// isolated-only market; a new position opens in the mode the account
/// last set, funding an isolated one from the balance.
#[test]
#[allow(clippy::too_many_lines)] // one scenario
fn a_new_position_opens_in_the_default_or_set_margin_mode() {
    use crate::wire::MarginMode as AssetMarginMode;
    let mut meta = meta_of(&[("BIG", 40), ("SMALL", 5), ("ISO", 10)]);
    meta.universe[2].margin_mode = Some(AssetMarginMode::NoCross);
    meta.universe[2].only_isolated = Some(true);
    let registry = crate::instruments::registry(&meta);
    let d = |c: &str| default_leverage(c, &registry);
    assert_eq!(
        (d("BIG").mode, d("BIG").leverage),
        (MarginMode::Cross, 20)
    );
    assert_eq!(
        (d("SMALL").mode, d("SMALL").leverage),
        (MarginMode::Cross, 5)
    );
    assert_eq!(
        (d("ISO").mode, d("ISO").leverage),
        (MarginMode::Isolated, 10)
    );

    // An order after `updateLeverage` isolated opens an isolated position
    // whose margin left the balance (the venue's isolated open).
    let feed = feed_with_book(
        book("ETH", &[("100", "9")], &[("101", "9")]),
        meta_with("ETH", 25),
    );
    let (sim, a) = funded_sim(&feed, "1000");
    sim.set_leverage(
        a,
        "ETH",
        crate::sim::account::LeverageSetting {
            mode: MarginMode::Isolated,
            leverage: 5,
        },
        feed.registry_of("").as_ref(),
    )
    .unwrap();
    sim.place(&feed, a, &ioc(Side::Buy, "2")).unwrap();
    let account = sim.account(a).unwrap().unwrap();
    let p = account.positions.get("ETH").unwrap();
    assert_eq!(p.leverage, MarginMode::Isolated);
    assert_eq!(p.leverage_value, 5);
    // 2 at 101 = 202 notional at 5x = 40.4 isolated margin.
    assert_eq!(p.isolated_margin, dec("40.4"));
    assert_eq!(p.margin_used, dec("40.4"));
    assert_eq!(
        account.perp_balance(""),
        dec("1000") - dec("40.4") - dec("202") * taker_fee()
    );
    // A second take adds its own initial margin; a full close returns it.
    sim.place(&feed, a, &ioc(Side::Buy, "1")).unwrap();
    let p = sim
        .account(a)
        .unwrap()
        .unwrap()
        .positions
        .get("ETH")
        .cloned()
        .unwrap();
    assert_eq!(p.isolated_margin, dec("60.6"));
    sim.place(&feed, a, &reduce(Side::Sell, "3")).unwrap();
    let account = sim.account(a).unwrap().unwrap();
    assert!(account.positions.is_empty());
    let charged = (dec("202") + dec("101") + dec("300")) * taker_fee();
    assert_eq!(
        account.perp_balance(""),
        dec("1000") - charged + dec("3") * (dec("100") - dec("101"))
    );
}

/// Law (audit X4 item 9: the pre-enum flags are no longer read): a resting
/// order written as `isBuy` / `reduceOnly` and a leverage setting written as
/// `isCross` are refused, never read; today's shapes round-trip. Mutation:
/// the aliases and `MarginMode`'s boolean arm back read all three.
#[test]
fn pre_enum_flags_in_a_state_file_are_refused() {
    let order = RestingOrder {
        oid: 1,
        account: Address::repeat_byte(0xaa).into(),
        coin: "ETH".into(),
        side: Side::Buy,
        px: dec("100"),
        sz: dec("1"),
        orig_sz: dec("1"),
        reduce: Reduce::Any,
        tif: Tif::Gtc,
        cloid: None,
        trigger: None,
        placed_ms: 0,
        filled_sz: Decimal::ZERO,
        filled_ntl: Decimal::ZERO,
        builder: None,
        spot_hold: None,
    };
    let today = serde_json::to_value(&order).unwrap();
    assert_eq!(serde_json::from_value::<RestingOrder>(today.clone()).unwrap(), order);
    for (key, old, flag) in [("side", "isBuy", true), ("reduce", "reduceOnly", false)] {
        let mut file = today.clone();
        let map = file.as_object_mut().unwrap();
        map.remove(key);
        map.insert(old.into(), flag.into());
        assert!(serde_json::from_value::<RestingOrder>(file).is_err(), "{old} is refused");
    }
    let setting = crate::sim::account::LeverageSetting { mode: diorama_market::mode::MarginMode::Cross, leverage: 5 };
    let text = serde_json::to_string(&setting).unwrap();
    assert_eq!(serde_json::from_str::<crate::sim::account::LeverageSetting>(&text).unwrap(), setting);
    let old = r#"{"isCross": true, "leverage": 5}"#;
    assert!(serde_json::from_str::<crate::sim::account::LeverageSetting>(old).is_err(), "isCross is refused");
}

/// State written before builder fees existed still loads: no approvals,
/// no builder on a resting order, no `builderFee` on a fill; and the new
/// fields round-trip when set (and are omitted when not).
#[test]
#[allow(clippy::too_many_lines)] // one persistence round trip: splitting it would hide the field-to-line mapping
fn an_old_state_file_loads_without_the_builder_fields() {
    let old = r#"{"accounts": {
        "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa": {"perps": {"": {"balance": "12"}}}}}"#;
    let mut state: crate::sim::SimState = serde_json::from_str(old).unwrap();
    state.migrate();
    let a = Address::repeat_byte(0xaa);
    assert!(state.accounts[&diorama_market::id::AccountId::from(a)].builder_approvals.is_empty());
    let json = serde_json::to_value(&state).unwrap();
    assert!(
        json["accounts"]["0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]
            .get("builder_approvals")
            .is_none(),
        "an account with no approvals persists exactly as before"
    );

    let builder = Address::repeat_byte(0xbb);
    state
        .accounts
        .get_mut(&diorama_market::id::AccountId::from(a))
        .unwrap()
        .builder_approvals
        .insert(builder, 70);
    let resting = RestingOrder {
        oid: 1,
        account: a.into(),
        coin: "ETH".into(),
        side: Side::Buy,
        px: dec("100"),
        sz: dec("1"),
        orig_sz: dec("1"),
        reduce: Reduce::Any,
        tif: Tif::Gtc,
        cloid: None,
        trigger: None,
        placed_ms: 0,
        filled_sz: Decimal::ZERO,
        filled_ntl: Decimal::ZERO,
        builder: None,
        spot_hold: None,
    };
    // A resting order without a builder omits the key; one written by an
    // older build (no key) reads back with none.
    let plain = serde_json::to_value(&resting).unwrap();
    assert!(plain.get("builder").is_none());
    let back: RestingOrder = serde_json::from_value(plain).unwrap();
    assert_eq!(back.builder, None);
    let with = RestingOrder {
        builder: Some(BuilderFee { builder, f: 5 }),
        ..resting
    };
    state.resting.insert(1, with);
    let text = serde_json::to_string(&state).unwrap();
    let mut loaded: crate::sim::SimState = serde_json::from_str(&text).unwrap();
    loaded.migrate();
    assert_eq!(loaded, state);
    assert_eq!(loaded.accounts[&diorama_market::id::AccountId::from(a)].builder_approvals[&builder], 70);
    assert_eq!(
        loaded.resting[&1].builder,
        Some(BuilderFee { builder, f: 5 })
    );
}
/// A resting spot sell is filled by the **live book** moving through its
/// price (the tick's passive pass), not only by a client taker: the maker's
/// hold converts into quote proceeds net of the maker fee, the live level
/// is consumed, and the order leaves the book. No perp re-margin runs — the
/// hold is the cover (before this lane the perp lookup refused every spot
/// cross with a per-second WARN).
#[test]
fn a_resting_spot_sell_fills_when_the_live_book_crosses_it() {
    let feed = spot_feed();
    let (sim, a) = spot_account(&feed, "1000");
    // A gets base via an IOC at the ask (1000 PURR, fee in the received base).
    sim.place(&feed, a, &spot_order(Side::Buy, "1000", Some("0.08")))
        .expect("the ask has size");
    let mut sell = spot_order(Side::Sell, "500", Some("0.0745"));
    sell.tif = Tif::Gtc;
    let oid = sim
        .place(&feed, a, &sell)
        .expect("inside the spread, it rests")
        .resting
        .expect("rests");
    assert_eq!(
        sim.account(a).unwrap().unwrap().spot.get(&1).unwrap().hold,
        Decimal::from(500)
    );

    // The live book moves up through the maker's price.
    feed.put_book(
        book("PURR/USDC", &[("0.076", "5000")], &[("0.0765", "5000")]),
        crate::now_ms(),
    );
    sim.run_resting(&feed, crate::now_ms()).expect("the tick runs");

    let account = sim.account(a).unwrap().unwrap();
    let purr = account.spot.get(&1).unwrap();
    let usdc = account.spot.get(&0).unwrap();
    // 500 × 0.0745 = 37.25; the 0.040 % maker fee is charged in the
    // received token (USDC): 37.25 × 0.9996 = 37.2351.
    assert_eq!(usdc.total, Decimal::from(925) + Decimal::new(372_351, 4));
    assert_eq!(purr.total, Decimal::new(9993, 1) - Decimal::from(500));
    assert_eq!(purr.hold, Decimal::ZERO, "the hold converted into the fill");
    let fill = account.fills.back().unwrap();
    assert_eq!(fill.dir, "Sell");
    assert_eq!(fill.fee_token, "USDC");
    assert!(!fill.crossed, "a passive fill is the maker side");
    assert!(sim.resting_orders(None).unwrap().iter().all(|r| r.oid != oid));
}

/// A **partial** passive fill shrinks the reservation with the order: the
/// remaining hold equals the remaining size, so a later cancel releases
/// exactly what the account still has (never more — the pre-fix cancel
/// released the original amount and clamped at zero, silently eating a
/// later order's reservation on the same token).
#[test]
fn a_partial_passive_fill_shrinks_the_hold_with_the_order() {
    let feed = spot_feed();
    let (sim, a) = spot_account(&feed, "1000");
    sim.place(&feed, a, &spot_order(Side::Buy, "1000", Some("0.08")))
        .expect("the ask has size");
    let mut sell = spot_order(Side::Sell, "500", Some("0.0745"));
    sell.tif = Tif::Gtc;
    let oid = sim
        .place(&feed, a, &sell)
        .expect("rests")
        .resting
        .expect("rests");

    // The crossed level carries only 200: the maker fills partially.
    feed.put_book(
        book("PURR/USDC", &[("0.076", "200")], &[("0.0765", "5000")]),
        crate::now_ms(),
    );
    sim.run_resting(&feed, crate::now_ms()).expect("the tick runs");

    let account = sim.account(a).unwrap().unwrap();
    assert_eq!(account.spot.get(&1).unwrap().hold, Decimal::from(300), "hold follows the size");
    assert_eq!(sim.resting_orders(None).unwrap()[0].sz, Decimal::from(300));

    sim.cancel(a, "PURR/USDC", oid, CancelSpeed::Normal).expect("cancel");
    assert_eq!(
        sim.account(a).unwrap().unwrap().spot.get(&1).unwrap().hold,
        Decimal::ZERO,
        "the cancel releases exactly the remaining reservation"
    );
}

// ---- orders refused at placement are recorded as the venue records them --

/// The cloid every refused order of these laws carries.
const REFUSED_CLOID: alloy_primitives::B128 = alloy_primitives::B128::repeat_byte(0xc1);

/// Place `order` (with [`REFUSED_CLOID`]) through the venue's entry for a
/// client's order; it is refused, and recorded as the venue records it
/// (measured 2026-12-10 in a public `historicalOrders`): one terminal row
/// under its cloid, nothing filled, `sz` its whole size. Returns the
/// refusal's text and the served label.
fn refused_as(feed: &MarketFeed, sim: &Sim, a: Address, order: Order) -> (String, &'static str) {
    let order = Order { cloid: Some(REFUSED_CLOID), ..order };
    let err = sim.place_recorded(feed, a.into(), &order, None).expect_err("refused at placement");
    let row = sim.terminal_by_cloid(a, REFUSED_CLOID).unwrap().expect("recorded under its cloid");
    let TerminalStatus::Rejected(kind) = row.status else { panic!("not a rejection: {:?}", row.status) };
    assert_eq!((row.filled_sz, row.order.sz, row.order.orig_sz), (Decimal::ZERO, order.size, order.size));
    assert_eq!((row.order.cloid, row.order.tif), (Some(REFUSED_CLOID), order.tif));
    (err.to_string(), crate::api::info::rejected_label(kind))
}

/// ETH quoted 100 / 101, five deep, and an account with `usdc` dealt.
fn eth_world(usdc: &str) -> (MarketFeed, Sim, Address) {
    let feed = feed_with_book(book("ETH", &[("100", "5")], &[("101", "5")]), meta_with("ETH", 10));
    let (sim, a) = funded_sim(&feed, usdc);
    (feed, sim, a)
}

fn gtc_buy(sz: &str, px: &str) -> Order {
    Order { limit_px: Some(px.parse().unwrap()), tif: Tif::Gtc, ..ioc(Side::Buy, sz) }
}

/// `order` placed on [`eth_world`] with `usdc` dealt.
fn on_eth(usdc: &str, order: Order) -> (MarketFeed, Sim, Address, Order) {
    let (feed, sim, a) = eth_world(usdc);
    (feed, sim, a, order)
}

/// Law: every refusal at placement is recorded under its cloid and named by
/// the venue's own label and text, one row each: an IOC that cannot match (a
/// buy at 100.5 under the ask of 101) is `iocCancelRejected`, and the client
/// still reads the venue's refusal text (k8s-8, 2026-12-10: a CoreWriter IOC
/// refused so answered `unknownOid` by its cloid); a price off the tick grid
/// (three decimals where ETH's allow two) is `tickRejected`; an order worth
/// less than the venue's $10 `minTradeNtlRejected`; one its account cannot
/// margin `perpMarginRejected`; a reduce-only order that would grow the
/// position `reduceOnlyRejected`; a post-only order that would take
/// `badAloPxRejected`; a trigger with no valid trigger price
/// `badTriggerPxRejected`; a limit far from the oracle (1,000 against 101)
/// `oracleRejected`; a spot sell of PURR the account has none of
/// `insufficientSpotBalanceRejected`; and a refusal with no label of its own
/// (a size finer than ETH's four decimals) `rejected`, "Rejected at time of
/// placement".
#[test]
fn every_refusal_at_placement_is_named_as_the_venue_names_it() {
    type Case = fn() -> (MarketFeed, Sim, Address, Order);
    let rows: [(&str, &str, Case); 10] = [
        ("iocCancelRejected", "Order could not immediately match against any resting orders.", || {
            on_eth("1000", Order { limit_px: Some("100.5".parse().unwrap()), ..ioc(Side::Buy, "0.5") })
        }),
        ("tickRejected", "", || on_eth("1000", gtc_buy("0.5", "100.125"))),
        ("minTradeNtlRejected", "", || on_eth("1000", gtc_buy("0.05", "100"))),
        ("perpMarginRejected", "Insufficient margin to place order.", || on_eth("100", gtc_buy("50", "100"))),
        ("reduceOnlyRejected", "Reduce only order would increase position", || {
            let (feed, sim, a) = eth_world("1000");
            sim.order(&feed, a, &ioc(Side::Buy, "0.1")).unwrap();
            (feed, sim, a, reduce(Side::Buy, "0.5"))
        }),
        ("badAloPxRejected", "Post only order would have immediately matched", || {
            on_eth("1000", Order { tif: Tif::Alo, ..gtc_buy("0.5", "102") })
        }),
        ("badTriggerPxRejected", "", || {
            let trigger = Trigger { is_market: true, trigger_px: Decimal::ZERO, tpsl: Tpsl::Sl };
            on_eth("1000", Order { trigger: Some(trigger), ..gtc_buy("0.5", "100") })
        }),
        ("oracleRejected", "", || on_eth("100000", gtc_buy("0.5", "1000"))),
        ("insufficientSpotBalanceRejected", "", || {
            let sell = Order { tif: Tif::Gtc, ..spot_order(Side::Sell, "200", Some("0.08")) };
            (spot_feed(), crate::sim::memory(), Address::repeat_byte(0xab), sell)
        }),
        ("rejected", "", || on_eth("1000", gtc_buy("0.123456", "100"))),
    ];
    for (label, text, case) in rows {
        let (feed, sim, a, order) = case();
        let (err, named) = refused_as(&feed, &sim, a, order);
        assert_eq!(named, label, "{err}");
        assert!(err.contains(text), "{label}: {err}");
    }
}

/// Law: the refused order is the venue's to read: `orderStatus` by its
/// cloid (a CoreWriter order's own) and by its oid answers it, status
/// `iocCancelRejected` with its `statusTimestamp`, `sz` its whole
/// `origSz`; `historicalOrders` lists it once, as the venue does
/// (2026-12-10: one row, no `open` row before it).
#[tokio::test]
async fn order_status_by_cloid_and_history_answer_a_refused_order() {
    let (feed, sim, a) = eth_world("1000");
    let below_ask = Order { limit_px: Some("100.5".parse().unwrap()), cloid: Some(REFUSED_CLOID), ..ioc(Side::Buy, "0.5") };
    sim.place_recorded(&feed, a.into(), &below_ask, None).expect_err("refused");
    let oid = sim.terminal_by_cloid(a, REFUSED_CLOID).unwrap().unwrap().order.oid;
    let api = crate::feed::rest::RestClient::new(&["http://127.0.0.1:1".to_string()]).unwrap();
    let state = std::sync::Arc::new(crate::api::ApiState::new(std::sync::Arc::new(feed), std::sync::Arc::new(sim), api, None, std::time::Duration::from_secs(1)));
    let ask = |body: serde_json::Value| {
        let state = state.clone();
        async move {
            let response = crate::api::info::info(axum::extract::State(state), axum::body::Bytes::from(body.to_string())).await.unwrap();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        }
    };
    let cloid = format!("{REFUSED_CLOID}");
    for key in [serde_json::json!(cloid), serde_json::json!(oid)] {
        let status = ask(serde_json::json!({"type": "orderStatus", "user": a, "oid": key})).await;
        assert_eq!(status["status"], "order", "{status}");
        let order = &status["order"];
        assert_eq!(order["status"], "iocCancelRejected", "{status}");
        assert!(order["statusTimestamp"].as_u64().is_some_and(|t| t > 0), "{status}");
        assert_eq!((order["order"]["oid"].clone(), order["order"]["cloid"].clone()), (serde_json::json!(oid), serde_json::json!(cloid)));
        assert_eq!((order["order"]["sz"].clone(), order["order"]["origSz"].clone(), order["order"]["tif"].clone()), (serde_json::json!("0.5"), serde_json::json!("0.5"), serde_json::json!("Ioc")));
    }
    let history = ask(serde_json::json!({"type": "historicalOrders", "user": a})).await;
    let rows: Vec<&serde_json::Value> = history.as_array().unwrap().iter().filter(|r| r["order"]["oid"] == serde_json::json!(oid)).collect();
    assert_eq!(rows.len(), 1, "{history}");
    assert_eq!(rows[0]["status"], "iocCancelRejected");
}

/// Law: a unified account's spot USDC `total` is its equity: deposits, less
/// fees, plus realised profit and funding, plus every position's unrealised
/// profit at the served mark. It moves with the mark, and a close at the
/// mark moves it by the close's fee alone (the profit was in it already).
/// `tokenToAvailableAfterMaintenance + crossMaintenanceMarginUsed` is that
/// total (the venue's ratio: `available = spotTotal − isolatedMargin`), and
/// the venue's own liquidation reads the same equity.
///
/// Evidence: daloc's codec (endpoints/hyperliquid/src/codec.rs, decided
/// 18 Dec 2026 on a live 27-position unified account: the total and the sum
/// of unrealised profit moved together by −3.446); the venue's measured
/// identity `available + maintenance == total` (`1004.29863968`,
/// `17.287138`, `987.01150168`, three unified accounts with open
/// positions). Seen on k8s33 (20 Dec 2026): a 2 ETH long at 1,220.08 served
/// a constant `total` 9,998.90192785 beside `unrealizedPnl` +613.64.
#[tokio::test]
async fn a_unified_spot_total_moves_with_the_mark_and_a_close_at_the_mark_keeps_it() {
    let feed = feed_with_book(book("ETH", &[("999", "5")], &[("1000", "5")]), meta_with("ETH", 10));
    let (sim, a) = funded_sim(&feed, "10000");
    sim.set_mode(a, crate::wire::UserAbstraction::UnifiedAccount, &feed).unwrap();
    let fill = sim.order(&feed, a, &ioc(Side::Buy, "2")).unwrap();
    assert_eq!(fill.avg_px, Decimal::from(1000));
    let fee = |notional: i64| Decimal::from(notional) * taker_fee();
    let api = crate::feed::rest::RestClient::new(&["http://127.0.0.1:1".to_string()]).unwrap();
    let feed = std::sync::Arc::new(feed);
    let sim = std::sync::Arc::new(sim);
    let state = std::sync::Arc::new(crate::api::ApiState::new(feed.clone(), sim.clone(), api, None, std::time::Duration::from_secs(1)));
    let ask = |body: serde_json::Value| {
        let state = state.clone();
        async move {
            let response = crate::api::info::info(axum::extract::State(state), axum::body::Bytes::from(body.to_string())).await.unwrap();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        }
    };
    let number = |v: &serde_json::Value| v.as_str().unwrap_or_else(|| panic!("a decimal string: {v}")).parse::<Decimal>().unwrap();
    // (served total, available + maintenance, the liquidation's equity)
    let read = || async {
        let spot = ask(serde_json::json!({"type": "spotClearinghouseState", "user": a})).await;
        let perp = ask(serde_json::json!({"type": "clearinghouseState", "user": a})).await;
        let usdc = spot["balances"].as_array().unwrap().iter().find(|b| b["token"] == 0).unwrap();
        let available = number(&spot["tokenToAvailableAfterMaintenance"][0][1]);
        let account = sim.account(a).unwrap().unwrap();
        let view = crate::sim::account::view(&account, &*feed, &hl(), "").unwrap();
        let equity = diorama_market::engine::account::unified_equity(&account, &*feed, &hl(), "", &view).unwrap();
        (number(&usdc["total"]), available + number(&perp["crossMaintenanceMarginUsed"]), equity)
    };
    let deposit = Decimal::from(10000);
    let open_fee = fee(2000);
    for (mark, profit) in [("1000", 0), ("1300", 600), ("900", -200), ("1300", 600)] {
        feed.put_ctx("ETH".into(), crate::wire::test_ctx(mark, mark), crate::now_ms());
        let (total, pool, equity) = read().await;
        let expected = deposit - open_fee + Decimal::from(profit);
        assert_eq!(total, expected, "mark {mark}: the total is the deposit less the fee plus the unrealised profit");
        assert_eq!(pool, total, "mark {mark}: available + maintenance is the total");
        assert_eq!(equity, total, "mark {mark}: the liquidation reads the served equity");
    }
    // Close at the mark (the bid is 1300): the total moves by the close's fee.
    let (before, _, _) = read().await;
    feed.put_book(book("ETH", &[("1300", "5")], &[("1301", "5")]), crate::now_ms());
    let close = sim.order(&feed, a, &reduce(Side::Sell, "2")).unwrap();
    assert_eq!(close.avg_px, Decimal::from(1300));
    let (after, pool, equity) = read().await;
    assert_eq!(after, before - fee(2600), "a close at the mark leaves the total but for its fee");
    assert_eq!((pool, equity), (after, after));
    assert_eq!(sim.account(a).unwrap().unwrap().spot[&0].total, after, "flat: the stored balance is the served one");
}
