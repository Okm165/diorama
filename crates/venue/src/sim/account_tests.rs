//! The engine's `account` under Hyperliquid's fixtures (the tests moved out
//! of the market core with it: they read the venue's feed and wire).
use diorama_market::engine::account::*;
use crate::sim::test_prelude::*;
use crate::wire::decimal_nano;
use crate::feed::MarketFeed;
use crate::sim::{feed_with, feed_with_meta, meta_with, meta_with_table};

/// The unified account's `tokenToAvailableAfterMaintenance` closes the consumer's
/// reconciliation identity: `available + maintenance == the collateral
/// balance` (their hard gate). A standard account serves none.
/// The unified account's spot collateral is part of the raw balance (the
/// single USDC figure the docs describe), so it backs perp margin and the
/// identity stays exact.
/// The direction predicate: flat is no direction, signs decide (the
/// reduce-only, fill and cap checks' shared rule).
/// **The spot bridge's bound is the spot available, not the perp
/// `withdrawable`.** The live `cf16` recovery shape: 240.510247 free spot
/// with a 0.000000455 perp wallet. The perp figure bounds a USD-class
/// transfer, not a spot→EVM bridge; using it refused the whole recovery.
#[test]
fn the_spot_bridge_bound_is_the_spot_available_not_the_perp_withdrawable() {
    let feed = feed_with_meta(&[], meta_with_table("BTC", 10));
    let mut account = Account {
        // The `cf16` seed's shape: the perp wallet carries the 0.000000455
        // residue, the spot class the 240.510247 principal. The perp
        // *withdrawable* (the residue) must not bound the spot→EVM
        // bridge; the unified pool (spot + the perp class) does.
        perps: default_perps("0.000000455".parse::<Decimal>().unwrap(), 0),
        mode: AccountMode::UnifiedAccount,
        ..Account::default()
    };
    spot_entry(
        &mut account,
        crate::sim::TokenRef {
            index: COLLATERAL_TOKEN,
            coin: "USDC",
        },
    )
    .total = "240.510247".parse().unwrap();
    let bound = spot_bridge_bound(&account, &feed, &crate::sim::hl(), COLLATERAL_TOKEN)
        .expect("the bound resolves")
        .expect("a unified account carries the spot bound");
    assert_eq!(
        bound,
        "240.510247455".parse::<Decimal>().unwrap(),
        "the pool: the spot principal + the perp residue"
    );
    assert!(
        bound
            > view(&account, &feed, &crate::sim::hl(), "")
                .unwrap()
                .withdrawable,
        "the perp withdrawable must not bound the spot bridge"
    );
    // A standard account has no unified spot bound: the balance alone applies.
    account.mode = AccountMode::Default;
    assert_eq!(
        spot_bridge_bound(&account, &feed, &crate::sim::hl(), COLLATERAL_TOKEN).unwrap(),
        None
    );
}

/// **A negative perp class reduces the unified pool's withdrawal bound.**
/// The measured 2026-11-23 drill shape: a 35.818706 spot entry under a
/// −28.408862 perp class (a realized loss the perp ledger holds until a
/// class transfer sweeps it) let the enforcement recall the whole spot
/// entry and strand the loss on the venue's ledger. The pool bound
/// delivers 7.409844 and the venue ends at zero.
#[test]
fn a_negative_perp_class_reduces_the_unified_pool_bound() {
    let feed = feed_with_meta(&[], meta_with_table("BTC", 10));
    let mut account = Account {
        perps: default_perps("-28.408862".parse::<Decimal>().unwrap(), 0),
        mode: AccountMode::UnifiedAccount,
        ..Account::default()
    };
    spot_entry(
        &mut account,
        crate::sim::TokenRef {
            index: COLLATERAL_TOKEN,
            coin: "USDC",
        },
    )
    .total = "35.818706".parse().unwrap();
    let bound = spot_bridge_bound(&account, &feed, &crate::sim::hl(), COLLATERAL_TOKEN)
        .expect("the bound resolves")
        .expect("a unified account carries the pool bound");
    assert_eq!(
        bound,
        "7.409844".parse::<Decimal>().unwrap(),
        "the pool: spot 35.818706 + the perp class −28.408862"
    );
}

#[test]
fn same_direction_treats_flat_as_no_direction() {
    assert!(same_direction(Decimal::ZERO, Decimal::from(3)));
    assert!(same_direction(Decimal::from(2), Decimal::from(3)));
    assert!(same_direction(Decimal::from(-2), Decimal::from(-3)));
    assert!(!same_direction(Decimal::from(2), Decimal::from(-3)));
}

/// A resting spot bid reserves collateral without touching the served
/// available figure. Measured on the venue 2026-11-24 (four unified
/// accounts with resting spot buys): `available == total` on an account
/// with only a resting bid, while the served `hold` rises by the
/// reservation. The reservation still cannot leave: the bridge bound is
/// `available − reserve`. 250 held, 86.5944 reserved → available 250,
/// bridge bound 163.4056.
#[test]
fn a_resting_spot_bid_is_held_but_not_taken_off_the_available_figure() {
    let feed = feed_with_meta(&[("BTC", "100.0", "100.0")], meta_with_table("BTC", 10));
    let mut account = Account {
        perps: default_perps(Decimal::ZERO, 0),
        mode: AccountMode::UnifiedAccount,
        ..Account::default()
    };
    let entry = spot_entry(
        &mut account,
        crate::sim::TokenRef {
            index: COLLATERAL_TOKEN,
            coin: "USDC",
        },
    );
    entry.total = "250".parse().unwrap();
    entry.hold = "86.5944".parse().unwrap();
    assert_eq!(
        crate::render::available_after_maintenance(&account, &feed, &crate::sim::hl()).unwrap(),
        vec![(COLLATERAL_TOKEN, "250".parse().unwrap())],
        "the venue does not deduct a spot order's reserve from available"
    );
    assert_eq!(
        spot_bridge_bound(&account, &feed, &crate::sim::hl(), COLLATERAL_TOKEN).unwrap(),
        Some("163.4056".parse().unwrap()),
        "a reservation cannot be bridged out"
    );
}

/// **The unified spot collateral is a separate ledger from the perp
/// summary.** The committed `clearinghouseState_unified_spot_only.json`
/// serves `accountValue = 0` beside 2995.67224054 USDC in spot; the
/// reconciliation is `availableAfterMaintenance + maintenance == the spot
/// balance`, not a term of the perp identity. Adding spot to the perp
/// summary double-counted it and made a later spot bridge drive the served
/// perp equity negative (the live `cf16` recovery).
#[test]
fn the_unified_spot_is_a_separate_ledger_from_the_perp_summary() {
    let feed = feed_with_meta(&[("BTC", "100.0", "100.0")], meta_with_table("BTC", 10));
    let mut account = Account {
        perps: default_perps(Decimal::ZERO, 0),
        mode: AccountMode::UnifiedAccount,
        ..Account::default()
    };
    spot_entry(
        &mut account,
        crate::sim::TokenRef {
            index: COLLATERAL_TOKEN,
            coin: "USDC",
        },
    )
    .total = "250".parse().unwrap();
    let v = view(&account, &feed, &crate::sim::hl(), "").unwrap();
    assert_eq!(
        v.margin_summary.total_raw_usd,
        Decimal::ZERO,
        "the perp summary carries only the perp wallet"
    );
    assert_eq!(v.margin_summary.account_value, Decimal::ZERO);
    assert_eq!(
        crate::render::available_after_maintenance(&account, &feed, &crate::sim::hl()).unwrap(),
        vec![(COLLATERAL_TOKEN, "250".parse().unwrap())],
        "the spot collateral is served as the spot available"
    );
    // The same account in standard mode: the spot side is not read.
    account.mode = AccountMode::Default;
    let v = view(&account, &feed, &crate::sim::hl(), "").unwrap();
    assert_eq!(v.margin_summary.account_value, Decimal::ZERO);
}

/// Portfolio margin is refused by name at the seed patch too: its
/// cross-asset portfolio (the eligible set, the portfolio-wide available —
/// measured live on two accounts) is the venue's own accounting, and a
/// mode whose correctness would depend on the account's future spot
/// holdings must not enter the state silently. The same patch with
/// `unifiedAccount` applies.
#[test]
fn unified_available_closes_the_reconciliation() {
    let feed = feed_with_meta(&[("BTC", "100.0", "100.0")], meta_with_table("BTC", 10));
    let mut account = Account {
        perps: default_perps(Decimal::ZERO, 0),
        mode: AccountMode::UnifiedAccount,
        ..Account::default()
    };
    account.positions.insert(
        "BTC".into(),
        Position {
            szi: Decimal::ONE,
            entry_px: Decimal::from(100),
            leverage: MarginMode::Cross,
            leverage_value: 10,
            margin_used: Decimal::ZERO,
            isolated_margin: Decimal::ZERO,
            funding_all_time: Decimal::ZERO,
            funding_since_open: Decimal::ZERO,
            funding_since_change: Decimal::ZERO,
        },
    );
    account.spot.insert(
        0,
        SpotEntry {
            coin: "USDC".into(),
            total: Decimal::from(50),
            hold: Decimal::ZERO,
            entry_ntl: Decimal::ZERO,
        },
    );
    let rows = crate::render::available_after_maintenance(&account, &feed, &crate::sim::hl()).unwrap();
    let available = rows.iter().find(|(t, _)| *t == 0).unwrap().1;
    let v = view(&account, &feed, &crate::sim::hl(), "").unwrap();
    assert!(v.cross_maintenance_margin_used > Decimal::ZERO);
    assert_eq!(
        available + v.cross_maintenance_margin_used,
        Decimal::from(50)
    );

    account.mode = AccountMode::Default;
    assert!(
        crate::render::available_after_maintenance(&account, &feed, &crate::sim::hl())
            .unwrap()
            .is_empty()
    );
}

/// The **served** unified perp summary carries the spot `hold` as cash, so
/// the consumer's whole (`(spot_total − spot_hold) + perp_account_value`)
/// is `spot + realized + unrealized` — the real venue's unified equity.
/// Committed captures pin the shape: spot `161.455092` with hold/perp
/// `12.955364`, and the `0x75b9` book hold `140.678682` with perp
/// `−108.417391`. The live `para:SMH` book measured `41.209924` where the
/// venue equity was `42.4400`: the perp summary omitted its `1.23126`
/// hold. The triggers keep reading `perp_account_value`.
#[test]
fn the_unified_perp_summary_carries_the_spot_hold_as_cash() {
    let feed = feed_with_meta(&[("BTC", "110.0", "110.0")], meta_with_table("BTC", 10));
    let mut account = Account {
        mode: AccountMode::UnifiedAccount,
        ..Account::default()
    };
    // The live lane debits an isolated open's margin: 50 spot, and the
    // ledger is 10 short before the position's own value.
    account
        .credit_perp("", Decimal::from(-10), "test isolated debit")
        .unwrap();
    account.positions.insert(
        "BTC".into(),
        Position {
            szi: Decimal::ONE,
            entry_px: Decimal::from(100),
            leverage: MarginMode::Isolated,
            leverage_value: 10,
            margin_used: Decimal::from(10),
            isolated_margin: Decimal::from(10),
            funding_all_time: Decimal::ZERO,
            funding_since_open: Decimal::ZERO,
            funding_since_change: Decimal::ZERO,
        },
    );
    account.spot.insert(
        COLLATERAL_TOKEN,
        SpotEntry {
            coin: "USDC".into(),
            total: Decimal::from(50),
            hold: Decimal::ZERO,
            entry_ntl: Decimal::ZERO,
        },
    );
    let v = view(&account, &feed, &crate::sim::hl(), "").unwrap();
    // The perp summary carries the 10 margin plus the 10 unrealized: the
    // real venue's shape.
    assert_eq!(v.margin_summary.account_value, Decimal::from(20));
    // The triggers keep the perp-cash figure (unrealized only).
    assert_eq!(v.perp_account_value, Decimal::from(10));
    // The consumer's whole: post-hold spot 40 + perp 20 = spot + pnl.
    let hold = unified_hold(&account, &feed, COLLATERAL_TOKEN).unwrap();
    assert_eq!(hold, Decimal::from(10));
    assert_eq!(
        Decimal::from(50) - hold + v.margin_summary.account_value,
        Decimal::from(60)
    );
}

/// A unified account with `spot` USDC and `ledger` on the default dex.
fn unified_account(spot: &str, ledger: &str) -> Account {
    let mut account = Account {
        perps: default_perps(ledger.parse().unwrap(), 0),
        mode: AccountMode::UnifiedAccount,
        ..Account::default()
    };
    account.spot.insert(
        COLLATERAL_TOKEN,
        SpotEntry {
            coin: "USDC".into(),
            total: spot.parse().unwrap(),
            hold: Decimal::ZERO,
            entry_ntl: Decimal::ZERO,
        },
    );
    account
}

/// An isolated position parking `margin` on itself.
fn isolated_leg(margin: i64) -> Position {
    Position {
        szi: Decimal::ONE,
        entry_px: Decimal::from(100),
        leverage: MarginMode::Isolated,
        leverage_value: 10,
        margin_used: Decimal::from(margin),
        isolated_margin: Decimal::from(margin),
        funding_all_time: Decimal::ZERO,
        funding_since_open: Decimal::ZERO,
        funding_since_change: Decimal::ZERO,
    }
}

/// **A unified account's realized loss and fees are in its spot balance.**
///
/// The two measured shapes (2026-11-25, two flat unified accounts after
/// their perp was closed at a loss): the ledger kept the loss and the fees
/// as a negative perp class beside an undiminished spot total, so the
/// served spot row and the spot-balance precompile read 0.161370578 free
/// while the venue would release 0.051125898, and a transfer sized from the
/// row was refused whole. The real venue has one balance: the perp summary
/// of a flat unified account reads zero and what may leave is the spot
/// total.
#[test]
fn a_unified_accounts_realized_loss_settles_into_its_spot_balance() {
    let feed = feed_with_meta(&[("HYPE", "61.66", "61.66")], meta_with_table("HYPE", 10));
    // The first book's stored total carried a ninth digit, which USDC does
    // not have: the settled balance is the pool's whole wei.
    for (spot, ledger, pool, settled) in [
        ("0.161370578", "-0.11024468", "0.051125898", "0.05112589"),
        ("0.20446198", "-0.1957002", "0.00876178", "0.00876178"),
    ] {
        let (pool, settled): (Decimal, Decimal) = (pool.parse().unwrap(), settled.parse().unwrap());
        let mut account = unified_account(spot, ledger);
        // The shape before: the pool already bounds what may leave, but the
        // spot row a reader sees does not say so.
        assert_eq!(
            crate::render::available_after_maintenance(&account, &feed, &crate::sim::hl()).unwrap(),
            vec![(COLLATERAL_TOKEN, pool)]
        );
        assert_ne!(account.spot[&COLLATERAL_TOKEN].total, settled);

        account.settle_unified(&feed).unwrap();

        assert_eq!(account.spot[&COLLATERAL_TOKEN].total, settled);
        assert_eq!(account.perp_balance(""), Decimal::ZERO);
        let v = view(&account, &feed, &crate::sim::hl(), "").unwrap();
        assert_eq!(v.margin_summary.account_value, Decimal::ZERO);
        assert_eq!(v.margin_summary.total_raw_usd, Decimal::ZERO);
        assert_eq!(
            crate::render::available_after_maintenance(&account, &feed, &crate::sim::hl()).unwrap(),
            vec![(COLLATERAL_TOKEN, settled)],
            "what may leave is the spot total, unchanged by the settlement"
        );
        // Settling again moves nothing.
        account.settle_unified(&feed).unwrap();
        assert_eq!(account.spot[&COLLATERAL_TOKEN].total, settled);
    }
}

/// What `spotClearinghouseState` carries for the account's USDC: the row's
/// `total` and the `tokenToAvailableAfterMaintenance` entry, as wire text.
fn served_usdc(account: &Account, feed: &MarketFeed) -> (String, String) {
    let body = serde_json::to_value(crate::wire::SpotClearinghouseState {
        balances: crate::render::served_spot_balances(account, feed).unwrap(),
        token_to_available_after_maintenance: crate::render::available_after_maintenance(
            account,
            feed,
            &crate::sim::hl(),
        )
        .unwrap(),
    })
    .unwrap();
    let text = |v: &serde_json::Value| v.as_str().expect("a decimal string").to_string();
    (
        text(&body["balances"][0]["total"]),
        text(&body["tokenToAvailableAfterMaintenance"][0][1]),
    )
}

/// A standard account's dex balance is whole micro-dollars: what the wire
/// serves is what the ledger holds, so all of it may be sent. The balance
/// is the one measured on the mirror (a flat account after a close); a
/// balance that is whole already, and a unified account's rule, are as they
/// were.
#[test]
fn a_standard_perp_balance_is_whole_micro_dollars_and_all_of_it_may_leave() {
    let feed = MarketFeed::memory(Vec::new());
    let mut account = Account {
        mode: AccountMode::Disabled,
        ..Account::default()
    };
    for (held, whole) in [
        ("666.36012299999999999999999995", "666.360122"),
        ("0.00000099999999999999999995", "0"),
        ("-13.0000001", "-13.000001"),
        ("999.597134", "999.597134"),
    ] {
        *account.perp_balance_mut("") = held.parse().unwrap();
        let whole: Decimal = whole.parse().unwrap();
        assert_eq!(account.settle(&feed).unwrap(), held.parse::<Decimal>().unwrap() != whole);
        assert_eq!(account.perp_balance(""), whole);
        assert_eq!(crate::wire::decimal_nano::served(whole), whole, "served as it is held");
        assert!(!account.settle(&feed).unwrap(), "a whole balance stays");
    }
    assert_eq!(
        perp_transfer_bound(&account, &feed, &crate::sim::hl(), ""),
        Some("999.597134".parse().unwrap()),
        "all of what is served may be sent"
    );
}

/// **A unified account's USDC is a whole number of wei, and the available
/// figure is the same number.**
///
/// The measured account (2026-11-26, flat after an enforcement recall): the
/// stored total was `0.0000004174697557321225879681`. The row served
/// `total 0.000000417`, the available entry served all 28 digits, the
/// spot-balance precompile read 41 wei, and the consumer's identity missed
/// by `0.0000000004697557321226`. The live venue serves both figures at
/// the token's eight digits (`total 1004.29863968`, available
/// `987.01150168`).
///
/// **What would break it**: settling the ledger's exact arithmetic into
/// spot without the wei floor, or serving the available figure from terms
/// the wire does not carry.
#[test]
fn a_unified_balance_is_whole_wei_and_the_available_figure_agrees() {
    let feed = feed_with_meta(&[("HYPE", "61.66", "61.66")], meta_with_table("HYPE", 10));
    let measured = "0.0000004174697557321225879681";

    // The state as it was stored: even before the pass reaches it, the two
    // figures a reader is given are one number.
    let mut stored = unified_account(measured, "0");
    let (total, available) = served_usdc(&stored, &feed);
    assert_eq!((total.as_str(), available.as_str()), ("0.000000417", "0.000000417"));

    // The pass brings the balance to its wei: 41, what the precompile read.
    assert!(stored.settle_unified(&feed).unwrap());
    assert_eq!(stored.spot[&COLLATERAL_TOKEN].total, "0.00000041".parse().unwrap());
    assert_eq!(served_usdc(&stored, &feed), ("0.00000041".to_string(), "0.00000041".to_string()));
    assert_eq!(unified_closure(&stored, &feed).residual, Decimal::ZERO);
    assert!(!stored.settle_unified(&feed).unwrap(), "a whole balance is left alone");

    // How the fraction arrives: the ledger's exact arithmetic settling in.
    // A profit is credited rounded down; a loss is debited, and the balance
    // after it rounded down — the account never gains a fraction of a wei.
    let mut profit = unified_account("22.6", measured);
    profit.settle_unified(&feed).unwrap();
    assert_eq!(profit.spot[&COLLATERAL_TOKEN].total, "22.60000041".parse().unwrap());
    assert_eq!(profit.perp_balance(""), Decimal::ZERO);
    let mut loss = unified_account("22.6", &format!("-{measured}"));
    loss.settle_unified(&feed).unwrap();
    assert_eq!(loss.spot[&COLLATERAL_TOKEN].total, "22.59999958".parse().unwrap());
    assert_eq!(loss.perp_balance(""), Decimal::ZERO);
    for account in [&profit, &loss] {
        let (total, available) = served_usdc(account, &feed);
        assert_eq!(total, available, "a flat account's available figure is its balance");
        assert_eq!(unified_closure(account, &feed).residual, Decimal::ZERO);
    }

    // A resting order's reserve is not cut into.
    let mut reserved = unified_account("4.000000019", "0");
    reserved.spot.get_mut(&COLLATERAL_TOKEN).unwrap().hold = "4.000000015".parse().unwrap();
    assert!(!reserved.settle_unified(&feed).unwrap());
    assert_eq!(reserved.spot[&COLLATERAL_TOKEN].total, "4.000000019".parse().unwrap());
}

/// **The identity closes on an account whose balance gives it no
/// tolerance**: spot at zero under a perp deficit the balance could not
/// pay. The consumer's tolerance is a fraction of the balance, so here it
/// is nothing, and the available figure must be the served deficit itself —
/// summed from the exact ledger it differed from the served `accountValue`
/// by the digits the wire drops.
#[test]
fn the_available_figure_of_an_under_water_account_is_the_served_deficit() {
    let feed = feed_with_meta(&[("HYPE", "61.66", "61.66")], meta_with_table("HYPE", 10));
    let mut account = unified_account("0.05", "-0.2000000004697557321226");
    account.settle_unified(&feed).unwrap();
    assert_eq!(account.spot[&COLLATERAL_TOKEN].total, Decimal::ZERO);
    let deficit: Decimal = "-0.1500000004697557321226".parse().unwrap();
    assert_eq!(account.perp_balance(""), deficit, "the unpaid part stays, whole");

    let served_value = decimal_nano::served(
        view(&account, &feed, &crate::sim::hl(), "")
            .unwrap()
            .margin_summary
            .account_value,
    );
    assert_eq!(served_value, "-0.15".parse().unwrap());
    assert_eq!(
        crate::render::available_after_maintenance(&account, &feed, &crate::sim::hl()).unwrap(),
        vec![(COLLATERAL_TOKEN, served_value)]
    );
    assert_eq!(unified_closure(&account, &feed).residual, Decimal::ZERO);
}

/// The settlement runs in both directions and never invents a balance: a
/// realized profit is credited, a loss larger than the spot balance leaves
/// the unpaid part as the perp deficit the waterfall reads, and a resting
/// spot order's reserve is not spent.
#[test]
fn the_unified_settlement_credits_a_profit_and_keeps_an_unpayable_deficit() {
    let feed = feed_with_meta(&[("HYPE", "61.66", "61.66")], meta_with_table("HYPE", 10));

    let mut profit = unified_account("5", "2.5");
    profit.settle_unified(&feed).unwrap();
    assert_eq!(profit.spot[&COLLATERAL_TOKEN].total, "7.5".parse().unwrap());
    assert_eq!(profit.perp_balance(""), Decimal::ZERO);

    let mut under_water = unified_account("0.05", "-0.2");
    under_water.settle_unified(&feed).unwrap();
    assert_eq!(under_water.spot[&COLLATERAL_TOKEN].total, Decimal::ZERO);
    assert_eq!(under_water.perp_balance(""), "-0.15".parse().unwrap());

    let mut reserved = unified_account("10", "-8");
    reserved.spot.get_mut(&COLLATERAL_TOKEN).unwrap().hold = Decimal::from(4);
    reserved.settle_unified(&feed).unwrap();
    assert_eq!(reserved.spot[&COLLATERAL_TOKEN].total, Decimal::from(4));
    assert_eq!(reserved.perp_balance(""), Decimal::from(-2));

    // No spot row at all: nothing to pay from, and none is created.
    let mut no_spot = Account {
        perps: default_perps(Decimal::from(-1), 0),
        mode: AccountMode::UnifiedAccount,
        ..Account::default()
    };
    no_spot.settle_unified(&feed).unwrap();
    assert!(no_spot.spot.is_empty());
    assert_eq!(no_spot.perp_balance(""), Decimal::from(-1));
}

/// An isolated leg's margin is parked on its position and is still inside
/// the spot total (the docs' ratio: `available = spotTotal −
/// isolatedMargin`), so the ledger rests at minus that margin and only
/// what the dex realized beyond it settles.
#[test]
fn the_unified_settlement_leaves_an_isolated_legs_margin_where_it_is() {
    let feed = feed_with_meta(&[("BTC", "100.0", "100.0")], meta_with_table("BTC", 10));
    let mut account = unified_account("50", "-10");
    account.positions.insert("BTC".into(), isolated_leg(10));
    account.settle_unified(&feed).unwrap();
    assert_eq!(account.spot[&COLLATERAL_TOKEN].total, Decimal::from(50));
    assert_eq!(account.perp_balance(""), Decimal::from(-10));

    // A fee of 3 on top of the parked margin: the fee settles, the margin stays.
    *account.perp_balance_mut("") = Decimal::from(-13);
    account.settle_unified(&feed).unwrap();
    assert_eq!(account.spot[&COLLATERAL_TOKEN].total, Decimal::from(47));
    assert_eq!(account.perp_balance(""), Decimal::from(-10));
}

/// A standard account's ledgers are its balances: nothing moves.
#[test]
fn a_standard_accounts_ledgers_are_not_settled_into_spot() {
    let feed = feed_with_meta(&[("HYPE", "61.66", "61.66")], meta_with_table("HYPE", 10));
    for mode in [AccountMode::Default, AccountMode::Disabled] {
        for ledger in ["-0.11024468", "3"] {
            let mut account = unified_account("0.161370578", ledger);
            account.mode = mode;
            account.settle_unified(&feed).unwrap();
            assert_eq!(
                account.spot[&COLLATERAL_TOKEN].total,
                "0.161370578".parse().unwrap()
            );
            assert_eq!(account.perp_balance(""), ledger.parse().unwrap());
        }
    }
}

/// The served unified summary carries a **cross** position's margin too,
/// not only an isolated one. After a mode switch the cash is on spot and
/// the perp summary is `hold + unrealized`; an isolated-only add served
/// unrealized alone and the consumer's whole lost the whole margin.
/// Pinned on the live measurement (2026-11-22): spot `294.76203024`, hold
/// `290.99832`, perp `−9.0528` made the consumer read `−5.29` for an
/// account whose equity was `285.71`.
#[test]
fn the_unified_perp_summary_carries_a_cross_margin_too() {
    let feed = feed_with_meta(&[("BTC", "105.0", "105.0")], meta_with_table("BTC", 10));
    let mut account = Account {
        mode: AccountMode::UnifiedAccount,
        ..Account::default()
    };
    // The switch folded the perp cash into spot: the ledger is empty and
    // the position's margin is held on the spot token.
    account.positions.insert(
        "BTC".into(),
        Position {
            szi: Decimal::ONE,
            entry_px: Decimal::from(100),
            leverage: MarginMode::Cross,
            leverage_value: 10,
            margin_used: Decimal::from(10),
            isolated_margin: Decimal::ZERO,
            funding_all_time: Decimal::ZERO,
            funding_since_open: Decimal::ZERO,
            funding_since_change: Decimal::ZERO,
        },
    );
    account.spot.insert(
        COLLATERAL_TOKEN,
        SpotEntry {
            coin: "USDC".into(),
            total: Decimal::from(50),
            hold: Decimal::from(10),
            entry_ntl: Decimal::ZERO,
        },
    );
    let v = view(&account, &feed, &crate::sim::hl(), "").unwrap();
    assert_eq!(
        v.margin_summary.account_value,
        Decimal::from(15),
        "the held margin (10) plus the unrealized pnl (5)"
    );
    assert_eq!(
        v.perp_account_value,
        Decimal::from(5),
        "the order lane keeps the perp-cash figure (unrealized only)"
    );
    let hold = unified_hold(&account, &feed, COLLATERAL_TOKEN).unwrap();
    assert_eq!(hold, Decimal::from(10));
    assert_eq!(
        Decimal::from(50) - hold + v.margin_summary.account_value,
        Decimal::from(55),
        "the consumer's whole is spot + pnl, not spot − margin + pnl"
    );
}

/// Maintenance is never fabricated: no meta is warming, an unknown asset
/// or a zero max leverage is a named refusal — not a zero rate that would
/// let the liquidation check skip a shortfall.
#[test]
fn maintenance_requires_the_live_meta() {
    let err = Margining {
        schedule: &crate::hyperliquid::MARGIN,
        meta: None,
    }
    .tiers("BTC")
    .unwrap_err();
    assert!(matches!(err, Error::Warming), "{err}");
    let meta = meta_with("ETH", 10);
    let err = Margining {
        schedule: &crate::hyperliquid::MARGIN,
        meta: Some(&crate::instruments::registry(&meta)),
    }
    .tiers("BTC")
    .unwrap_err();
    assert!(matches!(err, Error::NotFound { .. }), "{err}");
    let zero = meta_with("BTC", 0);
    let err = Margining {
        schedule: &crate::hyperliquid::MARGIN,
        meta: Some(&crate::instruments::registry(&zero)),
    }
    .tiers("BTC")
    .unwrap_err();
    assert!(matches!(err, Error::NotFound { .. }), "{err}");
    let meta = meta_with("BTC", 10);
    assert_eq!(
        Margining {
            schedule: &crate::hyperliquid::MARGIN,
            meta: Some(&crate::instruments::registry(&meta))
        }
        .tiers("BTC")
        .unwrap()[0]
            .rate,
        Decimal::new(5, 2),
        "1 / (2 * 10x)"
    );
}

/// A liquidation denominator of zero has no price: refused by name, never
/// answered with the mark (which would look like a valid liquidation).
#[test]
fn a_zero_liquidation_denominator_is_refused() {
    let tiers = [MaintenanceTier {
        lower_bound: Decimal::ZERO,
        max_leverage: 1,
        rate: Decimal::ONE,
        deduction: Decimal::ZERO,
    }];
    let err = solve_liquidation_px(&LiquidationLeg {
        tiers: &tiers,
        equity: Decimal::ONE,
        other_maintenance: Decimal::ZERO,
        direction: Direction::Long,
        size: Decimal::ONE,
        mark: Decimal::from(100),
    })
    .unwrap_err();
    assert!(
        matches!(err, diorama_market::Error::DivideByZero { .. }),
        "{err}"
    );
}

/// A zero-size position is a closed one: the served state drops the row
/// (the consumer's flat-rows-dropped gate), while the internal map may keep it
/// until a mutation clears it.
#[test]
fn flat_rows_are_dropped_from_the_served_state() {
    let feed = feed_with(&[("BTC", "100", "100")]);
    let mut account = Account {
        perps: default_perps(Decimal::from(10), 0),
        ..Account::default()
    };
    account.positions.insert(
        "BTC".into(),
        Position {
            szi: Decimal::ZERO,
            entry_px: Decimal::from(100),
            leverage: MarginMode::Cross,
            leverage_value: 10,
            margin_used: Decimal::ZERO,
            isolated_margin: Decimal::ZERO,
            funding_all_time: Decimal::ZERO,
            funding_since_open: Decimal::ZERO,
            funding_since_change: Decimal::ZERO,
        },
    );
    let s = crate::render::clearinghouse(&account, &feed, &crate::sim::hl(), "", 1).unwrap();
    assert!(s.asset_positions.is_empty(), "flat row served");
    assert_eq!(s.margin_summary.account_value, Decimal::from(10));
}

/// An empty account is never "below maintenance" (negative equity is a
/// state the venue reports, not a repeated liquidation).
#[test]
fn empty_account_never_liquidates() {
    let feed = feed_with(&[("BTC", "50", "50")]);
    let mut account = Account {
        perps: default_perps(Decimal::from(-100), 0),
        ..Account::default()
    };
    assert!(
        liquidate_if_needed(&mut account, &feed, &crate::sim::hl(), "")
            .unwrap()
            .is_none()
    );
}

/// Below maintenance, the position closes at the mark and the balance
/// becomes the account value.
#[test]
fn liquidation_closes_at_the_mark() {
    let feed = feed_with_meta(&[("BTC", "50", "50")], meta_with_table("BTC", 10));
    let mut account = Account {
        perps: default_perps(Decimal::from(1), 0), // tiny balance
        ..Account::default()
    };
    account.positions.insert(
        "BTC".into(),
        Position {
            szi: Decimal::ONE,
            entry_px: Decimal::from(100), // deep loss: uPnL = −50
            leverage: MarginMode::Cross,
            leverage_value: 10,
            margin_used: Decimal::from(10),
            isolated_margin: Decimal::ZERO,
            funding_all_time: Decimal::ZERO,
            funding_since_open: Decimal::ZERO,
            funding_since_change: Decimal::ZERO,
        },
    );
    // accountValue = 1 − 50 = −49; maintenance = 50·1/(2·10) = 2.5 → liquidate.
    let liq = liquidate_if_needed(&mut account, &feed, &crate::sim::hl(), "")
        .unwrap()
        .expect("liquidated");
    assert_eq!(liq.positions_closed, vec!["BTC"]);
    assert!(account.positions.is_empty());
    assert_eq!(
        account.perp_balance(""),
        Decimal::from(1) - Decimal::from(50)
    );
}

/// The isolated liquidation price follows the exact formula.
#[test]
fn isolated_liquidation_price_formula() {
    let szi = Decimal::new(335, 4); // 0.0335
    let margin = Decimal::new(4_967_826, 6);
    let mark = Decimal::new(29859, 1);
    let rate = Decimal::ONE / Decimal::from(2 * 50); // tier: 50x → l = 1/100
    let tiers = [MaintenanceTier {
        lower_bound: Decimal::ZERO,
        max_leverage: 50,
        rate,
        deduction: Decimal::ZERO,
    }];
    let liq = solve_liquidation_px(&LiquidationLeg {
        tiers: &tiers,
        equity: margin,
        other_maintenance: Decimal::ZERO,
        direction: Direction::Long,
        size: szi,
        mark,
    })
    .unwrap()
    .expect("a long with this margin liquidates");
    // Long: mark − (margin − |size|·mark·l)/size/(1 − l). The docs' live
    // example is 2866.26936529; the old formula (no maintenance
    // subtraction) gave 2836.1087743102668475802804161.
    let maintenance = szi * mark * rate;
    let expected = mark - (margin - maintenance) / szi / (Decimal::ONE - rate);
    assert!(
        (liq - expected).abs() < Decimal::new(1, 18),
        "{liq} vs {expected}"
    );
    // The docs' figure, to the precision of their rounded inputs.
    assert_eq!(liq.round_dp(3), Decimal::new(2_866_269, 3));
}

/// The served terms of a unified account's USDC pool, as the consumer
/// reads them (`daloc-client::margin_venue::reconcile_unified`).
pub(crate) struct Closure {
    /// `available + Σ (crossMaintenanceMarginUsed + Σ isolated marginUsed)
    /// − ((spot total − spot hold) + spot order reserve + Σ
    /// marginSummary.accountValue)`, **each term the number the wire
    /// carries** ([`decimal_nano::served`]): what the consumer computes,
    /// and exactly zero.
    pub(crate) residual: Decimal,
    /// The consumer's whole: `(spot total − spot hold) + Σ accountValue`.
    pub(crate) whole: Decimal,
    /// The money: spot total + perp cash (ledgers + isolated margins) + uPnL.
    pub(crate) money: Decimal,
    pub(crate) hold: Decimal,
    pub(crate) total: Decimal,
    pub(crate) available: Decimal,
    /// The largest `|accountValue − crossAccountValue − Σ isolated
    /// marginUsed|` over the dexes (the venue's own summary split).
    pub(crate) split_gap: Decimal,
}

pub(crate) fn unified_closure(account: &Account, feed: &MarketFeed) -> Closure {
    let entry = account.spot.get(&COLLATERAL_TOKEN).expect("a USDC entry");
    let hold = served_hold(account, feed, entry, COLLATERAL_TOKEN).unwrap();
    let available = crate::render::available_after_maintenance(account, feed, &crate::sim::hl())
        .unwrap()
        .into_iter()
        .find(|(t, _)| *t == COLLATERAL_TOKEN)
        .expect("a unified account serves the USDC available")
        .1;
    let (mut values, mut split_gap) = (Decimal::ZERO, Decimal::ZERO);
    let (mut served_values, mut served_requirement) = (Decimal::ZERO, Decimal::ZERO);
    let wire = decimal_nano::served;
    let mut money = entry.total;
    for dex in account.dexs_with_activity() {
        let s = crate::render::clearinghouse(account, feed, &crate::sim::hl(), &dex, 1).unwrap();
        assert!(crate::render::identity_holds(&s), "the perp identity on dex `{dex}`");
        let isolated: Decimal = s
            .asset_positions
            .iter()
            .filter(|r| r.position.leverage.kind == MarginMode::Isolated)
            .map(|r| r.position.margin_used)
            .sum();
        values += s.margin_summary.account_value;
        served_values += wire(s.margin_summary.account_value);
        served_requirement += wire(s.cross_maintenance_margin_used)
            + s.asset_positions
                .iter()
                .filter(|r| r.position.leverage.kind == MarginMode::Isolated)
                .map(|r| wire(r.position.margin_used))
                .sum::<Decimal>();
        split_gap = split_gap.max(
            (s.margin_summary.account_value - s.cross_margin_summary.account_value - isolated).abs(),
        );
        money += account.perp_balance(&dex)
            + s.asset_positions.iter().map(|r| r.position.unrealized_pnl).sum::<Decimal>();
    }
    money += account.positions.values().map(|p| p.isolated_margin).sum::<Decimal>();
    let whole = entry.total - hold + values;
    // The money check is in exact terms; the identity is the wire's.
    let served_pool = wire(entry.total) - wire(hold) + entry.hold + served_values;
    Closure {
        residual: available + served_requirement - served_pool,
        whole,
        money,
        hold,
        total: entry.total,
        available,
        split_gap,
    }
}

/// The default dex (`BTC`, `HYPE`) and a USDC builder dex (`xyz`), each
/// coin at its given mark.
fn pool_feed(marks: &[(&str, &str)]) -> MarketFeed {
    let feed = MarketFeed::memory(Vec::new());
    let now = crate::now_ms();
    feed.put_meta(crate::sim::meta_of(&[("BTC", 10), ("HYPE", 10)]), now);
    feed.put_dex_meta("xyz".into(), crate::sim::meta_of(&[("xyz:TSLA", 10)]), now);
    for (coin, px) in marks {
        feed.put_ctx((*coin).to_string(), crate::wire::test_ctx(px, px), now);
    }
    feed
}

/// A position as the order lane leaves it: margin `|szi|·entry/leverage`,
/// parked on the leg (`isolated_margin`) when isolated.
fn leg(szi: &str, entry: &str, leverage: MarginMode, value: u32) -> Position {
    let (szi, entry_px): (Decimal, Decimal) = (szi.parse().unwrap(), entry.parse().unwrap());
    let margin = szi.abs() * entry_px / Decimal::from(value);
    Position {
        szi,
        entry_px,
        leverage,
        leverage_value: value,
        margin_used: margin,
        isolated_margin: if leverage == MarginMode::Isolated { margin } else { Decimal::ZERO },
        funding_all_time: Decimal::ZERO,
        funding_since_open: Decimal::ZERO,
        funding_since_change: Decimal::ZERO,
    }
}

fn unified(spot: &str, ledgers: &[(&str, &str)], legs: Vec<(&str, Position)>) -> Account {
    let mut account = Account {
        mode: AccountMode::UnifiedAccount,
        ..Account::default()
    };
    for (dex, balance) in ledgers {
        *account.perp_balance_mut(dex) = balance.parse().unwrap();
    }
    for (coin, p) in legs {
        account.positions.insert(coin.to_string(), p);
    }
    spot_entry(
        &mut account,
        crate::sim::TokenRef {
            index: COLLATERAL_TOKEN,
            coin: "USDC",
        },
    )
    .total = spot.parse().unwrap();
    account
}

fn assert_closes(name: &str, c: &Closure) {
    let tolerance = Decimal::new(1, 12);
    assert_eq!(c.residual, Decimal::ZERO, "{name}: the identity over the served terms is exact");
    assert!((c.whole - c.money).abs() <= tolerance, "{name}: whole {} vs money {}", c.whole, c.money);
    assert!(c.hold >= Decimal::ZERO && c.hold <= c.total, "{name}: hold {} outside [0, {}]", c.hold, c.total);
    assert!(c.split_gap <= tolerance, "{name}: summary split gap {}", c.split_gap);
}

/// **The measured `0xc86c` book (2026-11-24).** A unified account holding
/// an isolated 3x HYPE short (`szi −0.17`, entry `62.711`), its ledger
/// `−3.608214152` after the isolated open debited a ledger the unified
/// switch had emptied, spot USDC `32.28201204`. The sim served hold `0.0`
/// (the short's sale proceeds read as perp cash), cross `−3.608214152`,
/// and `tokenToAvailableAfterMaintenance` `25.026674554833` — the isolated
/// margin excluded twice and so the consumer's identity missing by
/// `−3.647123333` on every poll.
#[test]
fn the_measured_unified_isolated_short_closes_the_pool_identity() {
    let feed = pool_feed(&[("HYPE", "62.161")]);
    let account = unified(
        "32.28201204",
        &[("", "-3.608214152")],
        vec![("HYPE", leg("-0.17", "62.711", MarginMode::Isolated, 3))],
    );
    let s = crate::render::clearinghouse(&account, &feed, &crate::sim::hl(), "", 1).unwrap();
    let row = &s.asset_positions[0].position;
    assert_eq!(row.margin_used.round_dp(9), "3.647123333".parse().unwrap(), "the measured row");
    let c = unified_closure(&account, &feed);
    assert_closes("0xc86c", &c);
    let margin = "10.66087".parse::<Decimal>().unwrap() / Decimal::from(3);
    assert_eq!(c.hold, margin, "the short's whole margin is held on spot, not 0");
    // Before: 0.038909182 (ledger + isolated equity). Now the held margin too.
    let unrealized: Decimal = "0.0935".parse().unwrap();
    assert_eq!(
        s.margin_summary.account_value.round_dp(18),
        ("-3.608214152".parse::<Decimal>().unwrap() + margin + unrealized + c.hold).round_dp(18),
        "the perp summary carries the held margin"
    );
    assert_eq!(
        s.cross_margin_summary.account_value.round_dp(9),
        "-0.054590819".parse().unwrap(),
        "the cross leg is the ledger's own debt (funding/fees), not minus the isolated margin"
    );
    // Spot + the ledger, the isolated equity leaving once: 28.673797888 in
    // exact terms. The served figure is summed from the served terms, so it
    // is that to the wire's last digit; the bound the venue moves money
    // against is the exact one.
    let pool: Decimal = "28.673797888".parse().unwrap();
    assert_eq!(c.available, "28.673797889".parse().unwrap());
    assert_eq!(
        spot_bridge_bound(&account, &feed, &crate::sim::hl(), COLLATERAL_TOKEN)
            .unwrap()
            .map(|b| b.round_dp(12)),
        Some(pool),
        "a rounding never adds to what may leave"
    );
}

/// **A unified cross short** (the cash folded to spot, ledger 0): the
/// margin is held on spot — the short's proceeds are its liability, not
/// cash — and the cross unrealized pnl is part of the available figure.
#[test]
fn a_unified_cross_short_holds_its_margin_and_closes_the_pool_identity() {
    let feed = pool_feed(&[("BTC", "95")]);
    let account = unified("100", &[], vec![("BTC", leg("-1", "100", MarginMode::Cross, 10))]);
    let c = unified_closure(&account, &feed);
    assert_closes("cross short", &c);
    assert_eq!(c.hold, Decimal::from(10));
    assert_eq!(c.whole, Decimal::from(105), "spot 100 + uPnL 5");
    let maintenance = crate::render::clearinghouse(&account, &feed, &crate::sim::hl(), "", 1)
        .unwrap()
        .cross_maintenance_margin_used;
    assert_eq!(c.available, Decimal::from(105) - maintenance);
}

/// Every other measured shape closes too: cross long on positive cash,
/// isolated long, a mixed book across the default dex and a USDC builder
/// dex, both flat books of the 2026-11-23 measurements, a negative ledger
/// under a long, and a hold the spot balance bounds.
#[test]
fn every_unified_book_shape_closes_the_pool_identity() {
    for (name, account, feed, hold) in unified_book_shapes() {
        let c = unified_closure(&account, &feed);
        assert_closes(name, &c);
        assert_eq!(c.hold, hold, "{name}: the spot-held margin");
    }
    // The flat books' wholes are the measured ones.
    let flat = unified("25.636991", &[("", "-0.02834862")], vec![]);
    assert_eq!(unified_closure(&flat, &pool_feed(&[])).whole, "25.60864238".parse().unwrap());
    let flat = unified("1.27764947", &[("", "0.01456802")], vec![]);
    assert_eq!(unified_closure(&flat, &pool_feed(&[])).whole, "1.29221749".parse().unwrap());
}

/// The shapes: `(name, account, feed at the marks, expected served hold)`.
#[allow(clippy::too_many_lines, reason = "a data table: one row per measured book shape")]
fn unified_book_shapes() -> Vec<(&'static str, Account, MarketFeed, Decimal)> {
    vec![
        (
            "cross long, positive cash",
            unified("100", &[("", "4")], vec![("BTC", leg("1", "100", MarginMode::Cross, 10))]),
            pool_feed(&[("BTC", "90")]),
            Decimal::from(6),
        ),
        (
            "isolated long",
            unified("50", &[("", "-10")], vec![("BTC", leg("1", "100", MarginMode::Isolated, 10))]),
            pool_feed(&[("BTC", "110")]),
            Decimal::from(10),
        ),
        (
            "isolated short, cash covers",
            unified("50", &[("", "30")], vec![("HYPE", leg("-2", "50", MarginMode::Isolated, 5))]),
            pool_feed(&[("HYPE", "55")]),
            Decimal::ZERO,
        ),
        (
            "mixed, two dexes",
            unified(
                "500",
                &[("", "-15"), ("xyz", "3")],
                vec![
                    ("BTC", leg("1", "100", MarginMode::Cross, 10)),
                    ("HYPE", leg("-2", "50", MarginMode::Isolated, 5)),
                    ("xyz:TSLA", leg("-1", "200", MarginMode::Cross, 10)),
                ],
            ),
            pool_feed(&[("BTC", "105"), ("HYPE", "48"), ("xyz:TSLA", "210")]),
            // default: 30 margin, wallet 5 → 25; xyz: 20 margin, wallet 3 → 17.
            Decimal::from(42),
        ),
        (
            "flat after a round trip",
            unified("25.636991", &[("", "-0.02834862")], vec![]),
            pool_feed(&[]),
            Decimal::ZERO,
        ),
        (
            "flat, positive perp cash",
            unified("1.27764947", &[("", "0.01456802")], vec![]),
            pool_feed(&[]),
            Decimal::ZERO,
        ),
        (
            "negative ledger under a long",
            unified("80", &[("", "-30")], vec![("BTC", leg("2", "100", MarginMode::Cross, 10))]),
            pool_feed(&[("BTC", "97")]),
            Decimal::from(20),
        ),
        (
            "hold bounded by the spot balance",
            unified("2", &[], vec![("BTC", leg("-1", "100", MarginMode::Cross, 10))]),
            pool_feed(&[("BTC", "100")]),
            Decimal::from(2),
        ),
    ]
}

#[test]
fn ctx_of_needs_a_funding_source() {
    // A price override owns mark+oracle over an empty cache: the prices
    // compose, but no funding exists anywhere — the minimal ctx is not
    // servable (a zero would be a silent lie), so the WS lane skips the
    // push and retries on the next tick.
    use crate::feed::PriceOverride;
    let feed = MarketFeed::memory(Vec::new());
    feed.own_price(
        "BTC",
        PriceOverride {
            mark: Decimal::from(100),
            oracle: Decimal::from(101),
        },
    )
    .unwrap();
    assert!(crate::feed::ctx_of(&feed, "BTC").is_none());
    // With a funding source the ctx serves (the crash-lane shape: the
    // override wins over the absent cache).
    feed.own_funding("BTC", Decimal::new(125, 7), None).unwrap();
    let ctx = crate::feed::ctx_of(&feed, "BTC").unwrap();
    assert_eq!(ctx.funding, Decimal::new(125, 7));
    assert_eq!(ctx.mark_px, Decimal::from(100));
    assert_eq!(ctx.oracle_px, Decimal::from(101));
}
