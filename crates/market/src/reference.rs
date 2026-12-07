//! A market's reference price, as a venue serves it to whoever keeps other
//! prices in step with it (`GET /control/references` of each venue's control
//! API; the pool keeper reads it). One row per market asked for, the venue
//! named nowhere: the reference is the price a pool is held to, the oracle
//! the price a chain's print follows. The rule is read off the venue's
//! [`PricePlane`], the same for every venue.
use crate::plane::PricePlane;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// One market's reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reference {
    /// The market, as the venue names it (`ETH`, `@166`, `xyz:SOXL`).
    pub market: String,
    /// The price a pool is held to: an asset-wide held price, else the live
    /// oracle, else the live mark — `None` when the venue has not heard the
    /// market within its staleness window (a silent venue is no reference).
    pub reference: Option<Decimal>,
    /// The asset's oracle (a perp-only hold is not the asset's): the price a
    /// chain's print follows.
    pub oracle: Option<Decimal>,
    /// Whether the venue heard the market's oracle within its staleness
    /// window: a publisher that stopped hearing its source must not vouch
    /// for the price (no heartbeat on a stale oracle).
    pub oracle_live: bool,
}

impl Reference {
    /// `market`'s row on `plane` at `now_ms`: an asset-wide held price is the
    /// reference (the scenario's present, however long ago it was set), else
    /// the live oracle, else the live mark, each only while heard within the
    /// staleness window ([`PricePlane::MAX_STALE_MS`]); the oracle is the
    /// asset's (a perp-only hold is not), live while its quote is that fresh.
    #[must_use]
    pub fn read(plane: &PricePlane, market: &str, now_ms: u64) -> Self {
        Self {
            market: market.to_string(),
            reference: reference(plane, market, now_ms),
            oracle: plane.asset_oracle(market),
            oracle_live: plane
                .stale_ms(market, now_ms)
                .is_some_and(|age| age <= PricePlane::MAX_STALE_MS),
        }
    }
}

fn reference(plane: &PricePlane, market: &str, now_ms: u64) -> Option<Decimal> {
    if let Some(held) = plane.asset_hold_oracle(market) {
        return Some(held);
    }
    let (price, age_ms) = match plane.live_oracle(market) {
        Some(oracle) => (oracle, plane.stale_ms(market, now_ms)?),
        None => (plane.live_mark(market)?, plane.mids_age_ms(now_ms)?),
    };
    (age_ms <= PricePlane::MAX_STALE_MS && price > Decimal::ZERO).then_some(price)
}

#[cfg(test)]
mod tests {
    //! What a scenario's hold, a basis move and a silent plane make of the
    //! reference.
    use super::*;
    use crate::hold::{Hold, Posture, Scope};
    use crate::plane::{PriceOverride, Quote};

    const NOW: u64 = 1_795_640_000_000;

    fn d(s: &str) -> Decimal {
        s.parse().expect("a decimal")
    }

    fn quote(price: &str) -> Quote {
        Quote {
            mark: d(price),
            oracle: d(price),
            funding: Decimal::ZERO,
        }
    }

    /// HYPE's oracle at 61.932, heard at `NOW`.
    fn hype() -> PricePlane {
        let plane = PricePlane::default();
        plane.put_quote("HYPE", quote("61.932"), NOW);
        plane
    }

    fn hold(posture: Posture, scope: Scope) -> Hold {
        Hold {
            posture,
            scope,
            since_ms: NOW,
            reason: "make price ASSET=WHYPE PCT=-10".into(),
            book: false,
        }
    }

    fn at(price: &str) -> PriceOverride {
        PriceOverride {
            mark: d(price),
            oracle: d(price),
        }
    }

    fn reference_of(plane: &PricePlane, market: &str, now: u64) -> Option<Decimal> {
        Reference::read(plane, market, now).reference
    }

    /// A scenario that holds the whole asset is the reference: its price,
    /// still the reference an hour on with the live plane long silent (the
    /// scenario's present), in either posture; handed back, the live oracle
    /// is the reference again.
    #[test]
    fn an_asset_hold_is_the_reference_until_it_is_handed_back() {
        for posture in [Posture::Owned, Posture::Market] {
            let plane = hype();
            plane.hold_price("HYPE", at("55.7388"), hold(posture, Scope::Asset), NOW);
            assert_eq!(reference_of(&plane, "HYPE", NOW), Some(d("55.7388")));
            assert_eq!(reference_of(&plane, "HYPE", NOW + 3_600_000), Some(d("55.7388")));
            plane.clear_price("HYPE", NOW + 3_600_000);
            plane.put_quote("HYPE", quote("61.5"), NOW + 3_600_000);
            assert_eq!(reference_of(&plane, "HYPE", NOW + 3_600_000), Some(d("61.5")));
        }
    }

    /// A basis move holds the perp alone: the reference stays the live
    /// market underneath (the pool is not traded toward the perp), and so
    /// does the oracle a print follows.
    #[test]
    fn a_perp_only_hold_leaves_the_reference_on_the_live_market() {
        let plane = hype();
        plane.hold_price("HYPE", at("62.427456"), hold(Posture::Market, Scope::Perp), NOW);
        assert_eq!(reference_of(&plane, "HYPE", NOW), Some(d("61.932")));
        plane.put_quote("HYPE", quote("61.0"), NOW + 2_000);
        let row = Reference::read(&plane, "HYPE", NOW + 2_000);
        assert_eq!((row.reference, row.oracle, row.oracle_live), (Some(d("61.0")), Some(d("61.0")), true));
    }

    /// A venue nobody is hearing is no reference: the last oracle ages out
    /// of the staleness window, and its row says the oracle is not live.
    #[test]
    fn a_silent_plane_is_no_reference() {
        let plane = hype();
        let stale = NOW + PricePlane::MAX_STALE_MS + 1;
        assert_eq!(reference_of(&plane, "HYPE", stale), None);
        assert!(!Reference::read(&plane, "HYPE", stale).oracle_live);
        assert_eq!(reference_of(&plane, "BTC", NOW), None, "a market the venue does not carry");
    }
}
