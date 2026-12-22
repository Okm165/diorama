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

    /// Serving once the listing has landed (before it, no market has a
    /// registry to price an order against) and the plane serves the kept
    /// markets by the rule both sims judge readiness by
    /// (`PricePlane::serving`: each quoted live, the freshest within the
    /// stale window, every book live while the follower is down).
    fn ready(&self) -> Result<()> {
        VenueControl::live(self)?;
        self.market.listing().map(drop).ok_or(Error::Warming)?;
        let live = self.market.follow_metrics().is_live();
        self.plane()
            .serving(self.market.kept(), live, crate::now_ms(), PricePlane::MAX_STALE_MS)
            .map_err(|reason| Error::Venue {
                reason: format!("market plane warming up: {reason}"),
            })
    }

    /// The follower's series (`diorama_follow::metrics`: its websocket's
    /// health and the upstream IP's meter), as the Hyperliquid sim exports
    /// them.
    fn metrics(&self) -> String {
        self.market.render_follow(crate::now_ms())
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

    /// Law: the venue's `/metrics` exports the follower's series, labelled
    /// `lighter`, as the Hyperliquid sim exports its own.
    #[test]
    fn the_metrics_export_the_followers_series() {
        let venue = crate::venue::tests::venue();
        assert_eq!(venue.metrics(), "", "nothing before the source is attached");
        let meter = std::sync::Arc::new(diorama_market::meter::Meter::new(crate::follow::unit_limits(), 50));
        let source = crate::follow::RestSource::new("http://127.0.0.1:1", std::time::Duration::from_secs(1), meter, 250).unwrap();
        venue.market.attach_rest(std::sync::Arc::new(source));
        let text = venue.metrics();
        for line in ["venue_follow_ws_up{venue=\"lighter\"} 0", "venue_follow_rest_limit{venue=\"lighter\"} 60"] {
            assert!(text.contains(line), "{line} in\n{text}");
        }
    }

    /// Law: the venue is ready by the plane's rule both sims share: its kept
    /// market quoted and its book live, it serves (the follower down or
    /// not); a kept market never quoted keeps it warming, named.
    #[test]
    fn the_venue_is_ready_by_the_planes_rule() {
        let venue = crate::venue::tests::venue();
        assert!(venue.ready().is_ok(), "{:?}", venue.ready());
        let market = std::sync::Arc::new(crate::market::LighterMarket::memory(vec!["ETH".to_string(), "BTC".to_string()]));
        market.put_listing(crate::listing::tests::listing());
        crate::venue::tests::quote(&market, "100");
        let unquoted = Venue::memory(market, crate::venue::tests::settings(crate::venue::Signatures::unverified())).unwrap();
        let refused = unquoted.ready().unwrap_err().to_string();
        assert!(refused.contains("BTC: no live context"), "{refused}");
    }
}
