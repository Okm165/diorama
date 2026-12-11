//! The closed protocol selector's one dispatch: the unit's `[venue]`
//! `protocol` names the adapter that starts it. A further protocol is an arm
//! here and its adapter crate; nothing else in the process names one.
use crate::{Error, Result};
use diorama_config::{Protocol, Unit, VenueSection};
use diorama_market::control::VenueControl;
use std::sync::Arc;

/// A venue its adapter has started: what the control API serves, and what
/// the shutdown stops.
pub(crate) struct Started {
    /// The venue as the venue-neutral control routes drive it.
    pub control: Arc<dyn VenueControl>,
    /// The venue's own control routes (none for a protocol without any).
    pub routes: axum::Router,
    running: Running,
}

/// The adapter's own handle on its running venue.
enum Running {
    Hyperliquid(diorama_hyperliquid::service::Running),
    Lighter(diorama_lighter::service::Running),
}

/// Start the unit's venue with the adapter its protocol names.
pub(crate) fn start(cfg: &Unit, venue: &VenueSection) -> Result<Started> {
    let name = &cfg.unit.name;
    match venue.protocol {
        Protocol::Hyperliquid => {
            let mut running = diorama_hyperliquid::service::start(cfg, venue).map_err(|e| fault(name, e))?;
            Ok(Started {
                control: running.control.clone(),
                routes: std::mem::take(&mut running.routes),
                running: Running::Hyperliquid(running),
            })
        }
        Protocol::Lighter => {
            let running = diorama_lighter::service::start(cfg, venue).map_err(|e| fault(name, e))?;
            Ok(Started {
                control: running.control.clone(),
                routes: axum::Router::new(),
                running: Running::Lighter(running),
            })
        }
    }
}

impl Started {
    /// Stop the venue's API and save what it saves at shutdown.
    pub(crate) async fn stop(self, name: &str) -> Result<()> {
        match self.running {
            Running::Hyperliquid(running) => running.stop().await.map_err(|e| fault(name, e)),
            Running::Lighter(running) => {
                running.stop();
                Ok(())
            }
        }
    }
}

fn fault(venue: &str, fault: impl std::fmt::Display) -> Error {
    Error::Venue {
        venue: venue.to_string(),
        fault: fault.to_string(),
    }
}
