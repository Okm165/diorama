//! The venue's REST source: Lighter's public REST market data
//! (<https://docs.lighter.xyz/api>), for what the websocket does not carry and
//! for what it left stale. The live values come from the stream
//! ([`crate::stream`]); each pass of this loop reads
//! `GET /api/v1/orderBookDetails` (every perp's parameters: the listing the
//! engine trades from), then reconciles:
//!
//! - a market whose stream quote is older than one pass (the stream down or
//!   not yet up) is quoted from the details' mark and index, keeping the rate
//!   the stream last published (the details carry none; a market the stream
//!   never quoted is left unquoted, never given a rate);
//! - a wanted book (a kept market, or one someone needs) the stream has not
//!   delivered within one pass is read once,
//!   `GET /api/v1/orderBookOrders?market_id=&limit=` (its best resting orders,
//!   aggregated into price levels);
//! - the margin assets, `GET /api/v1/assetDetails` (each asset's terms), are
//!   read again once they are older than [`crate::assets::ASSETS_EVERY_MS`],
//!   not every pass.
//!
//! Every request spends from the upstream IP's one meter, as the follower
//! ([`limits`]). While the plane is stalled (the staleness drill) a pass
//! writes nothing.
use crate::assets::Assets;
use crate::error::{Error, Result};
use crate::listing::{Listing, MarketDetail};
use crate::market::LighterMarket;
use diorama_market::book::{Book, BookAge, Level};
use diorama_market::market::Market;
use diorama_market::meter::{Class, Meter};
use diorama_market::plane::Quote;
use rust_decimal::Decimal;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

/// Lighter's per-IP limits for a Standard (unauthenticated) client, as the
/// unit states them (`[venue.adapter.limits]`, with the venue's page and the
/// date read): one source for the upstream meter and for what the mirror
/// enforces. Every read the sim sends the venue spends from one
/// `diorama_market::meter::Meter` built from these; the follower's reserved
/// share is the unit's (`[venue.source] reserve_per_minute`). Pure.
pub fn limits(params: &diorama_config::adapters::LighterParams) -> diorama_market::meter::UpstreamLimits {
    let l = params.limits;
    diorama_market::meter::UpstreamLimits {
        rest_per_minute: l.rest_per_minute,
        ws_connections: l.ws_connections,
        ws_connects_per_minute: l.ws_connects_per_minute,
        ws_subscriptions: l.ws_subscriptions,
        ws_messages_per_minute: l.ws_messages_per_minute,
    }
}

/// The tracked unit's limits (`config/units/lighter/unit.toml`), so a test
/// spends from the very figures a deployment boots with, never a copy.
#[cfg(test)]
pub(crate) fn unit_limits() -> diorama_market::meter::UpstreamLimits {
    let unit = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/units/lighter/unit.toml");
    let (cfg, _) = diorama_config::Unit::inspect(&unit).unwrap();
    let params = cfg.venue.unwrap().adapter(&cfg.unit.name).unwrap();
    limits(&params)
}

/// The venue's REST reads, each metered as the follower.
pub struct RestSource {
    http: reqwest::Client,
    base: String,
    meter: Arc<Meter>,
    /// The orders asked per side of a book read (`limit`, at most 250).
    depth: u32,
}

/// One resting order of `orderBookOrders` (`SimpleOrder`; the fields read).
#[derive(Debug, Deserialize)]
struct SimpleOrder {
    price: Decimal,
    remaining_base_amount: Decimal,
}

/// `fundings` (`Fundings`; the fields read).
#[derive(Debug, Deserialize)]
struct Fundings {
    fundings: Vec<PaidRate>,
}

/// One hour's paid funding (`Funding`): `timestamp` in seconds, `rate` in
/// percent, `direction` the side that pays.
#[derive(Debug, Deserialize)]
struct PaidRate {
    timestamp: u64,
    rate: Decimal,
    direction: String,
}

impl PaidRate {
    /// `(boundary_ms, rate)`, the rate a signed fraction. Pure.
    fn signed(self) -> (u64, Decimal) {
        let rate = self.rate / Decimal::ONE_HUNDRED;
        (self.timestamp.saturating_mul(1_000), if self.direction == "short" { -rate } else { rate })
    }
}

/// `orderBookOrders` (`OrderBookOrders`; the fields read).
#[derive(Debug, Deserialize)]
struct OrderBookOrders {
    asks: Vec<SimpleOrder>,
    bids: Vec<SimpleOrder>,
}

impl RestSource {
    /// A source at `base`, spending from `meter`, reading books `depth`
    /// orders a side.
    pub fn new(base: &str, timeout: Duration, meter: Arc<Meter>, depth: u32) -> Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder().timeout(timeout).build()?,
            base: base.trim_end_matches('/').to_string(),
            meter,
            depth,
        })
    }

    /// The upstream IP's meter this source spends from.
    #[must_use]
    pub fn meter(&self) -> &Arc<Meter> {
        &self.meter
    }

    /// Every perp the venue lists. IO: one metered request.
    pub async fn listing(&self) -> Result<Listing> {
        let details: serde_json::Value = self.get("/api/v1/orderBookDetails", &[]).await?;
        Listing::parse(&details)
    }

    /// The venue's margin assets and their terms. IO: one metered request.
    pub async fn assets(&self) -> Result<Assets> {
        let details: serde_json::Value = self.get("/api/v1/assetDetails", &[]).await?;
        Assets::parse(&details)
    }

    /// The rates the venue paid for `market_id` at each hour from `from_ms`
    /// to `to_ms` (`GET /api/v1/fundings`, resolution `1h`), as
    /// `(boundary_ms, rate)`: the venue's `rate` is percent an hour and
    /// unsigned, its `direction` the side that pays, so a fraction signed
    /// positive when longs pay (measured 2026-12-11: ETH's `0.0009` at
    /// 1796983200 is `market_stats`' `funding_rate` for that hour). IO: one
    /// metered request.
    pub async fn paid_rates(&self, market_id: u16, (from_ms, to_ms): (u64, u64)) -> Result<Vec<(u64, Decimal)>> {
        let hours = to_ms.saturating_sub(from_ms) / 3_600_000 + 1;
        let query = [
            ("market_id", market_id.to_string()),
            ("resolution", "1h".to_string()),
            ("start_timestamp", from_ms.to_string()),
            ("end_timestamp", to_ms.to_string()),
            ("count_back", hours.to_string()),
        ];
        let fundings: Fundings = self.get("/api/v1/fundings", &query).await?;
        Ok(fundings.fundings.into_iter().map(PaidRate::signed).collect())
    }

    /// `detail`'s book as its best resting orders, stamped with the time it
    /// was read. IO: one metered request.
    pub async fn book(&self, detail: &MarketDetail) -> Result<Book> {
        let query = [("market_id", detail.market_id.to_string()), ("limit", self.depth.to_string())];
        let orders: OrderBookOrders = self.get("/api/v1/orderBookOrders", &query).await?;
        let mut book = book_of(&detail.symbol, &orders);
        book.time = crate::now_ms();
        Ok(book)
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, path: &str, query: &[(&str, String)]) -> Result<T> {
        if !self.meter.try_rest(1, Class::Follow, crate::now_ms()) {
            return Err(Error::Metered { what: "lighter follow read" });
        }
        let response = self.http.get(format!("{}{path}", self.base)).query(query).send().await?.error_for_status()?;
        let body = response.bytes().await?;
        serde_json::from_slice(&body).map_err(|source| Error::Decode { what: "lighter source", source })
    }
}

/// The REST loop (see the module docs).
pub struct Follow {
    market: Arc<LighterMarket>,
    source: Arc<RestSource>,
    /// The pass cadence, and the age past which the stream's datum is
    /// reconciled.
    poll: Duration,
}

impl Follow {
    pub fn new(market: Arc<LighterMarket>, source: Arc<RestSource>, poll: Duration) -> Self {
        Self { market, source, poll }
    }

    /// One pass after another, for ever, a poll interval apart; a failed pass
    /// is logged and the next one retries. IO: the venue's REST API.
    pub async fn run(self) {
        loop {
            if let Err(e) = self.pass().await {
                tracing::warn!(error = %e, "lighter follow: pass failed; will retry");
            }
            tokio::time::sleep(self.poll).await;
        }
    }

    /// One pass (see the module docs). IO: the listing, then each stale
    /// wanted book.
    pub async fn pass(&self) -> Result<()> {
        let listing = self.source.listing().await?;
        self.land(listing, crate::now_ms());
        if self.market.assets_due(crate::now_ms()) {
            let assets = self.source.assets().await?;
            self.market.put_assets(assets, crate::now_ms());
        }
        let mut failure = None;
        for symbol in self.stale_books(crate::now_ms()) {
            let Some(listed) = self.market.listing().and_then(|l| l.by_symbol(&symbol).cloned()) else {
                continue;
            };
            match self.source.book(&listed.detail).await {
                Ok(book) => {
                    if !self.market.plane().stalled(crate::now_ms()) {
                        self.market.plane().put_book(book, crate::now_ms());
                    }
                }
                // One market's read refusal must not starve every later
                // market in this pass; the first fault is still reported.
                Err(Error::Metered { .. }) => break,
                Err(error) => {
                    tracing::warn!(%symbol, %error, "lighter follow: book read failed; continuing the pass");
                    failure.get_or_insert(error);
                }
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// The poll interval in milliseconds: the age past which a datum is
    /// reconciled.
    fn window_ms(&self) -> u64 {
        u64::try_from(self.poll.as_millis()).unwrap_or(u64::MAX)
    }

    /// Land a listing at `now`: the registry of every perp, and a quote for
    /// each market whose stream quote is older than one pass and whose rate
    /// the stream has published. Pure but for the market's plane.
    pub fn land(&self, listing: Listing, now: u64) {
        let plane = self.market.plane();
        if !plane.stalled(now) {
            for listed in &listing.markets {
                let symbol = &listed.detail.symbol;
                let fresh = plane.stale_ms(symbol, now).is_some_and(|age| age <= self.window_ms());
                let Some(funding) = plane.live_funding(symbol) else {
                    continue;
                };
                if !fresh {
                    let quote = Quote {
                        mark: listed.detail.mark_price,
                        oracle: listed.detail.index_price,
                        funding,
                    };
                    plane.put_quote(symbol, quote, now);
                }
            }
        }
        self.market.put_listing(listing);
    }

    /// The wanted books the stream has not delivered within one pass (a
    /// scripted book owns its market and is never read).
    fn stale_books(&self, now: u64) -> Vec<String> {
        let window = self.window_ms();
        self.market
            .wanted_markets(now)
            .into_iter()
            .filter(|symbol| !matches!(self.market.plane().book_age(symbol, now, window), BookAge::Fresh | BookAge::Scripted))
            .collect()
    }
}

/// The resting orders aggregated into price levels: bids best (highest)
/// first, asks best (lowest) first.
fn book_of(symbol: &str, orders: &OrderBookOrders) -> Book {
    let side = |orders: &[SimpleOrder], descending: bool| {
        let mut levels: BTreeMap<Decimal, Level> = BTreeMap::new();
        for order in orders.iter().filter(|o| o.remaining_base_amount > Decimal::ZERO) {
            let level = levels.entry(order.price).or_insert(Level {
                px: order.price,
                sz: Decimal::ZERO,
                n: 0,
            });
            level.sz += order.remaining_base_amount;
            level.n += 1;
        }
        let mut levels: Vec<Level> = levels.into_values().collect();
        if descending {
            levels.reverse();
        }
        levels
    };
    Book {
        coin: symbol.to_string(),
        time: 0,
        levels: [side(&orders.bids, true), side(&orders.asks, false)],
        spread: None,
        clocks: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dec(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    fn follow() -> Follow {
        let market = Arc::new(LighterMarket::memory(vec!["ETH".to_string()]));
        let meter = Arc::new(Meter::new(unit_limits(), 50));
        let source = Arc::new(RestSource::new("http://127.0.0.1:1", Duration::from_secs(1), meter, 250).unwrap());
        Follow::new(market, source, Duration::from_secs(8))
    }

    /// The tracked unit's follower reserve fits Lighter's minute, as the boot
    /// checks it, and leaves the relays the rest.
    #[test]
    fn the_units_reserve_fits_lighters_minute() {
        let unit: toml::Value = toml::from_str(include_str!("../../../config/units/lighter/unit.toml")).unwrap();
        let reserve = unit["venue"]["source"]["reserve_per_minute"].as_integer().map(u64::try_from).unwrap().unwrap();
        assert_eq!(unit_limits().check_reserve(reserve), Ok(()));
        assert_eq!(Meter::new(unit_limits(), reserve).relay_share(), unit_limits().rest_per_minute - reserve);
    }

    /// Law: Lighter's paid funding reads as a signed fraction an hour at its
    /// boundary: percent divided by 100, negative when shorts pay (the live
    /// `fundings` shape, 2026-12-11).
    #[test]
    fn a_paid_rate_reads_as_a_signed_fraction_at_its_boundary() {
        let body = r#"{"code":200,"resolution":"1h","fundings":[{"timestamp":1796983200,"value":"0.01308987","rate":"0.0009","direction":"long"},{"timestamp":1796986800,"value":"0.0073","rate":"0.0005","direction":"short"}]}"#;
        let fundings: Fundings = serde_json::from_str(body).unwrap();
        let rates: Vec<(u64, Decimal)> = fundings.fundings.into_iter().map(PaidRate::signed).collect();
        assert_eq!(rates, [(1_796_983_200_000, dec("0.000009")), (1_796_986_800_000, dec("-0.000005"))]);
    }

    /// The live `orderBookOrders` shape aggregates into levels, best first.
    #[test]
    fn resting_orders_aggregate_into_levels() {
        let orders: OrderBookOrders = serde_json::from_str(
            r#"{"code":200,"total_asks":2,"asks":[{"order_index":1,"order_id":"1","owner_account_index":5,"initial_base_amount":"1","remaining_base_amount":"1","price":"101","order_expiry":0,"transaction_time":0},{"order_index":2,"order_id":"2","owner_account_index":6,"initial_base_amount":"2","remaining_base_amount":"2","price":"101","order_expiry":0,"transaction_time":0}],"total_bids":2,"bids":[{"order_index":3,"order_id":"3","owner_account_index":7,"initial_base_amount":"1","remaining_base_amount":"1","price":"99","order_expiry":0,"transaction_time":0},{"order_index":4,"order_id":"4","owner_account_index":8,"initial_base_amount":"1","remaining_base_amount":"1","price":"99.5","order_expiry":0,"transaction_time":0}]}"#,
        )
        .unwrap();
        let book = book_of("ETH", &orders);
        assert_eq!(book.levels[1], vec![Level { px: dec("101"), sz: dec("3"), n: 2 }]);
        assert_eq!(book.levels[0][0].px, dec("99.5"), "the best bid first");
    }

    /// Law: the REST listing never gives a market a rate the venue did not
    /// publish: a market the stream never quoted is left unquoted; once the
    /// stream has quoted it, a quote older than one pass is backfilled from
    /// the details' mark and index with the stream's rate kept, and a fresh
    /// one is not overwritten. Every listed perp joins the registry either
    /// way.
    #[test]
    fn a_stale_quote_is_backfilled_with_the_venues_own_rate_and_a_missing_rate_is_never_made() {
        let follow = follow();
        let listing = crate::listing::tests::listing();
        let plane = follow.market.plane();
        let now = crate::now_ms();
        follow.land(listing.clone(), now);
        assert_eq!(follow.market.mark("ETH"), None, "no rate published: no quote");
        assert!(follow.market.registry_of("").unwrap().instrument("ETH").is_some());

        let streamed = Quote { mark: dec("1400"), oracle: dec("1401"), funding: dec("0.000011") };
        plane.put_quote("ETH", streamed, now);
        follow.land(listing.clone(), now + 1_000);
        assert_eq!(follow.market.mark("ETH"), Some(dec("1400")), "a fresh stream quote stands");

        let later = now + 9_000;
        follow.land(listing, later);
        assert_eq!(follow.market.mark("ETH"), Some(dec("1396.93")), "the details' mark");
        assert_eq!(follow.market.oracle("ETH"), Some(dec("1397.57")), "the details' index");
        assert_eq!(follow.market.funding("ETH", later), Some(dec("0.000011")), "the stream's rate kept");
    }

    /// Law: only a wanted book the stream left older than one pass is read
    /// over REST; a fresh one costs no request.
    #[test]
    fn only_a_book_the_stream_left_stale_is_resynced() {
        let follow = follow();
        follow.market.put_listing(crate::listing::tests::listing());
        let now = crate::now_ms();
        assert_eq!(follow.stale_books(now), ["ETH"], "a kept book never delivered");
        let level = |px: &str| Level { px: dec(px), sz: dec("1"), n: 1 };
        let book = Book { coin: "ETH".into(), time: now, levels: [vec![level("99")], vec![level("101")]], spread: None, clocks: None };
        follow.market.plane().put_book(book, now);
        assert!(follow.stale_books(now + 1_000).is_empty(), "streamed within the pass");
        assert_eq!(follow.stale_books(now + 9_000), ["ETH"], "the stream went quiet past a pass");
    }
}
