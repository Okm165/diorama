//! `diorama-pools` — the pool keeper: every chain's pools and prints kept at
//! the venues' reference prices.
//!
//! A pool on a fork is the fork pin's state plus the devnet's own swaps, and a
//! print an aggregator nobody else writes; with nobody trading the difference
//! both walk away from the venues' price. The keeper is that trader and that
//! publisher:
//!
//! - the arbitrageur (`arbitrage`): one lane per chain the scenario table
//!   declares pools on, trading each pool back inside its own fee band around
//!   its reference, through that chain's own fork and engine admin (its
//!   `[chains]` row);
//! - the prints (`print_sync`): the chain's prints stepped toward a venue's
//!   oracle through that chain's engine;
//! - the reference prices (`prices`): read from the control API of the venue
//!   each row names (`GET /control/references`; each venue its own pod,
//!   `[pools.venues]` its address) before each pass — never from a venue's
//!   own wire, so the keeper speaks no venue protocol;
//! - the control API (`api`): status, the scenario verb's step and pass, holds.
mod api;
mod arbitrage;
mod error;
mod prices;
mod print_sync;

pub use error::{Error, Result};

use diorama_config::{boot, PoolsSection, Unit};
use std::sync::Arc;
use std::time::Duration;

/// Wall-clock milliseconds: the shared definition, bound once here.
use diorama_config::boot::now_ms;

/// The keeper's entry: load its unit, start every chain's lane and the prints
/// over the venues' reference prices, serve the control API until the
/// shutdown signal.
pub async fn main_entry(args: Vec<String>) -> Result<()> {
    boot::init_logging();
    let config = boot::service_config_or_exit(&args);
    let (mut cfg, _) = Unit::inspect(&config)?;
    let pools = cfg.take_pools()?;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(pools.admin_timeout_secs))
        .build()?;
    let prices = Arc::new(prices::Prices::served(&pools.venues, http.clone()));
    let arbitrageurs = Arc::new(lanes(&cfg, &pools, &prices, &http)?);
    tracing::info!(
        kept = %arbitrageurs.kept().join(" "),
        venues = %pools.venues.keys().cloned().collect::<Vec<_>>().join(" "),
        "pools: keeping the scenario table's pools on every chain at the venues' reference prices (inside each pool's own fee band)"
    );
    let mut tasks = arbitrageurs.spawn();
    tasks.push(tokio::spawn(api::deadlines(arbitrageurs.clone())));
    let chain = cfg.chain_row(&pools.print_sync.chain)?;
    tasks.push(print_sync::spawn(
        &pools.print_sync,
        chain,
        Duration::from_secs(pools.rpc_timeout_secs),
        &prices,
        http,
    ));
    let addr = format!("{}:{}", pools.control.addr, pools.control.port);
    tasks.push(tokio::spawn(async move {
        if let Err(error) = diorama_devnet::engine::serve_router::<Error>(
            "pool keeper control api",
            diorama_config::served::Requests::Control,
            addr,
            api::router(arbitrageurs),
        ).await {
            tracing::error!(error = %error, "pool keeper control api exited");
        }
    }));
    diorama_devnet::engine::supervise(tasks).await;
    Ok(())
}

/// One lane per chain the scenario table declares pools on, each reaching its
/// chain through its `[chains]` row (by the real id the table keys it by). A
/// chain with pools and no row is a boot error: a declared writer that cannot
/// write must not start as if it could.
fn lanes(
    cfg: &Unit,
    pools: &PoolsSection,
    prices: &Arc<prices::Prices>,
    http: &reqwest::Client,
) -> Result<arbitrage::Arbitrageurs> {
    let table = diorama_config::ScenarioTable::load(&pools.scenario)?;
    if table.pools().iter().any(|pool| !pools.venues.contains_key(&pool.reference.venue)) {
        return Err(Error::NotConfigured {
            what: "a [pools.venues] address for every venue the scenario table holds a pool to",
        });
    }
    let mut lanes = Vec::new();
    for (id, declared) in table.pool_chains() {
        let row = id
            .parse()
            .ok()
            .and_then(|id| cfg.chain_by_id(id))
            .map(|(_, row)| row)
            .ok_or(Error::NotConfigured {
                what: "a [chains] row for every chain the scenario table declares pools on",
            })?;
        let rpc = diorama_anvil::Rpc::new(&row.rpc, Duration::from_secs(pools.rpc_timeout_secs))?;
        let chain = Arc::new(arbitrage::AnvilChain::new(rpc, http.clone(), &row.admin, declared));
        if let Some(lane) = arbitrage::Arbitrageur::from_table(&table, (id, chain), prices.clone()) {
            lanes.push(Arc::new(lane));
        }
    }
    arbitrage::Arbitrageurs::new(lanes).ok_or(Error::NotConfigured {
        what: "a pool on any chain (the scenario table declares none)",
    })
}
