//! `diorama-venues` — the venues process: every `[venue.<name>]` row of its
//! unit started by its protocol's adapter, over the shared market core and
//! one price authority.
//!
//! The rows are peers: each is opened by the adapter its `protocol` names
//! (`diorama-hyperliquid`, `diorama-lighter`), each hands back its side of
//! the price authority, and the authority holds them in the unit's order
//! (`[venues] primary` first). Nothing here names a venue beyond the closed
//! protocol selector; a further protocol is an arm here and its adapter.
//!
//! The control API is the process's (`[venues.control]`); it is served by the
//! adapter whose routes it carries today (Hyperliquid's account controls and
//! the price controls over every venue).
mod adapters;

use diorama_config::{boot, Unit};
use diorama_market::authority::{PriceAuthority, PriceHolder};
use std::collections::BTreeMap;
use std::sync::Arc;

/// What can stop the process from starting.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Config(#[from] diorama_config::ConfigError),
    /// A venue's adapter could not start it (the row's name and the
    /// adapter's own fault).
    #[error("venue `{venue}`: {fault}")]
    Venue { venue: String, fault: String },
    #[error("the venues unit has no {what}")]
    Missing { what: String },
}

pub type Result<T> = std::result::Result<T, Error>;

/// The process's entry: load the unit, open every venue, serve them over one
/// price authority until the shutdown signal.
pub async fn main_entry(args: Vec<String>) -> Result<()> {
    boot::init_logging();
    let config = boot::service_config_or_exit(&args);
    let mut cfg = load(&config)?;
    let venues = cfg.take_venues()?;
    let mut holders: BTreeMap<String, Arc<dyn PriceHolder>> = BTreeMap::new();
    let mut waiting = Vec::new();
    for (name, row) in &venues.rows {
        let started = adapters::start(&cfg, &venues, name, row)?;
        holders.insert(name.clone(), started.holder());
        waiting.push(started);
    }
    let authority = authority(&venues.process.primary, holders)?;
    let mut serving = Vec::new();
    for started in waiting {
        serving.extend(started.serve(&cfg, &authority, &venues)?);
    }
    tracing::info!(venues = %venues.rows.keys().cloned().collect::<Vec<_>>().join(" "), "venues running");
    boot::shutdown_signal().await;
    tracing::info!("shutdown signal received");
    for running in serving {
        running.stop()?;
    }
    Ok(())
}

/// The price authority over every venue: the primary row first, then the
/// others by name.
fn authority(primary: &str, mut holders: BTreeMap<String, Arc<dyn PriceHolder>>) -> Result<PriceAuthority> {
    let first = holders.remove(primary).ok_or_else(|| Error::Missing {
        what: format!("venue `{primary}` (venues.primary)"),
    })?;
    Ok(holders.into_values().fold(PriceAuthority::new(first), PriceAuthority::with))
}

/// Load the unit and require this pod's wiring to be resolved: every venue's
/// upstream and the state root.
fn load(config: &std::path::Path) -> Result<Unit> {
    let (cfg, unresolved) = Unit::inspect(config)?;
    let state_dir = cfg
        .venues
        .as_ref()
        .map(|venues| venues.state_dir.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut values: Vec<&str> = vec![&state_dir];
    for row in cfg.venue.values() {
        values.extend(row.source.rest.iter());
        values.extend(row.source.ws.iter());
    }
    diorama_config::require_resolved_logged("venues wiring", &values, &unresolved)?;
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use diorama_market::hold::Hold;
    use rust_decimal::Decimal;

    /// A venue that lists nothing: only its name matters to the order.
    struct Named(&'static str);

    impl PriceHolder for Named {
        fn venue_name(&self) -> &str {
            self.0
        }
        fn instrument_of(&self, _: &str) -> Option<String> {
            None
        }
        fn instrument_mark(&self, _: &str) -> Option<Decimal> {
            None
        }
        fn hold_at(&self, _: &str, _: Decimal, _: Hold) -> diorama_market::Result<()> {
            Ok(())
        }
        fn hand_back(&self, _: &str) -> diorama_market::Result<()> {
            Ok(())
        }
        fn instrument_owned(&self, _: &str) -> bool {
            false
        }
    }

    fn holders(names: &[&'static str]) -> BTreeMap<String, Arc<dyn PriceHolder>> {
        names.iter().map(|n| (n.to_string(), Arc::new(Named(n)) as Arc<dyn PriceHolder>)).collect()
    }

    /// The venues are peers: the authority's first venue is the one the unit
    /// names (`[venues] primary`), whichever protocol or name it has, and a
    /// primary that is not a row is a boot error, never a silent default.
    #[test]
    fn the_authority_holds_the_named_primary_first() {
        for primary in ["alpha", "beta"] {
            let authority = authority(primary, holders(&["alpha", "beta"])).unwrap();
            assert_eq!(authority.target(None).unwrap().venue_name(), primary);
            assert!(authority.target(Some("alpha")).is_ok() && authority.target(Some("beta")).is_ok());
        }
        assert!(matches!(authority("gamma", holders(&["alpha"])), Err(Error::Missing { .. })));
    }
}

