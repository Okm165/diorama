//! The closed protocol selector's one dispatch: a `[venue.<name>]` row's
//! `protocol` names the adapter that starts it. A further protocol is an arm
//! here and its adapter crate; nothing else in the process names one.
use crate::{Error, Result};
use diorama_config::{Protocol, Unit, VenueRow, Venues};
use diorama_market::authority::{PriceAuthority, PriceHolder};
use std::sync::Arc;
use std::time::Duration;

/// A venue its adapter has started: its side of the price authority, and
/// what remains to serve once every venue's side is known.
pub(crate) enum Started {
    /// Built, serving once handed the process's authority.
    Hyperliquid(Box<diorama_hyperliquid::service::Opened>),
    /// Already serving; its price holder is all it shares.
    Lighter(Arc<dyn PriceHolder>),
}

/// A serving venue the process stops at shutdown.
pub(crate) struct Serving(diorama_hyperliquid::service::Running);

impl Serving {
    pub(crate) fn stop(self) -> Result<()> {
        self.0.stop().map_err(|e| fault("hyperliquid", e))
    }
}

/// Start the row `name` with the adapter its protocol names.
pub(crate) fn start(cfg: &Unit, venues: &Venues, name: &str, row: &VenueRow) -> Result<Started> {
    match row.protocol {
        Protocol::Hyperliquid => diorama_hyperliquid::service::open(cfg, &venues.process, name, row)
            .map(|opened| Started::Hyperliquid(Box::new(opened)))
            .map_err(|e| fault(name, e)),
        Protocol::Lighter => {
            let params = row.adapter(name).map_err(|e| fault(name, e))?;
            let gateway = cfg.chain_row(&row.gateway)?;
            let shared = diorama_lighter::service::Shared {
                state_dir: &venues.process.state_dir,
                terminal_orders: venues.process.terminal_orders,
                tick: Duration::from_millis(venues.process.tick_interval_ms),
                rpc_timeout: Duration::from_secs(venues.process.rpc_timeout_secs),
                gateway_rpc: &gateway.rpc,
            };
            diorama_lighter::service::spawn(row, &params, &shared)
                .map(|running| Started::Lighter(running.market))
                .map_err(|e| fault(name, e))
        }
    }
}

impl Started {
    /// The venue's side of the process's price authority.
    pub(crate) fn holder(&self) -> Arc<dyn PriceHolder> {
        match self {
            Started::Hyperliquid(opened) => opened.holder(),
            Started::Lighter(holder) => holder.clone(),
        }
    }

    /// Serve what is not serving yet, over the process's authority. The
    /// control API and the pool keeper's rows ride the venue whose routes
    /// carry them.
    pub(crate) fn serve(self, cfg: &Unit, authority: &PriceAuthority, venues: &Venues) -> Result<Option<Serving>> {
        match self {
            Started::Hyperliquid(opened) => opened
                .serve(cfg, authority.clone(), venues.pools.as_ref(), &venues.process.control)
                .map(|running| Some(Serving(running)))
                .map_err(|e| fault("hyperliquid", e)),
            Started::Lighter(_) => Ok(None),
        }
    }
}

fn fault(venue: &str, fault: impl std::fmt::Display) -> Error {
    Error::Venue {
        venue: venue.to_string(),
        fault: fault.to_string(),
    }
}
