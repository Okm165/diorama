//! `diorama-venues` — the venue process: one venue unit's `[venue]` started
//! by its protocol's adapter over the shared market core, one pod per venue.
//!
//! The process reads only its own unit: the `protocol` names the adapter
//! (`diorama-hyperliquid`, `diorama-lighter`), the `gateway` the chain its
//! cash crosses. The adapter serves the venue's wire on the API port; the
//! process serves the control API (`control`): the venue-neutral routes over
//! the adapter's `VenueControl`, with the venue's own control routes merged
//! in. Nothing in one venue's pod serves another venue, and nothing here
//! names a venue beyond the closed protocol selector (`adapters`).
mod adapters;
mod clock;
mod control;

use diorama_config::{boot, Unit};
use std::time::Duration;

/// What can stop the process from starting.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Config(#[from] diorama_config::ConfigError),
    /// The venue's adapter could not start it (the unit's name and the
    /// adapter's own fault).
    #[error("venue `{venue}`: {fault}")]
    Venue { venue: String, fault: String },
    #[error("the engine admin client: {0}")]
    Client(#[from] reqwest::Error),
    #[error(transparent)]
    Shell(#[from] diorama_devnet::engine::ShellFault),
    /// The run book in the state directory could not be read.
    #[error(transparent)]
    Runs(#[from] diorama_devnet::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// The process's entry: load the unit, start its venue, serve the control
/// API until the shutdown signal.
pub async fn main_entry(args: Vec<String>) -> Result<()> {
    boot::init_logging();
    let config = boot::service_config_or_exit(&args);
    let mut cfg = load(&config)?;
    let venue = cfg.take_venue()?;
    let name = cfg.unit.name.clone();
    let started = adapters::start(&cfg, &venue)?;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(venue.admin_timeout_secs))
        .build()?;
    let control = std::sync::Arc::new(control::Control {
        venue: started.control.clone(),
        gateway_admin: cfg.chain_row(&venue.gateway)?.admin.clone(),
        http,
        runs: diorama_devnet::runs::RunBook::open(Some(venue.state_dir.join("runs.jsonl")))?,
    });
    let mut tasks = vec![tokio::spawn(control::runs::deadlines(control.clone()))];
    if !venue.clock.is_empty() {
        let chains = venue
            .clock
            .iter()
            .map(|chain| Ok((chain.clone(), cfg.chain_row(chain)?.admin.clone())))
            .collect::<Result<Vec<_>>>()?;
        tasks.push(tokio::spawn(clock::run(started.control.clone(), chains, control.http.clone(), Duration::from_secs(1))));
    }
    let router = control::router(control, cfg.unit.controls).merge(started.routes.clone());
    let addr = format!("{}:{}", venue.control.addr, venue.control.port);
    tasks.push(tokio::spawn(async move {
        if let Err(error) = diorama_devnet::engine::serve_router::<Error>("venue control api", diorama_config::served::Requests::Control, addr, router).await {
            tracing::error!(error = %error, "venue control api exited");
        }
    }));
    tracing::info!(venue = %name, protocol = ?venue.protocol, gateway = %venue.gateway, "venue running");
    diorama_devnet::engine::supervise(tasks).await;
    started.stop(&name).await
}

/// Load the unit and require this pod's wiring to be resolved: the venue's
/// upstream and its state root.
fn load(config: &std::path::Path) -> Result<Unit> {
    let (cfg, unresolved) = Unit::inspect(config)?;
    let mut values: Vec<String> = Vec::new();
    if let Some(venue) = &cfg.venue {
        values.push(venue.state_dir.to_string_lossy().to_string());
        values.extend(venue.source.rest.iter().map(str::to_string));
        values.extend(venue.source.ws.iter().map(str::to_string));
    }
    let values: Vec<&str> = values.iter().map(String::as_str).collect();
    diorama_config::require_resolved_logged("venue wiring", &values, &unresolved)?;
    Ok(cfg)
}
