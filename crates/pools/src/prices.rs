//! The reference prices the keeper holds pools and prints to: each venue's
//! `GET /control/references` rows (`diorama_market::reference::Reference`),
//! read from the venue a row names (`[pools.venues]`: each venue's control
//! API) before each pass. An unreachable venue, a venue the keeper has no
//! address for, or a row with no reference is silent: nothing is traded or
//! restated against it.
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

    /// Read `markets`' rows now, from each one's venue. A venue that cannot
    /// be read has no rows: a venue nobody hears is no reference.
    pub async fn refresh(&self, markets: &[VenueMarket]) {
        if self.urls.is_empty() {
            return;
        }
        let mut by_venue: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for wanted in markets {
            by_venue.entry(&wanted.venue).or_default().push(&wanted.market);
        }
        let mut rows = BTreeMap::new();
        for (venue, asked) in by_venue {
            for row in self.read(venue, &asked).await {
                let key = VenueMarket {
                    venue: venue.to_string(),
                    market: row.market.clone(),
                };
                rows.insert(key, row);
            }
        }
        *self.rows.lock().unwrap_or_else(PoisonError::into_inner) = rows;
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
