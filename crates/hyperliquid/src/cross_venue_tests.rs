//! Both venues on one market core: Hyperliquid's and Lighter's engines are
//! the one core's `Sim`, each under its own `Rules` (each venue runs in its
//! own pod; this law runs them side by side). One trader holds the same
//! concept on both (the engine's `Account`, named by `AccountId`: an EVM
//! address on Hyperliquid, the index its L1 address owns on Lighter), opens
//! the same position through each venue's own door (the engine's lane for
//! Hyperliquid, `sendTx` for Lighter), and one scenario price - held on each
//! venue, as a scenario's fan-out does - moves both. What differs is only
//! data: the margin schedule, the fees, the admission.
use crate::feed::MarketFeed;
use crate::sim::{Deal, DealClass, HyperliquidSim as _};
use alloy_primitives::Address;
use diorama_lighter::listing::Listing;
use diorama_lighter::market::LighterMarket;
use diorama_lighter::venue::{Settings, Venue};
use diorama_market::book::{Book, Level};
use diorama_market::engine::account::{self, Account};
use diorama_market::engine::order::{Order, Tif};
use diorama_market::engine::Sim;
use diorama_market::hold::Hold;
use diorama_market::id::AccountId;
use diorama_market::market::Market;
use diorama_market::plane::Quote;
use rust_decimal::Decimal;
use serde_json::json;
use std::sync::Arc;

/// Lighter's ETH market as `orderBookDetails` lists it (5 % default and 2 %
/// least initial, 1.2 % maintenance, 0.8 % close-out; two price and four
/// size decimals; no fees).
const LIGHTER_ETH: &str = r#"{"code":200,"order_book_details":[{"symbol":"ETH","market_id":0,"market_type":"perp","base_asset_id":0,"quote_asset_id":0,"status":"active","taker_fee":"0.0000","is_taker_fee_enabled":true,"maker_fee":"0.0000","is_maker_fee_enabled":true,"liquidation_fee":"1.0000","min_base_amount":"0.0020","min_quote_amount":"10.000000","order_quote_limit":"281474976.710655","supported_size_decimals":4,"supported_price_decimals":2,"supported_quote_decimals":6,"size_decimals":4,"price_decimals":2,"quote_multiplier":1,"default_initial_margin_fraction":500,"min_initial_margin_fraction":200,"maintenance_margin_fraction":120,"closeout_margin_fraction":80,"mark_price":"100.00","index_price":"100.00","last_trade_price":100.0,"open_interest":1.0,"market_config":{"market_margin_mode":0,"insurance_fund_account_index":281474976710655,"liquidation_mode":0,"force_reduce_only":false,"trading_hours":"","hidden":false,"rfq_enabled":true},"funding_premium_multiplier":100,"funding_clamp_small":"0.0500","funding_clamp_big":"4.0000","base_interest_rate":"0.0100"}],"spot_order_book_details":[]}"#;

/// The trader's L1 address: its Hyperliquid account, and the owner of its
/// Lighter account.
const TRADER: Address = Address::repeat_byte(0x7a);
/// A compressed secp256k1 point to register as the trader's API key (the
/// curve's generator: this law runs unverified and signs nothing).
const GENERATOR: [u8; 33] = alloy_primitives::hex!("0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798");
/// The Lighter account the trader's deposit creates.
const LIGHTER_INDEX: u64 = 700;

fn dec(text: &str) -> Decimal {
    text.parse().expect("a decimal literal")
}

/// The book 0.1 either side of `px`, deep, stamped now.
fn book(px: Decimal) -> Book {
    let level = |px| Level {
        px,
        sz: Decimal::from(1_000_000),
        n: 1,
    };
    let tenth = dec("0.1");
    Book {
        coin: "ETH".into(),
        time: crate::now_ms(),
        levels: [vec![level(px - tenth)], vec![level(px + tenth)]],
        spread: None,
        clocks: None,
    }
}

/// Hyperliquid's ETH at 100 (25x max leverage: a 2 % maintenance rate), the
/// trader dealt 1000 USDC.
fn hyperliquid() -> (Arc<MarketFeed>, Sim) {
    let feed = MarketFeed::memory(vec!["ETH".to_string()]);
    let now = crate::now_ms();
    feed.put_meta(crate::sim::meta_with("ETH", 25), now);
    feed.put_ctx("ETH".into(), crate::wire::test_ctx("100", "100"), now);
    feed.plane().put_book(book(Decimal::ONE_HUNDRED), now);
    feed.put_oi_caps(Vec::new());
    let sim = crate::sim::memory();
    let deal = Deal {
        address: TRADER,
        class: DealClass::Perp,
        coin: None,
        dex: None,
        amount: dec("1000"),
    };
    sim.deal(&feed, &deal).expect("the deal lands");
    (Arc::new(feed), sim)
}

/// Lighter's ETH at 100, the trader's 1000 USDC deposited (creating its
/// account) and its API key registered.
fn lighter() -> Arc<Venue> {
    let market = Arc::new(LighterMarket::memory(vec!["ETH".to_string()]));
    let listing = Listing::parse(&serde_json::from_str(LIGHTER_ETH).unwrap()).unwrap();
    market.put_listing(listing);
    let now = crate::now_ms();
    let px = Decimal::ONE_HUNDRED;
    let quote = Quote {
        mark: px,
        oracle: px,
        funding: Decimal::ZERO,
    };
    market.plane().put_quote("ETH", quote, now);
    market.plane().put_book(book(px), now);
    let settings = Settings {
        llp: 1,
        withdrawal_delay_ms: 60_000,
        terminal_orders: 1024,
        // The keyless shape: this law is about the two venues' rules.
        signatures: diorama_lighter::venue::Signatures::unverified(),
        // The tracked unit's limits: the ones a deployment enforces.
        served: {
            let unit = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/units/lighter/unit.toml");
            let (cfg, _) = diorama_config::Unit::inspect(&unit).unwrap();
            diorama_lighter::follow::limits(&cfg.venue.unwrap().adapter(&cfg.unit.name).unwrap())
        },
    };
    let venue = Arc::new(Venue::memory(market, settings).unwrap());
    venue
        .deposit("log:0", (LIGHTER_INDEX, TRADER), 1_000_000_000)
        .expect("the deposit lands");
    let key = json!({
        "AccountIndex": LIGHTER_INDEX, "ApiKeyIndex": 3, "PubKey": GENERATOR.to_vec(),
        "ExpiredAt": 0, "Nonce": 0, "Sig": "", "L1Sig": ""
    });
    venue.send_tx(54, &key.to_string()).expect("the key registers");
    venue
}

/// The trader's account and its one position's view on one venue.
fn position(sim: &Sim, market: &dyn Market, who: AccountId) -> (Account, account::AccountView) {
    let account = sim.account(who).unwrap().expect("the trader is simulated");
    let view = account::view(&account, market, sim.rules(), "").unwrap();
    (account, view)
}

/// A market buy of 1 ETH on each venue, through each venue's own door:
/// Hyperliquid's lane, and Lighter's `sendTx` (a market order, its worst
/// price 101.00).
fn buy_one_on_each(feed: &MarketFeed, hl: &Sim, lighter: &Venue) {
    let buy = Order {
        coin: "ETH".into(),
        is_buy: true,
        size: Decimal::ONE,
        limit_px: None,
        tif: Tif::Ioc,
        reduce_only: false,
        cloid: None,
        trigger: None,
    };
    hl.order(feed, TRADER, &buy).expect("Hyperliquid fills the buy");
    let create = json!({
        "AccountIndex": LIGHTER_INDEX, "ApiKeyIndex": 3, "MarketIndex": 0, "ClientOrderIndex": 1,
        "BaseAmount": 10_000, "Price": 10_100, "IsAsk": 0, "Type": 1, "TimeInForce": 0,
        "ReduceOnly": 0, "ExpiredAt": 0, "Nonce": 1, "Sig": ""
    });
    lighter.send_tx(14, &create.to_string()).expect("Lighter executes the order");
}

/// One trader buys 1 ETH on each venue, through each venue's own door, and
/// holds the same concept on both: a +1 ETH position at its venue's ask
/// (100.1). One asset-wide hold at 80 on each venue moves ETH there on
/// both; each then margins the same position by its own
/// rule (Hyperliquid's tier: 80 × 1 / (2 × 25) = 1.6; Lighter's fraction:
/// 80 × 1.2 % = 0.96), and each charged its own fee (Hyperliquid's 4.5 bp
/// taker, Lighter's zero).
#[test]
fn one_trader_on_both_venues_under_one_price() {
    let (feed, hl) = hyperliquid();
    let lighter = lighter();
    buy_one_on_each(&feed, &hl, &lighter);

    let hl_who = AccountId::from(TRADER);
    let lighter_who = AccountId::Index(LIGHTER_INDEX);
    assert_eq!(
        lighter.read_state(|s| s.accounts[&LIGHTER_INDEX].l1_address),
        TRADER,
        "the Lighter account is the trader's"
    );
    for (venue, (account, _)) in [
        ("hyperliquid", position(&hl, &*feed, hl_who)),
        ("lighter", position(&lighter.sim, &*lighter.market, lighter_who)),
    ] {
        let p = &account.positions["ETH"];
        assert_eq!((p.szi, p.entry_px), (Decimal::ONE, dec("100.1")), "{venue}: +1 ETH at the ask");
    }

    let hold = Hold::owned("cross-venue test", crate::now_ms());
    feed.hold_moved("ETH", Decimal::from(80), hold.clone()).unwrap();
    lighter.market.hold_moved("ETH", Decimal::from(80), hold).unwrap();
    assert_eq!(feed.mark("ETH"), Some(Decimal::from(80)));
    assert_eq!(lighter.market.mark("ETH"), Some(Decimal::from(80)));

    let (hl_account, hl_view) = position(&hl, &*feed, hl_who);
    let (lighter_account, lighter_view) = position(&lighter.sim, &*lighter.market, lighter_who);
    for (venue, view) in [("hyperliquid", &hl_view), ("lighter", &lighter_view)] {
        let p = &view.asset_positions[0];
        assert_eq!(p.unrealized_pnl, dec("-20.1"), "{venue}: 80 − 100.1");
        assert_eq!(p.position_value, Decimal::from(80), "{venue}");
    }
    assert_eq!(hl_view.cross_maintenance_margin_used, dec("1.6"), "Hyperliquid's tier");
    assert_eq!(lighter_view.cross_maintenance_margin_used, dec("0.96"), "Lighter's fraction");
    assert_eq!(
        hl_account.perp_balance(""),
        dec("1000") - dec("100.1") * hl.rules().fees.perp.taker,
        "Hyperliquid charged its taker fee"
    );
    assert_eq!(lighter_account.perp_balance(""), dec("1000"), "Lighter's ETH charges none");
}
