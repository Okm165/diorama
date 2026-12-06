//! The Lighter venue's processes, spawned into the simulator's runtime from
//! its `[services.venue_sim.lighter]` section: the live source, the
//! engine's self-advance tick, the Ethereum gateway (when the fork is
//! configured) and the served API. The returned market is the venue's side
//! of the process's price authority.
use crate::error::Result;
use crate::follow::{Follow, FollowPolicy};
use crate::gateway::Gateway;
use crate::market::LighterMarket;
use crate::venue::{Settings, Signatures, Venue};
use diorama_config::LighterSection;
use rust_decimal::Decimal;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// What the simulator hands the venue besides its own section.
#[derive(Debug, Clone)]
pub struct Shared<'a> {
    pub state_dir: &'a Path,
    pub terminal_orders: usize,
    pub tick: Duration,
    pub rpc_timeout: Duration,
}

/// The running venue.
pub struct Running {
    pub market: Arc<LighterMarket>,
    pub venue: Arc<Venue>,
}

/// Build the venue from its section and spawn its processes (see the
/// module docs).
pub fn spawn(section: &LighterSection, shared: &Shared<'_>) -> Result<Running> {
    let market = Arc::new(LighterMarket::load(
        shared.state_dir.join("lighter-feed.json"),
        section.source.markets.clone(),
    )?);
    let settings = Settings {
        llp: section.llp_account_index,
        batch_interval_ms: section.batch_interval_secs.saturating_mul(1000),
        terminal_orders: shared.terminal_orders,
        signatures: Signatures {
            verify: section.verify_signatures,
            chain_id: section.chain_id,
        },
    };
    let venue = Arc::new(Venue::load(shared.state_dir, market.clone(), settings)?);
    if let Some(seeded) = venue.seed_llp(section.llp_collateral_usd)? {
        tracing::info!(llp = section.llp_account_index, %seeded, "lighter: the LLP seeded with its collateral");
    }
    let policy = FollowPolicy {
        poll: Duration::from_millis(section.source.poll_interval_ms),
        depth: section.book_depth,
        impact_notional: Decimal::from(section.impact_notional_usd),
        seed: diorama_market::book::BookSeed {
            best_bps: section.book_seed.best_bps,
            step_bps: section.book_seed.step_bps,
            levels: section.book_seed.levels,
            size_usd: Decimal::from(section.book_seed.size_usd),
        },
        timeout: Duration::from_secs(section.source.timeout_secs),
    };
    tokio::spawn(Follow::new(market.clone(), section.source.rest.primary(), policy)?.run());
    spawn_tick(venue.clone(), shared.tick);
    spawn_gateway(section, &venue, shared.rpc_timeout)?;
    let addr = format!("{}:{}", section.api.addr, section.api.port);
    let router = crate::api::router(venue.clone());
    tokio::spawn(async move {
        if let Err(e) = diorama_devnet::engine::serve_router::<crate::Error>("lighter api", addr, router).await {
            tracing::error!(error = %e, "lighter api stopped");
        }
    });
    tracing::info!(
        markets = %section.source.markets.join(" "),
        api = %format!("{}:{}", section.api.addr, section.api.port),
        source = %section.source.rest,
        gateway = section.ethereum_url.is_some(),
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

/// The gateway, when the Ethereum fork is configured.
fn spawn_gateway(section: &LighterSection, venue: &Arc<Venue>, timeout: Duration) -> Result<()> {
    let Some(url) = &section.ethereum_url else {
        tracing::warn!("services.venue_sim.lighter.ethereum_url is not set: no Lighter deposits or withdrawals");
        return Ok(());
    };
    let rpc = diorama_anvil::Rpc::new(url, timeout)?;
    let poll = Duration::from_millis(section.gateway_poll_interval_ms);
    tokio::spawn(Gateway::new(rpc, section.zklighter, venue.clone(), poll).run());
    Ok(())
}
