//! The same engine under a Lighter-shaped [`Rules`] instance: flat margin
//! fractions with a close-out level, the initial-margin transfer floor, a
//! ladder that cancels the account's orders and closes at the zero price
//! below maintenance and hands the leg to the LLP below close-out, and no
//! fees on trades (the zero price's own law is the market core's,
//! `diorama_market::margin`). The figures are Lighter's documented ones (BTC/ETH: 2 %,
//! 1.2 %, 0.8 %; docs.lighter.xyz, Liquidations & LLP); the adapter that
//! would serve them does not exist yet — these tests pin that the engine
//! needs no Hyperliquid value to run them.
use super::account::LeverageSetting;
use super::order::{Order, Tif};
use super::rules::{
    Action, BookClose, ClosePrice, DeployerScale, FeeSchedule, Fractions, Idle, Ladder, Level,
    MarginSchedule, Rates, Rules, Rung, Share, TransferRule,
};
use super::{meta_of, Sim};
use crate::feed::MarketFeed;
use crate::wire::{L2Book, Level as BookLevel, LeverageType};
use diorama_market::id::AccountId;
use rust_decimal::Decimal;

fn dec(text: &str) -> Decimal {
    text.parse().unwrap()
}

/// The insurance fund's account and a trader's: Lighter keys its accounts by
/// index, and so do these (any index: the rules name the LLP's).
const LLP: AccountId = AccountId::Index(1);
const TRADER: AccountId = AccountId::Index(281_474_976_710_655);

/// A Lighter-shaped venue: the liquidation fee is a flat rate here (Lighter
/// takes up to 1 % of the improvement over the zero price; not modelled).
fn lighter() -> Rules {
    let zero = Rates {
        taker: Decimal::ZERO,
        maker: Decimal::ZERO,
    };
    Rules {
        margin: MarginSchedule::Fractions(Fractions {
            initial: dec("0.02"),
            maintenance: dec("0.012"),
            close_out: dec("0.008"),
        }),
        transfer: TransferRule::Initial,
        ladder: Ladder {
            rungs: vec![
                Rung {
                    below: Level::CloseOut,
                    action: Action::Backstop { vault: LLP },
                    idle: Idle::Escalate,
                },
                Rung {
                    below: Level::Zero,
                    action: Action::Adl,
                    idle: Idle::Defer,
                },
                Rung {
                    below: Level::Maintenance(Share::WHOLE),
                    action: Action::CancelAll,
                    idle: Idle::Escalate,
                },
                Rung {
                    below: Level::Maintenance(Share::WHOLE),
                    action: Action::BookClose(BookClose {
                        price: ClosePrice::ZeroPrice,
                        partial: None,
                        fee: dec("0.001"),
                    }),
                    idle: Idle::Defer,
                },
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

/// One market, `ETH` at 50x, quoted 0.1 either side of the mark.
struct Venue {
    sim: Sim,
    feed: MarketFeed,
}

impl Venue {
    fn new() -> Self {
        let feed = MarketFeed::memory(Vec::new());
        feed.put_meta(meta_of(&[("ETH", 50)]), crate::now_ms());
        feed.put_oi_caps(Vec::new());
        let venue = Self {
            sim: crate::sim::memory_with(lighter()),
            feed,
        };
        venue.mark("100");
        venue
    }

    fn mark(&self, px: &str) {
        let now = crate::now_ms();
        self.feed
            .put_ctx("ETH".into(), crate::wire::test_ctx(px, px), now);
        let px = dec(px);
        let level = |px: Decimal| BookLevel {
            px,
            sz: dec("1000000"),
            n: 1,
        };
        self.feed.put_book(
            L2Book {
                coin: "ETH".into(),
                time: now,
                levels: [vec![level(px - dec("0.1"))], vec![level(px + dec("0.1"))]],
                spread: None,
            },
            now,
        );
    }

    /// 30 USDC, then a 10 ETH long at 50x (entry 100.1: the ask).
    fn open_long(&self) {
        self.sim
            .with_account(TRADER, |a| {
                a.credit_perp("", dec("30"), "test deal")?;
                Ok(())
            })
            .unwrap();
        let setting = LeverageSetting {
            mode: LeverageType::Cross,
            leverage: 50,
        };
        let meta = self.feed.registry_for_lookup("ETH");
        self.sim
            .set_leverage(TRADER, "ETH", setting, meta.as_ref())
            .unwrap();
        let fill = self
            .sim
            .order(&self.feed, TRADER, &order(true, "10", None, Tif::Ioc))
            .unwrap();
        assert_eq!(fill.avg_px, dec("100.1"));
    }

    fn balance(&self, who: AccountId) -> Decimal {
        self.sim.account(who).unwrap().unwrap().perp_balance("")
    }

    fn szi(&self, who: AccountId) -> Option<Decimal> {
        let account = self.sim.account(who).unwrap()?;
        account.positions.get("ETH").map(|p| p.szi)
    }
}

fn order(is_buy: bool, size: &str, limit_px: Option<&str>, tif: Tif) -> Order {
    Order {
        coin: "ETH".into(),
        is_buy,
        size: dec(size),
        limit_px: limit_px.map(dec),
        tif,
        reduce_only: false,
        cloid: None,
        trigger: None,
    }
}

/// A flat schedule margins the served view: maintenance is the fraction of
/// notional, the row's max leverage is what the initial fraction allows, and
/// the transfer floor is the initial margin alone (Hyperliquid's would keep
/// 10 % of the notional, here 100, and serve nothing withdrawable).
#[test]
fn a_flat_schedule_margins_the_served_view() {
    let venue = Venue::new();
    venue.open_long();
    let account = venue.sim.account(TRADER).unwrap().unwrap();
    let served = crate::render::clearinghouse(&account, &venue.feed, venue.sim.rules(), "", 1).unwrap();
    assert_eq!(
        served.cross_maintenance_margin_used,
        dec("12.000"),
        "1000 × 1.2 %"
    );
    assert_eq!(served.asset_positions[0].position.max_leverage, 50);
    // Equity 30 − 10 × 0.1 = 29, initial 1001 / 50 = 20.02.
    assert_eq!(served.withdrawable, dec("8.98"));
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
        .place(
            &venue.feed,
            TRADER,
            &order(true, "0.3", Some("50"), Tif::Gtc),
        )
        .unwrap();
    assert!(resting.resting.is_some(), "the bid rests");
    // Mark 98.2: equity 30 − 19 = 11 < maintenance 11.784, above close-out 7.856.
    venue.mark("98.2");
    let out = venue.sim.check_all(&venue.feed, crate::now_ms()).unwrap();
    assert_eq!(out.len(), 1, "one liquidation");
    assert!(
        venue.sim.resting_orders(Some(TRADER)).unwrap().is_empty(),
        "the account's orders were canceled first"
    );
    assert_eq!(venue.szi(TRADER), None, "the position closed whole");
    // Zero price 98.2 − 11.784 × 11 / (10 × 11.784) = 97.1; the bid is 98.1.
    // Realized 10 × (98.1 − 100.1) = −20, fee 981 × 0.1 % = 0.981.
    assert_eq!(venue.balance(TRADER), dec("30") - dec("20") - dec("0.981"));
    assert_eq!(venue.szi(LLP), None, "the LLP took nothing");
}

/// Below close-out the LLP takes the leg over: its position and its margin.
#[test]
fn below_close_out_the_llp_takes_the_leg() {
    let venue = Venue::new();
    venue.open_long();
    // Mark 97.5: equity 30 − 26 = 4 < close-out 7.8.
    venue.mark("97.5");
    let out = venue.sim.check_all(&venue.feed, crate::now_ms()).unwrap();
    assert_eq!(out.len(), 1, "one liquidation");
    assert_eq!(venue.szi(TRADER), None);
    assert_eq!(
        venue.balance(TRADER),
        Decimal::ZERO,
        "the margin went with it"
    );
    assert_eq!(
        venue.szi(LLP),
        Some(dec("10")),
        "the LLP holds the same side"
    );
    assert_eq!(venue.balance(LLP), dec("30"));
}
