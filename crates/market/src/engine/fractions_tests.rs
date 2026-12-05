//! The engine under a venue that margins each market by its own fractions
//! (Lighter's shape): a close-out level per leg, the initial-margin transfer
//! floor, a ladder that cancels the account's orders and closes at the zero
//! price below maintenance and hands the leg to the backstop vault below
//! close-out. The figures are Lighter's documented ones (BTC/ETH: 2 %,
//! 1.2 %, 0.8 %; docs.lighter.xyz, Liquidations & LLP); none of them is a
//! Hyperliquid value.
use super::account::{self, LeverageSetting};
use super::fixture::{clock, dec, fractions_market, Fixture, NOW};
use super::order::{Order, Tif};
use super::Sim;
use crate::id::AccountId;
use crate::market::Market;
use crate::mode::MarginMode;
use crate::rules::{
    Action, BookClose, ClosePrice, DeployerScale, FeeSchedule, Idle, Ladder, Level, MarginSchedule,
    Rates, Rules, Rung, Share, TransferRule,
};
use rust_decimal::Decimal;

/// The insurance fund's account and a trader's, keyed by index.
const LLP: AccountId = AccountId::Index(1);
const TRADER: AccountId = AccountId::Index(281_474_976_710_655);

/// ETH's fractions: 5 % default, 2 % least initial, 1.2 %, 0.8 %.
const ETH: [&str; 4] = ["0.05", "0.02", "0.012", "0.008"];
/// A thinner market's: 10 %, 3.33 %, 2 %, 1.2 %.
const ALT: [&str; 4] = ["0.10", "0.0333", "0.02", "0.012"];

/// The rules (the liquidation fee is a flat rate on the close's notional).
fn rules() -> Rules {
    let zero = Rates {
        taker: Decimal::ZERO,
        maker: Decimal::ZERO,
    };
    let rung = |below, action, idle| Rung {
        below,
        action,
        idle,
    };
    let close = BookClose {
        price: ClosePrice::ZeroPrice,
        partial: None,
        fee: dec("0.001"),
    };
    Rules {
        margin: MarginSchedule::Fractions,
        transfer: TransferRule::Initial,
        ladder: Ladder {
            rungs: vec![
                rung(Level::CloseOut, Action::Backstop { vault: LLP }, Idle::Escalate),
                rung(Level::Zero, Action::Adl, Idle::Defer),
                rung(Level::Maintenance(Share::WHOLE), Action::CancelAll, Idle::Escalate),
                rung(Level::Maintenance(Share::WHOLE), Action::BookClose(close), Idle::Defer),
            ],
            retry_after_ms: 30_000,
        },
        fees: FeeSchedule {
            perp: zero,
            spot: zero,
            deployer: DeployerScale::Flat,
            builder_cap: 0,
        },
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
        self.sim
            .with_account(TRADER, |a| {
                a.credit_perp("", dec(amount), "test deal")?;
                Ok(())
            })
            .unwrap();
    }

    /// A long of `size` at `leverage`, cross, filled at the ask.
    fn long(&self, coin: &str, size: &str, leverage: u32) -> Decimal {
        let setting = LeverageSetting {
            mode: MarginMode::Cross,
            leverage,
        };
        let meta = self.market.registry_for_lookup(coin);
        self.sim
            .set_leverage(TRADER, coin, setting, meta.as_ref())
            .unwrap();
        let fill = self
            .sim
            .order(&self.market, TRADER, &order(coin, true, size, None, Tif::Ioc))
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
    // Equity 30 − 10 × 0.1 = 29, initial 1001 / 50 = 20.02.
    assert_eq!(v.withdrawable, dec("8.98"));
}

/// Below maintenance and above close-out the ladder cancels the account's
/// orders, then closes the position by an IOC at its zero price — the book's
/// bid is better, so it fills there — and charges the close's fee.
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
    // Realized 10 × (98.1 − 100.1) = −20, fee 981 × 0.1 % = 0.981.
    assert_eq!(venue.balance(TRADER), dec("30") - dec("20") - dec("0.981"));
    assert_eq!(venue.szi(LLP, "ETH"), None, "the LLP took nothing");
}

/// Below close-out the LLP takes the leg over: its position and its margin.
#[test]
fn below_close_out_the_llp_takes_the_leg() {
    let venue = Venue::new();
    venue.open_long();
    // Mark 97.5: equity 30 − 26 = 4 < close-out 7.8.
    venue.market.quote("ETH", "97.5", "0.1");
    let out = venue.sim.check_all(&venue.market, NOW).unwrap();
    assert_eq!(out.len(), 1, "one liquidation");
    assert_eq!(venue.szi(TRADER, "ETH"), None);
    assert_eq!(venue.balance(TRADER), Decimal::ZERO, "the margin went with it");
    assert_eq!(venue.szi(LLP, "ETH"), Some(dec("10")), "the LLP holds the same side");
    assert_eq!(venue.balance(LLP), dec("30"));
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
    assert_eq!(venue.szi(TRADER, "ETH"), None, "closed through the book");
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
