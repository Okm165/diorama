//! The reference prices the keeper holds pools and prints to: the venues'
//! `GET /control/references` rows (`diorama_market::reference::Reference`),
//! read before each pass. An unreachable venue or a row with no reference is
//! a silent venue: nothing is traded or restated against it.
use diorama_market::reference::Reference;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

/// The last rows read, by market.
#[derive(Debug, Default)]
pub struct Prices {
    /// The venues' references route; `None` is a fixed table (the tests').
    url: Option<String>,
    client: reqwest::Client,
    rows: Mutex<BTreeMap<String, Reference>>,
}

impl Prices {
    /// The prices served at `venues` (the venues' control API base).
    pub fn served(venues: &str, client: reqwest::Client) -> Self {
        Self {
            url: Some(format!("{}/control/references", venues.trim_end_matches('/'))),
            client,
            rows: Mutex::default(),
        }
    }

    /// Read `markets`' rows now. A failed read empties the table: a venue
    /// nobody hears is no reference.
    pub async fn refresh(&self, markets: &[String]) {
        let Some(url) = &self.url else {
            return;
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
        let rows = match read.await {
            Ok(rows) => rows.into_iter().map(|row| (row.market.clone(), row)).collect(),
            Err(e) => {
                tracing::warn!(error = %e.without_url(), "pools: the venues' reference prices are unreadable; nothing is kept this pass");
                BTreeMap::new()
            }
        };
        *self.rows.lock().unwrap_or_else(PoisonError::into_inner) = rows;
    }

    /// The price a pool of `market` is held to.
    pub fn reference(&self, market: &str) -> Option<Decimal> {
        self.row(market).and_then(|row| row.reference)
    }

    /// The asset's oracle a print of `market` follows, and whether it is live.
    pub fn oracle(&self, market: &str) -> Option<(Decimal, bool)> {
        self.row(market).and_then(|row| row.oracle.map(|price| (price, row.oracle_live)))
    }

    /// Set a market's row (a fixed table: the tests').
    #[cfg(test)]
    pub(crate) fn set(&self, row: Reference) {
        self.rows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(row.market.clone(), row);
    }

    /// Forget a market's row (it goes silent).
    #[cfg(test)]
    pub(crate) fn forget(&self, market: &str) {
        self.rows.lock().unwrap_or_else(PoisonError::into_inner).remove(market);
    }

    fn row(&self, market: &str) -> Option<Reference> {
        self.rows.lock().unwrap_or_else(PoisonError::into_inner).get(market).cloned()
    }
}
