//! Lighter's margin assets: `GET /api/v1/assetDetails`
//! (<https://docs.lighter.xyz/api/info/assetdetails>) read as the venue's
//! own terms of each asset, and served back. Each asset's document is kept
//! verbatim (the served `assetDetails` is the source's own document, its
//! index price the plane's where the plane quotes the asset), and the fields
//! a client reads as terms are typed beside it, so a document whose terms do
//! not parse is left out, never guessed.
//!
//! Units, as the live document carries them (measured 2026-12-21, 13
//! assets): `loan_to_value`, `liquidation_threshold` and `liquidation_factor`
//! are decimal fractions (`"0.8000"` = 80 %); `liquidation_fee` a decimal
//! fraction (`"0.020000"` = 2 %); the two supply caps in the asset's own
//! units (ETH's `"6000.00000000"`); `margin_mode` one of `enabled`,
//! `disabled`, `priced_only`; `index_price` text at `price_decimals`.
use crate::error::{Error, Result};
use rust_decimal::Decimal;
use serde::Deserialize;

/// The most the follower's assets may age before a pass reads them again,
/// in milliseconds: one read a minute, against the follower's 30 a minute
/// (`[venue.source] reserve_per_minute`), where every pass's 8 s would be
/// 7.5. An asset's terms are the venue's parameters, not prices: the price a
/// client reads is the plane's, at every read.
pub const ASSETS_EVERY_MS: u64 = 60_000;

/// One asset's fields a client reads as its terms.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct AssetDetail {
    pub asset_id: u16,
    pub symbol: String,
    pub decimals: u8,
    pub price_decimals: u8,
    pub margin_mode: String,
    pub loan_to_value: Decimal,
    pub liquidation_threshold: Decimal,
    pub liquidation_factor: Decimal,
    pub liquidation_fee: Decimal,
    pub user_supply_cap: Decimal,
    pub global_supply_cap: Decimal,
}

/// One asset: its typed fields and its document as served.
#[derive(Debug, Clone, PartialEq)]
pub struct Asset {
    pub detail: AssetDetail,
    pub document: serde_json::Value,
}

/// The assets the source states.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Assets {
    pub assets: Vec<Asset>,
}

/// The source's `assetDetails` response.
#[derive(Deserialize)]
struct Details {
    asset_details: Vec<serde_json::Value>,
}

impl Assets {
    /// Read an `assetDetails` response: every asset whose terms parse. An
    /// asset that does not parse is named in the log and left out, never
    /// guessed.
    pub fn parse(body: &serde_json::Value) -> Result<Self> {
        let details = Details::deserialize(body).map_err(|source| Error::Decode {
            what: "assetDetails",
            source,
        })?;
        let mut assets = Vec::new();
        for document in details.asset_details {
            match AssetDetail::deserialize(&document) {
                Ok(detail) => assets.push(Asset { detail, document }),
                Err(e) => {
                    tracing::warn!(error = %e, "lighter assets: an asset's terms did not parse; left out");
                }
            }
        }
        Ok(Self { assets })
    }

    /// The asset with id `asset_id`.
    #[must_use]
    pub fn by_id(&self, asset_id: u16) -> Option<&Asset> {
        self.assets.iter().find(|a| a.detail.asset_id == asset_id)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The live `assetDetails` (mainnet, 2026-12-21T06:05:55Z, 13 assets).
    pub(crate) fn assets() -> Assets {
        Assets::parse(
            &serde_json::from_str(include_str!("../fixtures/asset-details.json")).unwrap(),
        )
        .unwrap()
    }

    /// Law: the live answer reads as every asset's terms, at the venue's own
    /// figures (ETH 0.80 / 0.90 / 0.95, 2 %, caps 6,000 and 24,000; USDC whole,
    /// asset 3); an asset whose terms do not parse is left out, the rest kept.
    #[test]
    fn the_live_asset_details_read_as_each_assets_terms() {
        let assets = assets();
        assert_eq!(assets.assets.len(), 13);
        let eth = &assets.by_id(1).unwrap().detail;
        let dec = |s: &str| s.parse::<Decimal>().unwrap();
        assert_eq!(
            (
                eth.symbol.as_str(),
                eth.margin_mode.as_str(),
                eth.loan_to_value,
                eth.liquidation_threshold
            ),
            ("ETH", "enabled", dec("0.8"), dec("0.9"))
        );
        assert_eq!(
            (eth.liquidation_factor, eth.liquidation_fee),
            (dec("0.95"), dec("0.02"))
        );
        assert_eq!(
            (eth.user_supply_cap, eth.global_supply_cap),
            (dec("6000"), dec("24000"))
        );
        assert_eq!(
            assets.by_id(3).unwrap().detail.loan_to_value,
            Decimal::ONE,
            "USDC, whole"
        );
        let body = serde_json::json!({"code": 200, "asset_details": [
            assets.by_id(1).unwrap().document, {"asset_id": 99, "symbol": "BAD", "loan_to_value": "high"}
        ]});
        assert_eq!(
            Assets::parse(&body).unwrap().assets.len(),
            1,
            "the unparsed one left out"
        );
    }
}
