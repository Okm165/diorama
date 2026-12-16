//! Lighter's listing: `GET /api/v1/orderBookDetails`
//! (<https://docs.lighter.xyz/api/orders/orderbookdetails>) read as the
//! market core's instruments. Each perp market's document is kept verbatim
//! (the served `orderBookDetails` is the source's own document, its prices
//! the plane's), and the fields the engine reads are typed beside it.
//!
//! Units, as the live document carries them (measured 2026-12-05, ETH):
//! the four margin fractions are integers in 1/10 000 (`200` = 2 %); the
//! fees, the liquidation fee, the funding clamps and the interest rate are
//! decimal text in percent (`"1.0000"` = 1 %); the premium multiplier is in
//! hundredths (`100` = 1).
use crate::error::{Error, Result};
use diorama_market::instrument::{Fractions, Instrument, Isolation, Minimums, Registry};
use diorama_market::rules::Rates;
use rust_decimal::Decimal;
use serde::Deserialize;

/// The token every Lighter perp margins against: USDC, asset index 3
/// (`USDC_ASSET_INDEX`, lighter-contracts `Config.sol`).
pub const USDC: u32 = 3;
/// The decimals a USDC amount is held in on the exchange (`OneUSDC =
/// 1000000`, lighter-go `txtypes/constants.go`).
pub const USDC_DECIMALS: u32 = 6;

/// One perp market's fields the engine reads.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct MarketDetail {
    pub symbol: String,
    pub market_id: u16,
    pub market_type: String,
    pub status: String,
    pub taker_fee: Decimal,
    pub maker_fee: Decimal,
    pub liquidation_fee: Decimal,
    pub min_base_amount: Decimal,
    pub min_quote_amount: Decimal,
    pub size_decimals: u8,
    pub price_decimals: u8,
    pub mark_price: Decimal,
    pub index_price: Decimal,
    #[serde(flatten)]
    pub margin: MarginFractions,
}

/// A market's margin fractions, in 1/10 000.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub struct MarginFractions {
    pub default_initial_margin_fraction: u16,
    pub min_initial_margin_fraction: u16,
    pub maintenance_margin_fraction: u16,
    pub closeout_margin_fraction: u16,
}

/// One listed perp market: its typed fields and its document as served.
#[derive(Debug, Clone, PartialEq)]
pub struct Listed {
    pub detail: MarketDetail,
    pub document: serde_json::Value,
}

/// The perp markets the source lists.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Listing {
    pub markets: Vec<Listed>,
}

/// The source's `orderBookDetails` response (its perp list; the spot list
/// is not read).
#[derive(Deserialize)]
struct Details {
    order_book_details: Vec<serde_json::Value>,
}

impl Listing {
    /// Read an `orderBookDetails` response: every perp market whose fields
    /// parse. A market that does not parse is named in the log and left out
    /// (it is not tradable here), never guessed.
    pub fn parse(body: &serde_json::Value) -> Result<Self> {
        let details = Details::deserialize(body).map_err(|source| Error::Decode {
            what: "orderBookDetails",
            source,
        })?;
        let mut markets = Vec::new();
        for document in details.order_book_details {
            match MarketDetail::deserialize(&document) {
                Ok(detail) if detail.market_type == "perp" => markets.push(Listed { detail, document }),
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "lighter listing: a market's fields did not parse; left out"),
            }
        }
        Ok(Self { markets })
    }

    /// The market named `symbol`.
    #[must_use]
    pub fn by_symbol(&self, symbol: &str) -> Option<&Listed> {
        self.markets.iter().find(|m| m.detail.symbol == symbol)
    }

    /// The market with id `market_id`.
    #[must_use]
    pub fn by_id(&self, market_id: u16) -> Option<&Listed> {
        self.markets.iter().find(|m| m.detail.market_id == market_id)
    }

    /// The registry of every listed perp: the venue mirrors every market
    /// Lighter lists, as Hyperliquid's mirrors every coin of every dex (a
    /// market whose status is not `active` reads as delisted).
    #[must_use]
    pub fn registry(&self) -> Registry {
        Registry {
            instruments: self.markets.iter().filter_map(|m| instrument(&m.detail)).collect(),
            collateral_token: USDC,
        }
    }
}

impl MarketDetail {
    /// The scale of the market's integer prices (`10^price_decimals`).
    #[must_use]
    pub fn price_scale(&self) -> Decimal {
        Decimal::from(10u64.pow(u32::from(self.price_decimals)))
    }

    /// The scale of the market's integer sizes (`10^size_decimals`).
    #[must_use]
    pub fn size_scale(&self) -> Decimal {
        Decimal::from(10u64.pow(u32::from(self.size_decimals)))
    }

    /// A transaction's integer price as the market's price: exactly
    /// `price_decimals` decimals (`Decimal::new`, never a division, whose
    /// result keeps whatever scale the operands' bits leave: 469927 / 10 came
    /// out 46992.70, which the tick check read as two decimals).
    #[must_use]
    pub fn price_of(&self, price: u32) -> Decimal {
        Decimal::new(i64::from(price), u32::from(self.price_decimals))
    }

    /// A transaction's integer size as the market's size: exactly
    /// `size_decimals` decimals.
    #[must_use]
    pub fn size_of(&self, base_amount: i64) -> Decimal {
        Decimal::new(base_amount, u32::from(self.size_decimals))
    }
}

/// A percent figure as a fraction.
fn percent(value: Decimal) -> Decimal {
    value / Decimal::ONE_HUNDRED
}

/// A fraction in 1/10 000.
fn ten_thousandths(value: u16) -> Decimal {
    Decimal::new(i64::from(value), 4)
}

/// One market as the engine's instrument (`None`: fractions the engine
/// cannot margin by, named in the log).
fn instrument(detail: &MarketDetail) -> Option<Instrument> {
    let m = detail.margin;
    let fractions = Fractions {
        default_initial: ten_thousandths(m.default_initial_margin_fraction),
        initial: ten_thousandths(m.min_initial_margin_fraction),
        maintenance: ten_thousandths(m.maintenance_margin_fraction),
        close_out: ten_thousandths(m.closeout_margin_fraction),
    };
    let tier = match fractions.tier(&detail.symbol) {
        Ok(tier) => tier,
        Err(e) => {
            // Named once by the market when it is newly left out
            // (`LighterMarket::put_listing`); every pass reads it again.
            tracing::debug!(market = %detail.symbol, error = %e, "lighter listing: unusable margin fractions; left out");
            return None;
        }
    };
    Some(Instrument {
        name: detail.symbol.clone(),
        sz_decimals: detail.size_decimals,
        price_decimals: Some(detail.price_decimals),
        max_leverage: tier.max_leverage,
        margin_table: None,
        fractions: Some(fractions),
        isolation: Isolation::Any,
        delisted: detail.status != "active",
        deployer_scale: None,
        growth_mode: false,
        fee_rates: Some(Rates {
            taker: percent(detail.taker_fee),
            maker: percent(detail.maker_fee),
        }),
        // The close's fee cap: each market's own `liquidation_fee` (MKR 0 %).
        liquidation_fee: Some(percent(detail.liquidation_fee)),
        minimums: Some(Minimums {
            base: detail.min_base_amount,
            quote: detail.min_quote_amount,
        }),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Law: the venue unit keeps the books of the owner's 30 crypto perps
    /// (2026-12-11: by rank, XTEN out, CRV in) and the deployment's 25
    /// mirror HIP-3 perps, each as Lighter lists it: in the recorded
    /// listings (`fixtures/order-book-details.json` for the 30,
    /// `fixtures/mirror-order-book-details.json` for the 25, the venue's own
    /// documents) under the id the listing names, with the lot (size
    /// decimals), tick (price decimals), minimums and maintenance fraction
    /// the markets lane read from the same API.
    #[test]
    fn every_followed_market_is_listed_as_lighter_lists_it() {
        let recorded: serde_json::Value = serde_json::from_str(include_str!("../fixtures/order-book-details.json")).unwrap();
        let mirror: serde_json::Value = serde_json::from_str(include_str!("../fixtures/mirror-order-book-details.json")).unwrap();
        let combined = serde_json::json!({
            "code": 200,
            "order_book_details": recorded["order_book_details"].as_array().unwrap().iter()
                .chain(mirror["order_book_details"].as_array().unwrap())
                .cloned().collect::<Vec<_>>(),
            "spot_order_book_details": [],
        });
        let listing = Listing::parse(&combined).unwrap();
        let unit: toml::Value = toml::from_str(include_str!("../../../config/units/lighter/unit.toml")).unwrap();
        let followed: Vec<&str> = unit["venue"]["source"]["markets"].as_array().unwrap().iter().map(|m| m.as_str().unwrap()).collect();
        let listed = [
            ("BTC", 1), ("ETH", 0), ("LIT", 120), ("HYPE", 24), ("ZEC", 90), ("SOL", 2), ("NEAR", 10),
            ("AAVE", 27), ("BNB", 25), ("XRP", 7), ("XMR", 77), ("VVV", 69), ("ENA", 29), ("PUMP", 45),
            ("PAXG", 48), ("ZRO", 60), ("ADA", 39), ("WLD", 6), ("LINK", 8), ("GRAM", 12), ("STRK", 104),
            ("GRASS", 52), ("DOGE", 3), ("AVAX", 9), ("WLFI", 72), ("UNI", 30), ("LDO", 46), ("SUI", 16),
            ("MON", 91), ("CRV", 36),
            ("US100", 181), ("TSLA", 112), ("NVDA", 110), ("XAU", 92), ("INTC", 137), ("META", 117),
            ("AAPL", 113), ("MSFT", 115), ("GOOGL", 116), ("AMZN", 114), ("MU", 164), ("SNDK", 11649),
            ("CRCL", 121), ("SKHYNIXUSD", 161), ("XAG", 93), ("WTI", 145), ("BRENTOIL", 159),
            ("US500", 180), ("DRAM", 195), ("SPCX", 194), ("SKHY", 216), ("ANT", 10902), ("OPENAI", 192),
            ("NBIS", 189), ("EWY", 166),
        ];
        assert_eq!(followed, listed.map(|(symbol, _)| symbol), "the owner's 30 and the 25 mirror perps, in order");
        assert_eq!(followed.len(), 55, "30 crypto + 25 HIP-3 mirror perps");
        for (symbol, id) in listed {
            assert_eq!(listing.by_symbol(symbol).map(|m| m.detail.market_id), Some(id), "{symbol}");
        }
        let table = [
            ("SOL", 2, 3, 3, "0.055", 240),
            ("HYPE", 24, 2, 4, "0.07", 300),
            ("ZEC", 90, 3, 3, "0.004", 300),
            ("XRP", 7, 0, 6, "4", 300),
            ("DOGE", 3, 0, 6, "65", 399),
            ("US100", 181, 6, 0, "0.000200", 200),
            ("XAU", 92, 4, 2, "0.0015", 240),
            ("OPENAI", 192, 4, 2, "0.0035", 1000),
            ("NBIS", 189, 4, 2, "0.0250", 600),
            ("EWY", 166, 4, 2, "0.0300", 300),
        ];
        for (symbol, id, lot, tick, min_base, maintenance) in table {
            let d = &listing.by_symbol(symbol).unwrap_or_else(|| panic!("{symbol} is not listed")).detail;
            assert_eq!((d.market_id, d.size_decimals, d.price_decimals), (id, lot, tick), "{symbol}");
            assert_eq!((d.min_base_amount.to_string(), d.min_quote_amount.normalize().to_string()), (min_base.to_string(), "10".to_string()), "{symbol}");
            assert_eq!(d.margin.maintenance_margin_fraction, maintenance, "{symbol}");
        }
        for symbol in followed {
            assert!(listing.by_symbol(symbol).is_some(), "{symbol}");
        }
    }

    /// The live ETH market's document (2026-12-05, trimmed of its chart).
    pub(crate) const ETH: &str = r#"{"symbol":"ETH","market_id":0,"market_type":"perp","base_asset_id":0,"quote_asset_id":0,"status":"active","taker_fee":"0.0000","is_taker_fee_enabled":true,"maker_fee":"0.0000","is_maker_fee_enabled":true,"liquidation_fee":"1.0000","min_base_amount":"0.0020","min_quote_amount":"10.000000","order_quote_limit":"281474976.710655","supported_size_decimals":4,"supported_price_decimals":2,"supported_quote_decimals":6,"size_decimals":4,"price_decimals":2,"quote_multiplier":1,"default_initial_margin_fraction":500,"min_initial_margin_fraction":200,"maintenance_margin_fraction":120,"closeout_margin_fraction":80,"mark_price":"1396.93","index_price":"1397.57","last_trade_price":1396.47,"open_interest":38133.3598,"market_config":{"market_margin_mode":0,"insurance_fund_account_index":281474976710655,"liquidation_mode":0,"force_reduce_only":false,"trading_hours":"","hidden":false,"rfq_enabled":true},"funding_premium_multiplier":100,"funding_clamp_small":"0.0500","funding_clamp_big":"4.0000","base_interest_rate":"0.0100"}"#;

    pub(crate) fn listing() -> Listing {
        let body = format!(r#"{{"code":200,"order_book_details":[{ETH}],"spot_order_book_details":[]}}"#);
        Listing::parse(&serde_json::from_str(&body).unwrap()).unwrap()
    }

    fn dec(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    /// The liquidation fee is read per market: MKR lists 0 % (it is not
    /// charged the venue's 1 %), ETH lists 1 %.
    #[test]
    fn the_liquidation_fee_is_read_per_market() {
        let mkr = ETH
            .replace(r#""symbol":"ETH","market_id":0"#, r#""symbol":"MKR","market_id":1"#)
            .replace(r#""liquidation_fee":"1.0000""#, r#""liquidation_fee":"0.0000""#);
        let body = format!(r#"{{"code":200,"order_book_details":[{mkr}],"spot_order_book_details":[]}}"#);
        let listing = Listing::parse(&serde_json::from_str(&body).unwrap()).unwrap();
        let registry = listing.registry();
        assert_eq!(registry.instrument("MKR").unwrap().liquidation_fee, Some(Decimal::ZERO));
    }

    /// The live document reads as the engine's instrument: 2 % least initial
    /// (50x), 5 % default (20x), 1.2 % maintenance, 0.8 % close-out, two
    /// price and four size decimals, zero fees.
    #[test]
    fn the_live_document_reads_as_an_instrument() {
        let listing = listing();
        let registry = listing.registry();
        let eth = registry.instrument("ETH").unwrap();
        let fractions = eth.fractions.unwrap();
        assert_eq!(
            (fractions.default_initial, fractions.initial, fractions.maintenance, fractions.close_out),
            (dec("0.05"), dec("0.02"), dec("0.012"), dec("0.008"))
        );
        assert_eq!((eth.max_leverage, eth.sz_decimals, eth.price_decimals), (50, 4, Some(2)));
        assert_eq!(eth.fee_rates.unwrap().taker, Decimal::ZERO);
        assert_eq!(eth.liquidation_fee, Some(dec("0.01")), "the market's own 1 %");
        assert_eq!(registry.collateral_token, USDC);
    }

    /// Law: the venue mirrors every perp Lighter lists, not only the unit's
    /// kept books: a market no unit names is an instrument the engine
    /// trades, and one whose status is not `active` reads as delisted.
    #[test]
    fn every_listed_perp_is_tradable() {
        let pengu = ETH.replace(r#""symbol":"ETH","market_id":0"#, r#""symbol":"PENGU","market_id":101"#);
        let gone = ETH.replace(r#""symbol":"ETH","market_id":0"#, r#""symbol":"GONE","market_id":102"#).replace(r#""status":"active""#, r#""status":"inactive""#);
        let body = format!(r#"{{"code":200,"order_book_details":[{ETH},{pengu},{gone}],"spot_order_book_details":[]}}"#);
        let registry = Listing::parse(&serde_json::from_str(&body).unwrap()).unwrap().registry();
        assert_eq!(registry.instruments.len(), 3);
        assert!(!registry.instrument("PENGU").unwrap().delisted, "listed, named by no unit, tradable");
        assert!(registry.instrument("GONE").unwrap().delisted);
    }

    /// Every integer price on a market's grid is a valid price: BTC at one
    /// price decimal, each of 469,900..=469,999 (46,990.0..46,999.9) built
    /// from the transaction's integer passes the engine's tick/lot check -
    /// 469,927 included, and the division-built 46,992.70 that the old path
    /// produced and the check refused (s05c's unfilled close, O3).
    #[test]
    fn every_integer_price_on_the_grid_passes_the_tick_check() {
        let btc = ETH
            .replace(r#""symbol":"ETH","market_id":0"#, r#""symbol":"BTC","market_id":1"#)
            .replace(r#""size_decimals":4,"price_decimals":2"#, r#""size_decimals":5,"price_decimals":1"#);
        let body = format!(r#"{{"code":200,"order_book_details":[{btc}],"spot_order_book_details":[]}}"#);
        let listing = Listing::parse(&serde_json::from_str(&body).unwrap()).unwrap();
        let registry = listing.registry();
        let detail = &listing.by_id(1).unwrap().detail;
        let order = |px: Decimal| diorama_market::engine::order::Order {
            coin: "BTC".into(),
            is_buy: true,
            size: detail.size_of(1_000),
            limit_px: Some(px),
            tif: diorama_market::engine::order::Tif::Ioc,
            reduce_only: false,
            cloid: None,
            trigger: None,
        };
        for price in 469_900u32..=469_999 {
            let px = detail.price_of(price);
            assert_eq!(px.scale(), 1, "{price}: exactly the market's decimals");
            diorama_market::engine::validate::validate_tick_lot(Some(&registry), &order(px))
                .unwrap_or_else(|e| panic!("{price} at one decimal refused: {e}"));
        }
        assert_eq!(detail.price_of(469_927), dec("46992.7"));
        let divided = Decimal::from(469_927) / Decimal::from(10);
        diorama_market::engine::validate::validate_tick_lot(Some(&registry), &order(divided.round_dp(2)))
            .expect("46992.70 is 46992.7: the check reads the value, not its representation");
    }
}
