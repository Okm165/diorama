//! The engine under a venue that margins each market by its own fractions
//! (Lighter's shape): a close-out level per leg, the initial-margin transfer
//! floor, and Lighter's waterfall (docs.lighter.xyz, Liquidations & LLP) —
//! below maintenance the account's orders are canceled and its positions
//! closed one by one by IOCs at their zero prices, the LLP taking up to 1 %
//! of each out of the improvement; below close-out the LLP takes the
//! positions over in ascending unrealized pnl while it keeps its initial
//! margin, and what it refuses is deleveraged at the zero price. The figures
//! are Lighter's documented ones (BTC/ETH: 2 %, 1.2 %, 0.8 %); none of them
//! is a Hyperliquid value.
use super::account::{self, LeverageSetting};
use super::fixture::{clock, dec, fractions_market, Fixture, NOW};
use super::order::{Order, Tif};
use super::Sim;
use crate::id::AccountId;
use crate::market::Market;
use crate::mode::MarginMode;
use crate::rules::{
    Action, Adl, Admission, AdlPrice, AdlRank, Backstop, BookClose, CloseFee, ClosePrice, DeployerScale, FeeSchedule,
    FundingRule, Idle, Ladder, Level, MarginSchedule, MaxValue, OrderRules, Rates,
    Rules, Rung, Sequence, Share, TransferRule, VaultGuard,
};
use rust_decimal::Decimal;

/// The insurance fund's account, a trader's and a counterparty's, keyed by
/// index.
const LLP: AccountId = AccountId::Index(1);
const TRADER: AccountId = AccountId::Index(281_474_976_710_655);
const OTHER: AccountId = AccountId::Index(7);

/// ETH's fractions: 5 % default, 2 % least initial, 1.2 %, 0.8 %.
const ETH: [&str; 4] = ["0.05", "0.02", "0.012", "0.008"];
/// A thinner market's: 10 %, 3.33 %, 2 %, 1.2 %.
const ALT: [&str; 4] = ["0.10", "0.0333", "0.02", "0.012"];

/// The rules: Lighter's ladder, no trading fees.
pub(super) fn rules() -> Rules {
    let zero = Rates {
        taker: Decimal::ZERO,
        maker: Decimal::ZERO,
    };
    let rung = |below, action, idle| Rung { below, action, idle };
    let close = BookClose {
        price: ClosePrice::ZeroPrice,
        partial: None,
        sequence: Sequence::OneByOne,
        fee: CloseFee::Improvement {
            cap: dec("0.01"),
            to: LLP,
        },
    };
    let llp = Backstop {
        vault: LLP,
        guard: VaultGuard::InitialMargin,
    };
    let below = Level::Maintenance(Share::WHOLE);
    Rules {
        margin: MarginSchedule::Fractions,
        transfer: TransferRule::Initial,
        ladder: Ladder {
            rungs: vec![
                rung(Level::CloseOut, Action::Backstop(llp), Idle::Escalate),
                rung(Level::CloseOut, Action::Adl(Adl { price: AdlPrice::ZeroPrice, rank: AdlRank::ProfitTimesLeverage }), Idle::Defer),
                rung(below, Action::CancelAll, Idle::Escalate),
                rung(below, Action::BookClose(close), Idle::Defer),
            ],
            retry_after_ms: 30_000,
        },
        fees: FeeSchedule {
            perp: zero,
            spot: zero,
            deployer: DeployerScale::Flat,
            builder_cap: 0,
        },
        orders: OrderRules {
            minimum: None,
            oracle_band: None,
            max_value: None,
        },
        pre_liquidation: false,
        funding: FundingRule::hourly(),
        admission: admission(),
        nonces: crate::signer::NonceRule::Sequential,
        cash: crate::rules::Cash::Exact,
    }
}

/// Lighter's checks at the API: the minimums of an order that may rest, and
/// a 5 % fat-finger band.
fn admission() -> Admission {
    Admission {
        resting_minimums: true,
        fat_finger: Some(dec("0.05")),
    }
}

/// ETH and ALT, quoted at 100 ± 0.1 and 10 ± 0.01.
struct Venue {
    sim: Sim,
    market: Fixture,
}

impl Venue {
    fn new() -> Self {
        let market = Fixture::new(vec![fractions_market("ETH", ETH), fractions_market("ALT", ALT)]);
        market.quote("ETH", "100", "0.1");
        market.quote("ALT", "10", "0.01");
        Self {
            sim: Sim::new(super::SimState::default(), None, (1024, rules()), clock),
            market,
        }
    }

    fn deposit(&self, amount: &str) {
        self.fund(TRADER, amount);
    }

    fn fund(&self, who: AccountId, amount: &str) {
        self.sim
            .with_account(who, |a| {
                a.credit_perp("", dec(amount), "test deal")?;
                Ok(())
            })
            .unwrap();
    }

    /// A long of `size` at `leverage`, cross, filled at the ask.
    fn long(&self, coin: &str, size: &str, leverage: u32) -> Decimal {
        self.take(TRADER, (coin, true, size), leverage)
    }

    /// `who` takes `size` of `coin` at `leverage`, cross, from the book.
    fn take(&self, who: AccountId, (coin, is_buy, size): (&str, bool, &str), leverage: u32) -> Decimal {
        let setting = LeverageSetting {
            mode: MarginMode::Cross,
            leverage,
        };
        let meta = self.market.registry_for_lookup(coin);
        self.sim.set_leverage(who, coin, setting, meta.as_ref()).unwrap();
        let fill = self
            .sim
            .order(&self.market, who, &order(coin, is_buy, size, None, Tif::Ioc))
            .unwrap();
        fill.avg_px
    }

    /// 30 USDC, then a 10 ETH long at 50x (entry 100.1: the ask).
    fn open_long(&self) {
        self.deposit("30");
        assert_eq!(self.long("ETH", "10", 50), dec("100.1"));
    }

    fn balance(&self, who: AccountId) -> Decimal {
        self.sim.account(who).unwrap().unwrap().perp_balance("")
    }

    fn szi(&self, who: AccountId, coin: &str) -> Option<Decimal> {
        let account = self.sim.account(who).unwrap()?;
        account.positions.get(coin).map(|p| p.szi)
    }
}

fn order(coin: &str, is_buy: bool, size: &str, limit_px: Option<&str>, tif: Tif) -> Order {
    Order {
        coin: coin.into(),
        is_buy,
        size: dec(size),
        limit_px: limit_px.map(dec),
        tif,
        reduce_only: false,
        cloid: None,
        trigger: None,
    }
}

/// The lane checks only the order rules the venue names. With none named (a
/// venue that judges an order at its API), an IOC worth $1 and a bid resting
/// at a twentieth of the oracle trade; a minimum, a band and a cap named
/// refuse them, and the order above the cap, by the venue's own strings.
#[test]
fn the_lane_checks_only_the_order_rules_the_venue_names() {
    let venue = Venue::new();
    venue.deposit("1000");
    let dollar = order("ETH", true, "0.01", Some("101"), Tif::Ioc);
    let far = order("ETH", true, "3", Some("5"), Tif::Gtc);
    assert_eq!(venue.sim.order(&venue.market, TRADER, &dollar).unwrap().avg_px, dec("100.1"));
    assert!(venue.sim.place(&venue.market, TRADER, &far).unwrap().resting.is_some());
    let named = OrderRules {
        minimum: Some(dec("10")),
        oracle_band: Some(dec("0.8")),
        max_value: Some(MaxValue {
            tiers: &[(0, 1_000)],
            limit_multiple: 1,
        }),
    };
    let meta = venue.market.registry_for_lookup("ETH");
    let refusal = |o: &Order| {
        super::validate::validate_order(&venue.market, meta.as_ref(), &named, o, None)
            .unwrap_err()
            .to_string()
    };
    assert_eq!(refusal(&dollar), "Order must have minimum value of $10.");
    assert_eq!(refusal(&far), "Order price too far from oracle");
    let large = order("ETH", true, "11", Some("100"), Tif::Ioc);
    assert!(refusal(&large).contains("exceeds the maximum 1000"), "{}", refusal(&large));
}

/// A flat schedule margins the view: maintenance is the market's fraction
/// of notional, the row's max leverage is what its least initial fraction
/// allows, an account that set no leverage takes what the default fraction
/// allows, and the transfer floor is the initial margin alone.
#[test]
fn a_flat_schedule_margins_the_view() {
    let venue = Venue::new();
    let meta = venue.market.registry_for_lookup("ETH").unwrap();
    assert_eq!(
        venue.sim.leverage_for(TRADER, "ETH", Some(&meta)).unwrap(),
        20,
        "5 % default: 20x"
    );
    venue.open_long();
    let account = venue.sim.account(TRADER).unwrap().unwrap();
    let v = account::view(&account, &venue.market, venue.sim.rules(), "").unwrap();
    assert_eq!(v.cross_maintenance_margin_used, dec("12.000"), "1000 × 1.2 %");
    assert_eq!(v.asset_positions[0].max_leverage, 50);
    // Equity 30 − 10 × 0.1 = 29, initial at the mark 1000 / 50 = 20 (the view
    // margins at the mark, not the entry 100.1): withdrawable 9.0.
    assert_eq!(v.withdrawable, dec("9.0"));
}

/// Below maintenance and above close-out the ladder cancels the account's
/// orders, then closes the position by an IOC at its zero price — the book's
/// bid is better, so it fills there — and the LLP takes 1 % of the close's
/// notional out of the improvement.
#[test]
fn below_maintenance_orders_are_canceled_and_the_position_closes_at_the_zero_price() {
    let venue = Venue::new();
    venue.open_long();
    let resting = venue
        .sim
        .place(&venue.market, TRADER, &order("ETH", true, "0.3", Some("50"), Tif::Gtc))
        .unwrap();
    assert!(resting.resting.is_some(), "the bid rests");
    // Mark 98.2: equity 30 − 19 = 11 < maintenance 11.784, above close-out 7.856.
    venue.market.quote("ETH", "98.2", "0.1");
    let out = venue.sim.check_all(&venue.market, NOW).unwrap();
    assert_eq!(out.len(), 1, "one liquidation");
    assert!(
        venue.sim.resting_orders(Some(TRADER)).unwrap().is_empty(),
        "the account's orders were canceled first"
    );
    assert_eq!(venue.szi(TRADER, "ETH"), None, "the position closed whole");
    // Zero price 98.2 − 11.784 × 11 / (10 × 11.784) = 97.1; the bid is 98.1.
    // Realized 10 × (98.1 − 100.1) = −20; the improvement is 10 × 1 = 10,
    // so the fee is the cap, 981 × 1 % = 9.81.
    assert_eq!(venue.balance(TRADER), dec("30") - dec("20") - dec("9.81"));
    assert_eq!(venue.szi(LLP, "ETH"), None, "the LLP took no position");
    assert_eq!(venue.balance(LLP), dec("9.81"), "the LLP keeps the fee");
}

/// Below close-out the LLP takes the leg over at the mark: the position,
/// and the leg's equity once nothing is left.
#[test]
fn below_close_out_the_llp_takes_the_leg() {
    let venue = Venue::new();
    venue.fund(LLP, "1000");
    venue.open_long();
    // Mark 97.5: equity 30 − 26 = 4 < close-out 7.8.
    venue.market.quote("ETH", "97.5", "0.1");
    let out = venue.sim.check_all(&venue.market, NOW).unwrap();
    assert_eq!(out.len(), 1, "one liquidation");
    assert_eq!(venue.szi(TRADER, "ETH"), None);
    assert_eq!(venue.balance(TRADER), Decimal::ZERO, "the equity went with it");
    assert_eq!(venue.szi(LLP, "ETH"), Some(dec("10")), "the LLP holds the same side");
    let llp = venue.sim.account(LLP).unwrap().unwrap();
    assert_eq!(llp.positions["ETH"].entry_px, dec("97.5"), "taken at the mark");
    assert_eq!(venue.balance(LLP), dec("1004"));
}

/// The LLP takes positions in ascending unrealized pnl only while it keeps
/// its initial margin: the one it cannot carry stays with the account, which
/// keeps its equity, and is deleveraged at its zero price against the
/// opposite side once the account is below close-out again.
#[test]
fn what_the_llp_cannot_carry_is_deleveraged_at_the_zero_price() {
    let venue = Venue::new();
    venue.fund(LLP, "25");
    venue.fund(OTHER, "1000");
    assert_eq!(venue.take(OTHER, ("ALT", false, "100"), 30), dec("9.99"));
    venue.deposit("60");
    venue.long("ETH", "10", 50);
    venue.long("ALT", "100", 30);
    // Equity 60 − 45 − 1 = 14 < close-out 956 × 0.8 % + 1000 × 1.2 % = 19.648.
    venue.market.quote("ETH", "95.6", "0.1");
    venue.sim.check_all(&venue.market, NOW).unwrap();
    // ETH (−45) goes first: 956 / 50 = 19.12 of margin fits in 25; ALT's
    // 1000 / 30 on top does not.
    assert_eq!(venue.szi(LLP, "ETH"), Some(dec("10")));
    assert_eq!(venue.szi(LLP, "ALT"), None, "refused: the LLP would fall below its initial margin");
    assert_eq!(venue.szi(TRADER, "ALT"), Some(dec("100")));
    assert_eq!(venue.balance(TRADER), dec("15"), "ETH closed at the mark; the equity stays");
    // ALT at 9.9: equity 15 − 11 = 4 < close-out 11.88; the LLP still
    // refuses, and the short is deleveraged against the account at ALT's
    // zero price, 9.9 × (1 − 2 % × 4 / 19.8) = 9.86.
    venue.market.quote("ALT", "9.9", "0.01");
    let out = venue.sim.check_all(&venue.market, NOW).unwrap();
    assert_eq!(out.len(), 1, "one liquidation");
    assert_eq!(venue.szi(TRADER, "ALT"), None);
    assert_eq!(venue.szi(OTHER, "ALT"), None, "the opposite side closed against it");
    // Realized 100 × (9.86 − 10.01) = −15.
    assert_eq!(venue.balance(TRADER), Decimal::ZERO);
}

/// The close-out requirement is each market's own fraction of its notional,
/// summed over the leg (Lighter's docs: `Σ S_i × mark_i × C_i`): at an
/// equity above that sum the leg is partially liquidated through the book,
/// even though one venue-wide close-out share of the maintenance (ETH's ⅔)
/// would have sent it to the LLP.
#[test]
fn the_close_out_level_sums_each_market_s_own_fraction() {
    let venue = Venue::new();
    venue.deposit("60");
    assert_eq!(venue.long("ETH", "10", 50), dec("100.1"));
    assert_eq!(venue.long("ALT", "100", 30), dec("10.01"));
    // Equity 60 + 10 × (96.3 − 100.1) + 100 × (10 − 10.01) = 21.
    venue.market.quote("ETH", "96.3", "0.1");
    let account = venue.sim.account(TRADER).unwrap().unwrap();
    let v = account::view(&account, &venue.market, venue.sim.rules(), "").unwrap();
    let maintenance = v.cross_maintenance_margin_used;
    assert_eq!(maintenance, dec("11.5560") + dec("20.00"), "963 × 1.2 % + 1000 × 2 %");
    let close_out = v.facts["ETH"].close_out.unwrap() + v.facts["ALT"].close_out.unwrap();
    assert_eq!(close_out, dec("7.7040") + dec("12.000"), "963 × 0.8 % + 1000 × 1.2 %");
    let equity = dec("21");
    assert!(close_out < equity && equity < maintenance * dec("2") / dec("3"));
    let out = venue.sim.check_all(&venue.market, NOW).unwrap();
    assert_eq!(out.len(), 1, "one liquidation");
    assert_eq!(venue.szi(LLP, "ETH"), None, "the LLP took nothing");
    assert_eq!(venue.szi(LLP, "ALT"), None, "the LLP took nothing");
    // One position per pass, the larger maintenance (ALT's 20) first: its
    // zero price 9.867 rounds up to 9.87 and it fills at the bid, 9.99;
    // realized −2, fee min(1 % × 999, 100 × 0.12) = 9.99.
    assert_eq!(venue.szi(TRADER, "ALT"), None, "closed through the book");
    assert_eq!(venue.szi(TRADER, "ETH"), Some(dec("10")), "one position per pass");
    assert_eq!(venue.balance(TRADER), dec("60") - dec("2") - dec("9.99"));
    // Equity 48.01 − 38 = 10.01 is still below ETH's 11.556: the next pass
    // closes it at its zero price, 96.3 × (1 − 1.2 % × 10.01 / 11.556) →
    // 95.30, filled at 96.2; the fee is the improvement, 10 × 0.90 = 9.
    venue.sim.check_all(&venue.market, NOW).unwrap();
    assert_eq!(venue.szi(TRADER, "ETH"), None);
    assert_eq!(venue.balance(TRADER), dec("48.01") - dec("39") - dec("9.00"));
    assert_eq!(venue.balance(LLP), dec("9.99") + dec("9.00"), "the LLP keeps both fees");
}

/// A zero-price limit rounds to the market's tick on the side that only
/// improves the close: a long's sell up, a short's buy down — to the listed
/// price decimals, or under the significant-figure rule when the market
/// lists none.
#[test]
fn a_zero_price_limit_never_rounds_worse_than_the_zero_price() {
    use super::validate::round_to_tick;
    let listed = crate::instrument::Registry {
        instruments: vec![fractions_market("ETH", ETH)],
        collateral_token: 0,
    };
    assert_eq!(round_to_tick(Some(&listed), "ETH", dec("95.5313"), true), dec("95.54"));
    assert_eq!(round_to_tick(Some(&listed), "ETH", dec("95.5313"), false), dec("95.53"));
    let figures = crate::instrument::Registry {
        instruments: vec![crate::instrument::Instrument {
            price_decimals: None,
            ..fractions_market("BTC", ETH)
        }],
        collateral_token: 0,
    };
    // Five significant figures at 12 345.67 leave no decimals.
    assert_eq!(round_to_tick(Some(&figures), "BTC", dec("12345.67"), true), dec("12346"));
    assert_eq!(round_to_tick(Some(&figures), "BTC", dec("12345.67"), false), dec("12345"));
    assert_eq!(round_to_tick(None, "X", dec("1.23456789"), true), dec("1.23456789"));
}

/// A market that lists its own taker and maker rates is charged them,
/// whatever the venue's schedule says (here: no fee at all).
#[test]
fn a_market_listing_its_own_rates_is_charged_them() {
    let own = crate::rules::Rates {
        taker: dec("0.0002"),
        maker: dec("0.00002"),
    };
    let market = Fixture::new(vec![crate::instrument::Instrument {
        fee_rates: Some(own),
        ..fractions_market("ETH", ETH)
    }]);
    market.quote("ETH", "100", "0.1");
    let venue = Venue {
        sim: Sim::new(super::SimState::default(), None, (1024, rules()), clock),
        market,
    };
    venue.deposit("100");
    venue.long("ETH", "10", 20);
    // 10 × 100.1 = 1001 at 2 bp.
    assert_eq!(venue.sim.user_fills(TRADER).unwrap()[0].fee, dec("0.2002"));
    let meta = venue.market.registry_for_lookup("ETH");
    let rates = super::order::perp_rates(&rules().fees, meta.as_ref(), "ETH");
    assert_eq!(rates, own);
}

/// The view is the one margin source and it margins at the mark: the initial
/// requirement is `notional / leverage` at the mark (not the entry), the
/// admission figure is exactly the served figure, and a mark fall crosses the
/// maintenance requirement although the position opened healthy.
#[test]
fn the_view_margins_at_the_mark_for_admission_and_service() {
    let venue = Venue::new();
    venue.open_long(); // 30 USDC, 10 ETH at 50x, filled 100.1, mark 100.
    let view_now = |venue: &Venue| {
        let account = venue.sim.account(TRADER).unwrap().unwrap();
        account::view(&account, &venue.market, venue.sim.rules(), "").unwrap()
    };
    let v = view_now(&venue);
    assert_eq!(account::initial_requirement(&v), dec("20"), "1000 / 50 at the mark");
    assert_eq!(v.asset_positions[0].margin_used, dec("20"));
    let admitted = venue
        .sim
        .available_for(&venue.market, TRADER, "", None)
        .unwrap()
        .unwrap();
    assert_eq!(
        admitted,
        v.perp_account_value - dec("20"),
        "admission reads the served figure"
    );
    // Mark 120: the requirement follows the mark (1200 / 50 = 24); the entry
    // 100.1 would still read 20.02.
    venue.market.quote("ETH", "120", "0.1");
    let v = view_now(&venue);
    assert_eq!(account::initial_requirement(&v), dec("24"));
    assert_eq!(v.asset_positions[0].margin_used, dec("24"));
    let admitted = venue
        .sim
        .available_for(&venue.market, TRADER, "", None)
        .unwrap()
        .unwrap();
    assert_eq!(admitted, v.perp_account_value - dec("24"));
    // Mark 98.2 crosses the maintenance requirement at the mark (equity 11 <
    // 11.784), so the waterfall acts — the mark, not the entry, decides.
    venue.market.quote("ETH", "98.2", "0.1");
    let v = view_now(&venue);
    assert!(v.perp_account_value < v.cross_maintenance_margin_used);
    assert_eq!(venue.sim.check_all(&venue.market, NOW).unwrap().len(), 1);
}

/// A venue whose ETH lists `fee` as its per-market liquidation fee.
fn venue_with_fee(fee: Option<&str>) -> Venue {
    let market = Fixture::new(vec![crate::instrument::Instrument {
        liquidation_fee: fee.map(dec),
        minimums: None,
        ..fractions_market("ETH", ETH)
    }]);
    market.quote("ETH", "100", "0.1");
    Venue {
        sim: Sim::new(super::SimState::default(), None, (1024, rules()), clock),
        market,
    }
}

/// The close's fee cap is the market's own `liquidation_fee`: MKR's 0 % pays
/// nothing and a 1 % market keeps the documented 1 % of the close (inside the
/// improvement over the zero price).
#[test]
fn a_markets_liquidation_fee_caps_the_close_fee() {
    let llp_balance = |venue: &Venue| {
        venue
            .sim
            .account(LLP)
            .unwrap()
            .map_or(Decimal::ZERO, |a| a.perp_balance(""))
    };
    // 1 %: the close's notional 981 × 1 % = 9.81, inside the 10 improvement.
    let venue = venue_with_fee(Some("0.01"));
    venue.open_long();
    venue.market.quote("ETH", "98.2", "0.1");
    venue.sim.check_all(&venue.market, NOW).unwrap();
    assert_eq!(llp_balance(&venue), dec("9.81"));
    // 0 % (MKR): the same close pays the LLP nothing.
    let venue = venue_with_fee(Some("0"));
    venue.open_long();
    venue.market.quote("ETH", "98.2", "0.1");
    venue.sim.check_all(&venue.market, NOW).unwrap();
    assert_eq!(llp_balance(&venue), Decimal::ZERO);
    assert_eq!(venue.balance(TRADER), dec("10"), "the realized loss alone");
}

/// The venue's checks at its API, evaluated by the engine: an order that may
/// rest is held to its market's minimums (0.002 ETH and 10 USD) and an
/// immediate one is not; a limit bid above `min(mark, best ask) × 1.05` or an
/// ask below `max(mark, best bid) × 0.95` is outside the fat-finger band,
/// and a market order's worst price is not judged by it. Each refusal names
/// its kind, which the venue answers in its own code.
#[test]
fn the_admission_holds_resting_minimums_and_the_fat_finger_band() {
    use super::admission::Priced;
    use crate::error::Refusal;
    use crate::instrument::Minimums;
    let mut eth = fractions_market("ETH", ETH);
    eth.minimums = Some(Minimums {
        base: dec("0.002"),
        quote: dec("10"),
    });
    let market = Fixture::new(vec![eth]);
    market.quote("ETH", "100", "0.1");
    let sim = Sim::new(super::SimState::default(), None, (1024, rules()), clock);
    let order = |is_buy, size: &str, px: &str, tif| Order {
        coin: "ETH".into(),
        is_buy,
        size: dec(size),
        limit_px: Some(dec(px)),
        tif,
        reduce_only: false,
        cloid: None,
        trigger: None,
    };
    let refusal = |o: &Order, priced| sim.admit(&market, o, priced).err().and_then(|e| e.refusal());
    assert_eq!(refusal(&order(true, "0.05", "99", Tif::Gtc), Priced::Limit), Some(Refusal::BelowMinimum), "4.95 USD may rest");
    assert_eq!(refusal(&order(true, "0.05", "99", Tif::Ioc), Priced::Limit), None, "an IOC never rests");
    assert_eq!(refusal(&order(true, "1", "105", Tif::Gtc), Priced::Limit), None, "100 × 1.05");
    assert_eq!(refusal(&order(true, "1", "105.01", Tif::Gtc), Priced::Limit), Some(Refusal::FatFinger));
    assert_eq!(refusal(&order(true, "1", "105.01", Tif::Ioc), Priced::Worst), None, "a worst price is not banded");
    assert_eq!(refusal(&order(false, "1", "95", Tif::Gtc), Priced::Limit), None, "100 × 0.95");
    assert_eq!(refusal(&order(false, "1", "94.99", Tif::Gtc), Priced::Limit), Some(Refusal::FatFinger));
}


/// Law: the funding a restart may have missed starts at the oldest time an
/// account holding a position was funded to, and names the coins held; an
/// account with no position, or no position at all, adds nothing.
#[test]
fn the_funding_gap_starts_at_the_oldest_funded_position() {
    let sim = Sim::new(super::SimState::default(), None, (1024, rules()), clock);
    assert_eq!(sim.funding_gap().unwrap(), None, "nothing held");
    let held = |funded: u64, coin: &str| {
        let mut account = super::account::Account { perps: super::account::default_perps(Decimal::ZERO, funded), ..Default::default() };
        let position = super::account::Position {
            szi: Decimal::ONE,
            entry_px: dec("100"),
            leverage: MarginMode::Cross,
            leverage_value: 10,
            margin_used: Decimal::from(10),
            isolated_margin: Decimal::ZERO,
            funding_all_time: Decimal::ZERO,
            funding_since_open: Decimal::ZERO,
            funding_since_change: Decimal::ZERO,
        };
        account.positions.insert(coin.into(), position);
        account
    };
    sim.with_state(|state| {
        state.accounts.insert(AccountId::Index(1), held(7_000, "ETH"));
        state.accounts.insert(AccountId::Index(2), held(5_000, "BTC"));
        state.accounts.insert(AccountId::Index(3), super::account::Account { perps: super::account::default_perps(Decimal::ZERO, 1_000), ..Default::default() });
        Ok(())
    })
    .unwrap();
    assert_eq!(sim.funding_gap().unwrap(), Some((5_000, vec!["BTC".to_string(), "ETH".to_string()])));
}

/// A venue whose ETH charges a synthetic taker `fee` (a fraction of the
/// fill's notional, the maker nothing), its book replaced by `bids` (px, sz)
/// and no ask.
fn venue_selling_into(bids: &[(&str, &str)], fee: &str) -> Venue {
    let market = Fixture::new(vec![crate::instrument::Instrument {
        fee_rates: Some(Rates { taker: dec(fee), maker: Decimal::ZERO }),
        ..fractions_market("ETH", ETH)
    }]);
    market.quote("ETH", "100", "0.1");
    let level = |(px, sz): &(&str, &str)| crate::book::Level { px: dec(px), sz: dec(sz), n: 1 };
    let book = crate::book::Book { coin: "ETH".into(), time: NOW, levels: [bids.iter().map(level).collect(), Vec::new()], spread: None, clocks: None };
    market.plane().put_book(book, NOW);
    Venue {
        sim: Sim::new(super::SimState::default(), None, (1024, rules()), clock),
        market,
    }
}

/// D19. Execution example: five lots offered into bids of two at 99 and one at
/// 98 fill three (2 × 99 + 1 × 98 = 296 gross) and leave two open, never
/// marked as sold at 98. A synthetic taker fee of 1/1000 is charged on the
/// executed notional only (0.296), leaving 295.704 in the divisible quote;
/// no spread charge beyond the levels walked. The gross is read from the
/// levels walked: the order's recorded fill is one at the average price
/// (296 / 3, rounded to the decimal's 28 digits), not an exact figure.
#[test]
fn five_lots_into_two_at_99_and_one_at_98_fill_three_for_296() {
    let venue = venue_selling_into(&[("99", "2"), ("98", "1")], "0.001");
    venue.deposit("1000");
    let meta = venue.market.registry_for_lookup("ETH");
    let setting = LeverageSetting { mode: MarginMode::Cross, leverage: 20 };
    venue.sim.set_leverage(TRADER, "ETH", setting, meta.as_ref()).unwrap();
    let fill = venue.sim.order(&venue.market, TRADER, &order("ETH", false, "5", None, Tif::Ioc)).unwrap();
    assert_eq!(fill.total_sz, dec("3"), "three filled, two open");
    let walked: Vec<_> = fill.consumed.iter().map(|c| (c.price, c.size)).collect();
    assert_eq!(walked, [(dec("99"), dec("2")), (dec("98"), dec("1"))], "the levels walked, best first");
    let gross: Decimal = fill.consumed.iter().map(|c| c.price * c.size).sum();
    let fee: Decimal = venue.sim.user_fills(TRADER).unwrap().iter().map(|f| f.fee).sum();
    assert_eq!((gross, fee, gross - fee), (dec("296"), dec("0.296"), dec("295.704")));
    assert_eq!(venue.szi(TRADER, "ETH"), Some(dec("-3")), "the two unfilled lots are no position");
    assert_eq!(venue.balance(TRADER), dec("1000") - fee, "the fee alone left the balance; no spread charge");
}

/// D24. Execution example: one executable lot at 100 and two sellers of one
/// lot each, in both arrival orders. The first in time takes it (one lot,
/// 100 gross); the second finds nothing and is credited nothing: on either
/// path the lots are (1, 0) and the gross cash (100, 0) in arrival order,
/// conserved, never split (0.5, 0.5). Reversing the arrival reverses who is
/// filled and changes nothing else.
#[test]
fn one_lot_at_100_fills_the_first_of_two_sellers_in_either_arrival_order() {
    for (first, second) in [(TRADER, OTHER), (OTHER, TRADER)] {
        let venue = venue_selling_into(&[("100", "1")], "0");
        venue.fund(first, "1000");
        venue.fund(second, "1000");
        let sell = order("ETH", false, "1", None, Tif::Ioc);
        let filled = venue.sim.order(&venue.market, first, &sell).unwrap();
        assert_eq!((filled.total_sz, filled.avg_px), (dec("1"), dec("100")));
        assert!(venue.sim.order(&venue.market, second, &sell).is_err(), "the lot is gone");
        let lots = |who| venue.szi(who, "ETH").map_or(Decimal::ZERO, |szi: Decimal| szi.abs());
        let gross = |who| venue.sim.user_fills(who).unwrap_or_default().iter().map(|f| f.px * f.sz).sum::<Decimal>();
        assert_eq!((lots(first), lots(second)), (dec("1"), dec("0")), "(1, 0) lots in arrival order");
        assert_eq!((gross(first), gross(second)), (dec("100"), dec("0")), "(100, 0) gross: never an unfilled seller's");
        assert_eq!(lots(first) + lots(second), dec("1"), "one lot was there to take");
        assert_eq!((venue.balance(first), venue.balance(second)), (dec("1000"), dec("1000")), "no cash moved but the fill's");
    }
}
