//! One price per asset, whichever venues list it. A scenario sets an asset's
//! price once; the authority hands that one number to every venue that lists
//! the asset (each holds its own instrument's mark, oracle and book there, in
//! its own plane) — so a crash moves an asset on every venue, and on the
//! chain feeds that follow the primary venue's asset-wide hold, coherently.
//!
//! The reach of a write follows the hold's [`Scope`]: an asset-wide hold
//! reaches every venue listing the asset; a perp-only hold (a basis move)
//! reaches one venue — the one the request names, else the primary (the
//! first registered). A request that names a venue reaches that venue alone.
//! A hand-back reaches the named venue, else every venue.
//!
//! Each venue implements [`PriceHolder`] in its adapter: how it names the
//! asset's instrument and how it holds and releases it (persisting its own
//! plane). Nothing here does IO.
use crate::hold::{Hold, Scope};
use crate::{Error, Result};
use rust_decimal::Decimal;
use std::sync::Arc;

/// One venue's side of the authority (see the module docs).
pub trait PriceHolder: Send + Sync {
    /// The venue's name, as a request names it.
    fn venue_name(&self) -> &str;

    /// The venue's instrument for `asset` (`None`: the venue does not list
    /// it).
    fn instrument_of(&self, asset: &str) -> Option<String>;

    /// The instrument's mark as the venue serves it now.
    fn instrument_mark(&self, instrument: &str) -> Option<Decimal>;

    /// Hold the instrument's mark and oracle at `price`, its book moved by
    /// the same ratio, with the hold's provenance.
    fn hold_at(&self, instrument: &str, price: Decimal, hold: Hold) -> Result<()>;

    /// Hand the instrument's price and the book it moved back to the live
    /// source.
    fn hand_back(&self, instrument: &str) -> Result<()>;

    /// Whether the instrument is served as scenario-owned.
    fn instrument_owned(&self, instrument: &str) -> bool;
}

/// Every venue's holder, the primary first. A clone holds the same venues.
#[derive(Clone)]
pub struct PriceAuthority {
    holders: Vec<Arc<dyn PriceHolder>>,
}

/// One instrument a write reached.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Reached {
    pub venue: String,
    pub instrument: String,
}

impl PriceAuthority {
    /// An authority over the primary venue alone.
    pub fn new(primary: Arc<dyn PriceHolder>) -> Self {
        Self {
            holders: vec![primary],
        }
    }

    /// One more venue (after the primary).
    #[must_use]
    pub fn with(mut self, holder: Arc<dyn PriceHolder>) -> Self {
        self.holders.push(holder);
        self
    }

    /// The venue a request names, else the primary.
    pub fn target(&self, venue: Option<&str>) -> Result<&dyn PriceHolder> {
        let Some(name) = venue else {
            return Ok(self.holders[0].as_ref());
        };
        self.holders
            .iter()
            .find(|holder| holder.venue_name() == name)
            .map(AsRef::as_ref)
            .ok_or_else(|| Error::bad_request(format!("no venue named `{name}`")))
    }

    /// The target venue's instrument for `asset` and its mark: what a move
    /// by a percentage applies to. `NoMarket` when the target does not list
    /// the asset or serves no mark for it.
    pub fn reference(&self, asset: &str, venue: Option<&str>) -> Result<(String, Decimal)> {
        let holder = self.target(venue)?;
        let no_market = || Error::NoMarket {
            coin: asset.to_string(),
        };
        let instrument = holder.instrument_of(asset).ok_or_else(no_market)?;
        let mark = holder.instrument_mark(&instrument).ok_or_else(no_market)?;
        Ok((instrument, mark))
    }

    /// Hold `asset` at `price` on every venue the hold reaches (a venue that
    /// does not list the asset is skipped; the caller has read the target's
    /// [`Self::reference`]).
    pub fn hold(&self, asset: &str, price: Decimal, hold: &Hold, venue: Option<&str>) -> Result<Vec<Reached>> {
        let mut reached = Vec::new();
        for (holder, instrument) in self.reach(asset, hold.scope, venue)? {
            holder.hold_at(&instrument, price, hold.clone())?;
            reached.push(Reached {
                venue: holder.venue_name().to_string(),
                instrument,
            });
        }
        Ok(reached)
    }

    /// Hand `asset` back on the named venue, else on every venue that lists
    /// it.
    pub fn hand_back(&self, asset: &str, venue: Option<&str>) -> Result<Vec<Reached>> {
        let mut reached = Vec::new();
        for (holder, instrument) in self.reach(asset, Scope::Asset, venue)? {
            holder.hand_back(&instrument)?;
            reached.push(Reached {
                venue: holder.venue_name().to_string(),
                instrument,
            });
        }
        Ok(reached)
    }

    /// The holders a write about `asset` reaches, with their instruments.
    fn reach(&self, asset: &str, scope: Scope, venue: Option<&str>) -> Result<Vec<(&dyn PriceHolder, String)>> {
        let holders: Vec<&dyn PriceHolder> = match (venue, scope) {
            (Some(_), _) | (None, Scope::Perp) => vec![self.target(venue)?],
            (None, Scope::Asset) => self.holders.iter().map(AsRef::as_ref).collect(),
        };
        Ok(holders
            .into_iter()
            .filter_map(|holder| holder.instrument_of(asset).map(|instrument| (holder, instrument)))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plane::{PriceOverride, PricePlane, Quote};
    use std::collections::BTreeMap;

    /// A venue that lists some assets under its own names.
    struct Venue {
        name: &'static str,
        names: BTreeMap<&'static str, &'static str>,
        plane: PricePlane,
    }

    impl Venue {
        fn new(name: &'static str, names: &[(&'static str, &'static str)], mark: &str) -> Arc<Self> {
            let plane = PricePlane::default();
            for (_, instrument) in names {
                let px: Decimal = mark.parse().unwrap();
                plane.put_quote(instrument, Quote { mark: px, oracle: px, funding: Decimal::ZERO }, 1);
            }
            Arc::new(Self {
                name,
                names: names.iter().copied().collect(),
                plane,
            })
        }
    }

    impl PriceHolder for Venue {
        fn venue_name(&self) -> &str {
            self.name
        }
        fn instrument_of(&self, asset: &str) -> Option<String> {
            self.names.get(asset).map(|name| (*name).to_string())
        }
        fn instrument_mark(&self, instrument: &str) -> Option<Decimal> {
            self.plane.mark(instrument)
        }
        fn hold_at(&self, instrument: &str, price: Decimal, hold: Hold) -> Result<()> {
            self.plane.hold_price(instrument, PriceOverride { mark: price, oracle: price }, hold, 1);
            Ok(())
        }
        fn hand_back(&self, instrument: &str) -> Result<()> {
            self.plane.clear_price(instrument, 1);
            Ok(())
        }
        fn instrument_owned(&self, instrument: &str) -> bool {
            self.plane.market_is_owned(instrument, 1)
        }
    }

    fn hold(scope: Scope) -> Hold {
        Hold {
            scope,
            ..Hold::owned("test", 1)
        }
    }

    /// An asset-wide hold puts the one price on every venue that lists the
    /// asset, each under its own instrument name; a perp hold or a named
    /// venue reaches one venue; a hand-back releases every venue.
    #[test]
    fn one_price_reaches_every_venue_that_lists_the_asset() {
        let primary = Venue::new("hyperliquid", &[("ETH", "ETH"), ("HYPE", "HYPE")], "100");
        let second = Venue::new("lighter", &[("ETH", "ETH-PERP")], "101");
        let authority = PriceAuthority::new(primary.clone()).with(second.clone());
        let px: Decimal = "80".parse().unwrap();
        let reached = authority.hold("ETH", px, &hold(Scope::Asset), None).unwrap();
        assert_eq!(reached.len(), 2);
        assert_eq!(primary.instrument_mark("ETH"), Some(px));
        assert_eq!(second.instrument_mark("ETH-PERP"), Some(px), "the same number, under the venue's name");
        // HYPE is the primary's alone: the second venue is skipped.
        assert_eq!(authority.hold("HYPE", px, &hold(Scope::Asset), None).unwrap().len(), 1);
        authority.hand_back("ETH", None).unwrap();
        assert_eq!(second.instrument_mark("ETH-PERP"), Some("101".parse().unwrap()));
        // A basis move reaches the primary only; a named venue, that one.
        authority.hold("ETH", px, &hold(Scope::Perp), None).unwrap();
        assert!(primary.instrument_owned("ETH") && !second.instrument_owned("ETH-PERP"));
        authority.hold("ETH", px, &hold(Scope::Perp), Some("lighter")).unwrap();
        assert!(second.instrument_owned("ETH-PERP"));
        authority.hand_back("ETH", Some("lighter")).unwrap();
        assert!(primary.instrument_owned("ETH") && !second.instrument_owned("ETH-PERP"));
    }

    /// The target venue must list the asset and price it; an unknown venue
    /// is refused by name.
    #[test]
    fn the_target_must_price_the_asset() {
        let primary = Venue::new("hyperliquid", &[("ETH", "ETH")], "100");
        let authority = PriceAuthority::new(primary);
        let px: Decimal = "80".parse().unwrap();
        assert!(matches!(authority.reference("SOL", None), Err(Error::NoMarket { .. })));
        assert!(authority.hold("ETH", px, &hold(Scope::Asset), Some("lighter")).is_err());
        assert_eq!(authority.reference("ETH", None).unwrap(), ("ETH".to_string(), "100".parse().unwrap()));
    }
}
