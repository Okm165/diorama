//! The reference prices the keeper holds pools and prints to: each venue's
//! `GET /control/references` rows (`diorama_market::reference::Reference`),
//! read from the venue a row names (`[pools.venues]`: each venue's control
//! API) before each pass. An unreachable venue, a venue the keeper has no
//! address for, or a row with no reference is silent: nothing is traded or
//! restated against it.
//!
//! One table serves every reader (each chain's lane, the print follow, the
//! readiness probe), and a read changes only the rows of the markets it
//! asked for. It used to replace the whole table with its own markets, so
//! whichever lane read last decided what the others saw: chain 999's lane
//! (every 2 s) left chain 1's ETH and BTC rows out between chain 1's own
//! reads (every 12 s), and the probe answered "WETH has no price" for 5 h
//! while chain 1's passes, reading just before they traded, kept the pool
//! (measured 2026-12-09); a pass whose rows another lane's read replaced
//! halfway warned "no live price" for a market the venue was serving.
use diorama_config::VenueMarket;
use diorama_market::reference::Reference;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

/// The last rows read, by venue and market.
#[derive(Debug, Default)]
pub struct Prices {
    /// Each venue's references route, by its name; empty is a fixed table
    /// (the tests').
    urls: BTreeMap<String, String>,
    client: reqwest::Client,
    rows: Mutex<BTreeMap<VenueMarket, Reference>>,
}

impl Prices {
    /// The prices each venue serves on its control API (`venues`: each
    /// venue's control API base, by name).
    pub fn served(venues: &BTreeMap<String, String>, client: reqwest::Client) -> Self {
        let urls = venues
            .iter()
            .map(|(name, base)| (name.clone(), format!("{}/control/references", base.trim_end_matches('/'))))
            .collect();
        Self {
            urls,
            client,
            rows: Mutex::default(),
        }
    }

    /// Read `markets`' rows now, from each one's venue, and replace those
    /// rows only: an asked market its venue did not answer is silent (a venue
    /// that cannot be read has no rows: a venue nobody hears is no
    /// reference), and every market not asked keeps its row.
    pub async fn refresh(&self, markets: &[VenueMarket]) {
        if self.urls.is_empty() {
            return;
        }
        let mut by_venue: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for wanted in markets {
            by_venue.entry(&wanted.venue).or_default().push(&wanted.market);
        }
        let mut read = BTreeMap::new();
        for (venue, asked) in by_venue {
            for row in self.read(venue, &asked).await {
                let key = VenueMarket {
                    venue: venue.to_string(),
                    market: row.market.clone(),
                };
                read.insert(key, row);
            }
        }
        let mut rows = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
        for asked in markets {
            rows.remove(asked);
        }
        rows.extend(read);
    }

    /// One venue's rows for `markets`; none when it cannot be read.
    async fn read(&self, venue: &str, markets: &[&str]) -> Vec<Reference> {
        let Some(url) = self.urls.get(venue) else {
            tracing::warn!(venue, "pools: no control API for this venue in [pools.venues]; its markets are silent");
            return Vec::new();
        };
        let read = async {
            self.client
                .get(url)
                .query(&[("markets", markets.join(","))])
                .send()
                .await?
                .error_for_status()?
                .json::<Vec<Reference>>()
                .await
        };
        read.await.unwrap_or_else(|e| {
            tracing::warn!(venue, error = %e.without_url(), "pools: the venue's reference prices are unreadable; nothing is kept against it this pass");
            Vec::new()
        })
    }

    /// The price a pool held to `market` is held to.
    pub fn reference(&self, market: &VenueMarket) -> Option<Decimal> {
        self.row(market).and_then(|row| row.reference)
    }

    /// The asset's oracle a print of `market` follows, and whether it is live.
    pub fn oracle(&self, market: &VenueMarket) -> Option<(Decimal, bool)> {
        self.row(market).and_then(|row| row.oracle.map(|price| (price, row.oracle_live)))
    }

    /// Set a venue's row (a fixed table: the tests').
    #[cfg(test)]
    pub(crate) fn set(&self, venue: &str, row: Reference) {
        let key = VenueMarket {
            venue: venue.to_string(),
            market: row.market.clone(),
        };
        self.rows.lock().unwrap_or_else(PoisonError::into_inner).insert(key, row);
    }

    /// Forget a venue's row (it goes silent).
    #[cfg(test)]
    pub(crate) fn forget(&self, venue: &str, market: &str) {
        let key = VenueMarket {
            venue: venue.to_string(),
            market: market.to_string(),
        };
        self.rows.lock().unwrap_or_else(PoisonError::into_inner).remove(&key);
    }

    fn row(&self, market: &VenueMarket) -> Option<Reference> {
        self.rows.lock().unwrap_or_else(PoisonError::into_inner).get(market).cloned()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Arc;

    /// A venue's control API serving `GET /control/references?markets=…`:
    /// a row for each asked market `served` holds, none for the rest.
    pub(crate) async fn venue_serving(served: Arc<Mutex<BTreeMap<String, Reference>>>) -> String {
        use axum::extract::{Query, State};
        async fn references(
            State(served): State<Arc<Mutex<BTreeMap<String, Reference>>>>,
            Query(query): Query<BTreeMap<String, String>>,
        ) -> axum::Json<Vec<Reference>> {
            let served = served.lock().unwrap_or_else(PoisonError::into_inner);
            let asked = query.get("markets").cloned().unwrap_or_default();
            axum::Json(asked.split(',').filter_map(|m| served.get(m).cloned()).collect())
        }
        let app = axum::Router::new()
            .route("/control/references", axum::routing::get(references))
            .with_state(served);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    /// One market's row as a venue serves it while it hears it.
    pub(crate) fn heard(market: &str, price: &str) -> Reference {
        let price: rust_decimal::Decimal = price.parse().unwrap();
        Reference { market: market.into(), reference: Some(price), oracle: Some(price), oracle_live: true }
    }

    fn market(name: &str) -> VenueMarket {
        VenueMarket { venue: "alpha".into(), market: name.into() }
    }

    /// Law: a refresh replaces only the markets it asked for: one reader's
    /// read never silences another's market, and an asked market the venue
    /// stopped answering is silent.
    #[tokio::test]
    async fn a_refresh_replaces_only_the_markets_it_asked_for() {
        let served = Arc::new(Mutex::new(BTreeMap::from(
            [("ETH", "1396"), ("BTC", "85000"), ("HYPE", "62.20")].map(|(m, p)| (m.to_string(), heard(m, p))),
        )));
        let url = venue_serving(served.clone()).await;
        let prices = Prices::served(&BTreeMap::from([("alpha".to_string(), url)]), reqwest::Client::new());
        prices.refresh(&[market("ETH"), market("BTC")]).await;
        prices.refresh(&[market("HYPE")]).await;
        let price = |m: &str| prices.reference(&market(m)).map(|p| p.to_string());
        assert_eq!((price("ETH"), price("BTC"), price("HYPE")), (Some("1396".into()), Some("85000".into()), Some("62.20".into())));
        served.lock().unwrap().remove("ETH");
        prices.refresh(&[market("ETH"), market("BTC")]).await;
        assert_eq!((price("ETH"), price("BTC"), price("HYPE")), (None, Some("85000".into()), Some("62.20".into())));
    }
}
