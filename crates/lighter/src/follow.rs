//! The venue's live source: Lighter's public REST market data
//! (<https://docs.lighter.xyz/api>). Each pass reads
//! `GET /api/v1/orderBookDetails` (every perp market's mark and index price
//! and its parameters) and, for each followed market,
//! `GET /api/v1/orderBookOrders?market_id=&limit=` (its best resting orders,
//! aggregated into price levels). While the plane is stalled (the staleness
//! drill) the pass writes nothing.
//!
//! Funding (<https://docs.lighter.xyz/trading/funding>): once a minute the
//! premium is sampled from the served book's impact prices and the served
//! index — so a scenario's held price and moved book are what funding sees —
//! and the published rate is the hour's running average through the
//! market's rule ([`diorama_market::premium`]). The docs sample "at a random
//! time" within each minute and average the hour's 60 samples; this source
//! samples at the minute's **first** pass instead: over an hour that is the
//! same 60 samples, each minute weighted equally. The first-pass
//! approximation stays because the source polls coarsely (its interval is
//! seconds) and the venue's own sampling is uniform within the minute, so a
//! sub-minute time-weighted average would be a finer grid than the venue
//! publishes and would depend on the poll's phase. They do not give the
//! impact notional: it is the deployment's (`impact_notional_usd`). Before
//! the first sample the rate is that of a zero premium, the interest
//! component the docs call the default.
use crate::error::{Error, Result};
use crate::listing::{Listed, Listing};
use crate::market::LighterMarket;
use diorama_market::book::{Book, BookSeed, Level};
use diorama_market::market::Market;
use diorama_market::plane::Quote;
use diorama_market::premium::{impact_price, premium, PremiumWindow};
use rust_decimal::Decimal;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// One minute: the premium's sampling grid.
const MINUTE_MS: u64 = 60_000;

/// How the source is read.
#[derive(Debug, Clone)]
pub struct FollowPolicy {
    pub poll: Duration,
    /// The orders asked per side (`limit`, at most 250).
    pub depth: u32,
    /// The notional the impact prices are taken at.
    pub impact_notional: Decimal,
    /// How an empty book side is seeded around the mark: every followed
    /// market, from its own mark.
    pub seed: BookSeed,
    pub timeout: Duration,
}

/// One market's funding state: the hour's premium samples, the minute last
/// sampled.
#[derive(Debug, Default)]
struct Funding {
    window: PremiumWindow,
    minute: Option<u64>,
}

/// The live source (see the module docs).
pub struct Follow {
    market: Arc<LighterMarket>,
    http: reqwest::Client,
    base: String,
    policy: FollowPolicy,
    funding: Mutex<BTreeMap<String, Funding>>,
}

/// One resting order of `orderBookOrders` (`SimpleOrder`; the fields read).
#[derive(Debug, Deserialize)]
struct SimpleOrder {
    price: Decimal,
    remaining_base_amount: Decimal,
}

/// `orderBookOrders` (`OrderBookOrders`; the fields read).
#[derive(Debug, Deserialize)]
struct OrderBookOrders {
    asks: Vec<SimpleOrder>,
    bids: Vec<SimpleOrder>,
}

impl Follow {
    pub fn new(market: Arc<LighterMarket>, base: &str, policy: FollowPolicy) -> Result<Self> {
        let http = reqwest::Client::builder().timeout(policy.timeout).build()?;
        Ok(Self {
            market,
            http,
            base: base.trim_end_matches('/').to_string(),
            policy,
            funding: Mutex::new(BTreeMap::new()),
        })
    }

    /// One pass per poll interval, for ever; a failed pass is logged and the
    /// next one retries.
    pub async fn run(self) {
        loop {
            if let Err(e) = self.pass().await {
                tracing::warn!(error = %e, "lighter follow: pass failed; will retry");
            }
            tokio::time::sleep(self.policy.poll).await;
        }
    }

    /// One pass (see the module docs).
    pub async fn pass(&self) -> Result<()> {
        let details: serde_json::Value = self.get("/api/v1/orderBookDetails", &[]).await?;
        let listing = Listing::parse(&details)?;
        let mut books = Vec::new();
        for symbol in self.market.followed() {
            let Some(listed) = listing.by_symbol(symbol) else {
                tracing::warn!(market = %symbol, "lighter follow: a followed market is not listed");
                continue;
            };
            let query = [
                ("market_id", listed.detail.market_id.to_string()),
                ("limit", self.policy.depth.to_string()),
            ];
            let orders: OrderBookOrders = self.get("/api/v1/orderBookOrders", &query).await?;
            books.push(book_of(symbol, &orders));
        }
        self.land(listing, books, crate::now_ms())
    }

    /// Write one pass's documents into the market at `now`.
    pub fn land(&self, listing: Listing, books: Vec<Book>, now: u64) -> Result<()> {
        if self.market.plane().stalled(now) {
            tracing::debug!("lighter follow: the plane is stalled (the staleness drill); live writes dropped");
            return Ok(());
        }
        for mut book in books {
            book.time = now;
            // Every followed market is served two-sided: a source that sends
            // only one side (the live sim's ETH asks) is seeded on the other
            // around the market's own mark, through the same `Book` the
            // engine trades against.
            if let Some(listed) = listing.by_symbol(&book.coin) {
                book = book.seed_empty_sides(listed.detail.mark_price, &self.policy.seed);
            }
            self.market.plane().put_book(book, now);
        }
        for symbol in self.market.followed() {
            if let Some(listed) = listing.by_symbol(symbol) {
                self.quote(listed, now)?;
            }
        }
        self.market.put_listing(listing);
        Ok(())
    }

    /// One market's quote: its mark and index, and the funding rate.
    fn quote(&self, listed: &Listed, now: u64) -> Result<()> {
        let detail = &listed.detail;
        let symbol = &detail.symbol;
        let mut funding = self.funding.lock().unwrap_or_else(PoisonError::into_inner);
        let state = funding.entry(symbol.clone()).or_default();
        let minute = now / MINUTE_MS;
        if state.minute != Some(minute) {
            let index = self.market.oracle(symbol).unwrap_or(detail.index_price);
            if let Some(sample) = self.sample(symbol, index, now)? {
                state.window.sample(now, sample)?;
                state.minute = Some(minute);
            }
        }
        let average = state.window.average()?.unwrap_or(Decimal::ZERO);
        let rate = detail.premium_rule().rate(average)?;
        let quote = Quote {
            mark: detail.mark_price,
            oracle: detail.index_price,
            funding: rate,
        };
        self.market.plane().put_quote(symbol, quote, now);
        Ok(())
    }

    /// One premium sample from the served book's impact prices and `index`
    /// (`None`: a side too thin for the impact notional, or no book).
    fn sample(&self, symbol: &str, index: Decimal, now: u64) -> Result<Option<Decimal>> {
        let Some(book) = self.market.book(symbol, now) else {
            return Ok(None);
        };
        let notional = self.policy.impact_notional;
        let (Some(bid), Some(ask)) = (
            impact_price(&book.levels[0], notional)?,
            impact_price(&book.levels[1], notional)?,
        ) else {
            return Ok(None);
        };
        Ok(premium(bid, ask, index)?)
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, path: &str, query: &[(&str, String)]) -> Result<T> {
        let response = self
            .http
            .get(format!("{}{path}", self.base))
            .query(query)
            .send()
            .await?
            .error_for_status()?;
        let body = response.bytes().await?;
        serde_json::from_slice(&body).map_err(|source| Error::Decode { what: "lighter source", source })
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
        let policy = FollowPolicy {
            poll: Duration::from_secs(1),
            depth: 50,
            impact_notional: dec("1000"),
            seed: BookSeed {
                best_bps: 5,
                step_bps: 5,
                levels: 10,
                size_usd: dec("100000"),
            },
            timeout: Duration::from_secs(1),
        };
        Follow::new(market, "http://127.0.0.1:1", policy).unwrap()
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

    /// A landed pass quotes the followed market at the source's mark and
    /// index, and its funding from the minute's premium sample: a book whose
    /// bid sits 0.1 % over the index pays the docs' 0.00625 % an hour.
    #[test]
    fn a_landed_pass_quotes_the_mark_and_funding_from_the_premium() {
        let follow = follow();
        let listing = crate::listing::tests::listing();
        let index = dec("1397.57");
        let bid = index * dec("1.001");
        let level = |px: Decimal| Level { px, sz: dec("100"), n: 1 };
        let book = Book {
            coin: "ETH".into(),
            time: 0,
            levels: [vec![level(bid)], vec![level(bid + dec("1"))]],
            spread: None,
        };
        let now = crate::now_ms();
        follow.land(listing.clone(), vec![book.clone()], now).unwrap();
        assert_eq!(follow.market.mark("ETH"), Some(dec("1396.93")));
        assert_eq!(follow.market.oracle("ETH"), Some(index));
        // The first pass sampled before the quote existed: the index it
        // read was the source's own, so the premium is the docs' example.
        assert_eq!(follow.market.funding("ETH", now), Some(dec("0.0000625")));
        assert!(follow.market.registry_of("").unwrap().instrument("ETH").is_some());
    }
}
