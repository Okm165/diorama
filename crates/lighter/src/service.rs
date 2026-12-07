//! The Lighter venue's processes, spawned into the venues process from its
//! `[venue.<name>]` row (`protocol = "lighter"`): the live source, the
//! engine's self-advance tick, the gateway on its chain and the served API.
//! The returned market is the venue's side of the process's price authority.
use crate::error::Result;
use crate::follow::{Follow, FollowPolicy};
use crate::gateway::Gateway;
use crate::market::LighterMarket;
use crate::venue::{Settings, Signatures, Venue};
use diorama_config::adapters::LighterParams;
use diorama_config::VenueRow;
use rust_decimal::Decimal;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// What the venues process hands the venue besides its own row: the shared
/// state root, memory bound, tick and timeout, and its gateway chain's fork.
#[derive(Debug, Clone)]
pub struct Shared<'a> {
    pub state_dir: &'a Path,
    pub terminal_orders: usize,
    pub tick: Duration,
    pub rpc_timeout: Duration,
    /// The gateway chain's fork (its `[chains]` row's `rpc`).
    pub gateway_rpc: &'a str,
}

/// The running venue.
pub struct Running {
    pub market: Arc<LighterMarket>,
    pub venue: Arc<Venue>,
}

/// Build the venue from its section and spawn its processes (see the
/// module docs).
pub fn spawn(row: &VenueRow, params: &LighterParams, shared: &Shared<'_>) -> Result<Running> {
    let market = Arc::new(LighterMarket::load(
        shared.state_dir.join("lighter-feed.json"),
        row.source.markets.clone(),
    )?);
    let settings = Settings {
        llp: params.llp_account_index,
        batch_interval_ms: params.batch_interval_secs.saturating_mul(1000),
        terminal_orders: shared.terminal_orders,
        signatures: Signatures {
            verify: row.verify_signatures,
            chain_id: params.chain_id,
        },
    };
    let venue = Arc::new(Venue::load(shared.state_dir, market.clone(), settings)?);
    if let Some(seeded) = venue.seed_llp(params.llp_collateral_usd)? {
        tracing::info!(llp = params.llp_account_index, %seeded, "lighter: the LLP seeded with its collateral");
    }
    let policy = FollowPolicy {
        poll: Duration::from_millis(row.source.poll_interval_ms),
        depth: params.book_depth,
        impact_notional: Decimal::from(params.impact_notional_usd),
        seed: diorama_market::book::BookSeed {
            best_bps: params.book_seed.best_bps,
            step_bps: params.book_seed.step_bps,
            levels: params.book_seed.levels,
            size_usd: Decimal::from(params.book_seed.size_usd),
        },
        timeout: Duration::from_secs(row.source.timeout_secs),
    };
    tokio::spawn(Follow::new(market.clone(), row.source.rest.primary(), policy)?.run());
    spawn_tick(venue.clone(), shared.tick);
    let rpc = diorama_anvil::Rpc::new(shared.gateway_rpc, shared.rpc_timeout)?;
    let poll = Duration::from_millis(row.gateway_poll_interval_ms);
    tokio::spawn(Gateway::new(rpc, params.zklighter, venue.clone(), poll).run());
    let addr = format!("{}:{}", row.api.addr, row.api.port);
    let router = crate::api::router(venue.clone());
    tokio::spawn(async move {
        if let Err(e) = diorama_devnet::engine::serve_router::<crate::Error>("lighter api", addr, router).await {
            tracing::error!(error = %e, "lighter api stopped");
        }
    });
    tracing::info!(
        markets = %row.source.markets.join(" "),
        api = %format!("{}:{}", row.api.addr, row.api.port),
        source = %row.source.rest,
        gateway = %diorama_anvil::endpoint_label(shared.gateway_rpc),
        "lighter venue running"
    );
    Ok(Running { market, venue })
}

/// The engine's self-advance: funding, liquidations, persist.
fn spawn_tick(venue: Arc<Venue>, tick: Duration) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(tick);
        loop {
            ticker.tick().await;
            if let Err(e) = venue.tick() {
                tracing::warn!(error = %e, "lighter tick failed; will retry");
            }
        }
    });
}
