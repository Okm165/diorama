//! Lighter as its process's control API drives it
//! (`diorama_market::control::VenueControl`): a scenario's hold on a listed
//! market (mark, index and book together), the probes over the engine and the
//! listing, and the account routes Lighter has no such thing for.
//!
//! Lighter's accounts hold only what its gateway credited (a
//! `ZkLighter.deposit` on the fork, keyed by the account index its L1 address
//! owns), so the mirror deals nothing into them and blanks none: `deal` and
//! `reset` are refused with that reason, never answered as a success.
use crate::market::core;
use crate::venue::Venue;
use diorama_market::control::VenueControl;
use diorama_market::hold::Hold;
use diorama_market::market::Market as _;
use diorama_market::plane::PricePlane;
use diorama_market::{Error, Result};
use rust_decimal::Decimal;

/// Why the account routes are refused (see the module docs).
const DEPOSITS_ONLY: &str = "a deal or a reset on Lighter (its accounts hold only its gateway's deposits)";

impl VenueControl for Venue {
    fn plane(&self) -> &PricePlane {
        self.market.plane()
    }

    fn instrument_of(&self, asset: &str) -> Option<String> {
        self.market.instrument_of(asset)
    }

    fn hold_at(&self, instrument: &str, price: Decimal, hold: Hold) -> Result<()> {
        self.market.hold_moved(instrument, price, hold).map_err(|e| core(&e))
    }

    fn hand_back(&self, instrument: &str) -> Result<()> {
        self.market.release(instrument).map_err(|e| core(&e))
    }

    fn live(&self) -> Result<()> {
        if self.sim.is_poisoned() {
            return Err(Error::Poisoned {
                what: "the simulated accounts",
            });
        }
        Ok(())
    }

    /// Serving once the listing has landed: before it, no market has a
    /// registry to price an order against.
    fn ready(&self) -> Result<()> {
        VenueControl::live(self)?;
        self.market.listing().map(drop).ok_or(Error::Warming)
    }

    /// The process exports no series of its own yet: an empty exposition.
    fn metrics(&self) -> String {
        String::new()
    }

    fn deal(&self, _request: serde_json::Value) -> Result<serde_json::Value> {
        Err(Error::NotConfigured { what: DEPOSITS_ONLY })
    }

    fn reset(&self, _dry_run: bool) -> Result<u64> {
        Err(Error::NotConfigured { what: DEPOSITS_ONLY })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hold on a listed market moves it and the hand-back releases it; a
    /// market Lighter does not list is no instrument here; the account routes
    /// are refused, never a silent success.
    #[test]
    fn a_listed_market_is_held_and_the_account_routes_are_refused() {
        let venue = crate::venue::tests::venue();
        assert_eq!(venue.instrument_of("ETH").as_deref(), Some("ETH"));
        assert_eq!(venue.instrument_of("HYPE"), None);
        venue.hold_at("ETH", Decimal::from(80), Hold::owned("test", 1)).unwrap();
        assert_eq!(venue.plane().mark("ETH"), Some(Decimal::from(80)));
        assert!(venue.plane().market_is_owned("ETH", crate::now_ms()));
        venue.hand_back("ETH").unwrap();
        assert!(!venue.plane().market_is_owned("ETH", crate::now_ms()));
        assert!(matches!(venue.deal(serde_json::json!({})), Err(Error::NotConfigured { .. })));
        assert!(matches!(venue.reset(true), Err(Error::NotConfigured { .. })));
    }
}
