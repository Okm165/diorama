//! The Lighter venue's start in its venue process, from its unit's `[venue]`
//! (`protocol = "lighter"`): the live source, the engine's self-advance tick,
//! the gateway on its chain and the served API. The returned venue is what
//! the process's control API serves (`VenueControl`); Lighter has no control
//! routes of its own.
use crate::delay::DelaySource;
use crate::error::Result;
use crate::follow::{Follow, FollowPolicy};
use crate::gateway::Gateway;
use crate::market::LighterMarket;
use crate::venue::{Settings, Signatures, Venue};
use diorama_config::adapters::LighterParams;
use diorama_config::{Unit, VenueSection};
use diorama_market::control::VenueControl;
use rust_decimal::Decimal;
use std::sync::Arc;
use std::time::Duration;

/// The running venue: what its process's control API serves, and what its
/// shutdown needs.
pub struct Running {
    /// The venue as the process's venue-neutral control routes drive it.
    pub control: Arc<dyn VenueControl>,
    api: tokio::task::JoinHandle<()>,
}

impl Running {
    /// Stop the API (the engine persists on every tick).
    pub fn stop(self) {
        self.api.abort();
    }
}

/// Build the venue from its unit and spawn its processes (see the module
/// docs).
pub fn start(cfg: &Unit, row: &VenueSection) -> Result<Running> {
    let params: LighterParams = row.adapter(&cfg.unit.name).map_err(|reason| crate::Error::Config { reason })?;
    let gateway = cfg.chain_row(&row.gateway).map_err(|e| crate::Error::Config { reason: e.to_string() })?;
    let market = Arc::new(LighterMarket::load(
        row.state_dir.join("lighter-feed.json"),
        row.source.markets.clone(),
    )?);
    // The mirror moment (`[venue] clock`): from the first write on, the real
    // venue's live values wait until the followed chains have applied their
    // time (`diorama_market::moment`; the venue process's clock releases them).
    if !row.clock.is_empty() {
        diorama_market::market::Market::plane(market.as_ref()).hold_live();
    }
    let venue = Arc::new(Venue::load(&row.state_dir, market.clone(), settings(&params, row))?);
    if let Some(seeded) = venue.seed_llp(params.llp_collateral_usd)? {
        tracing::info!(llp = params.llp_account_index, %seeded, "lighter: the LLP seeded with its collateral");
    }
    let policy = follow_policy(&params, row);
    let cycle = crate::follow::cycle(row.source.markets.len(), policy.pace);
    if cycle.as_millis() >= u128::from(diorama_market::plane::PricePlane::MAX_STALE_MS) * 2 / 3 {
        tracing::warn!(
            markets = row.source.markets.len(), cycle_ms = cycle.as_millis(), budget_per_minute = params.source_requests_per_minute,
            "lighter follow: a cycle leaves a book close to the age at which orders against it are refused; follow fewer markets or raise the budget"
        );
    }
    tracing::info!(markets = row.source.markets.len(), cycle_ms = cycle.as_millis(), budget_per_minute = params.source_requests_per_minute, "lighter follow: paced to the source's request budget");
    // One meter for the upstream IP: the follow loop, the delay read and the
    // relays all spend from it (`diorama_market::meter`).
    let meter = Arc::new(diorama_market::meter::Meter::new(crate::follow::LIMITS, row.source.reserve_per_minute));
    tokio::spawn(Follow::new(market.clone(), meter.clone(), row.source.rest.primary(), policy)?.run());
    tracing::info!(
        seconds = venue.withdrawal_delay_ms() / 1000,
        source = %venue.withdrawal_delay_source(),
        "lighter: withdrawal delay in force at boot; the venue's own is read every minute"
    );
    let delay = DelaySource::new(row.source.rest.primary(), Duration::from_secs(row.source.timeout_secs), meter.clone())?;
    tokio::spawn(crate::delay::follow(venue.clone(), delay));
    spawn_tick(venue.clone(), Duration::from_millis(row.tick_interval_ms));
    // The gateway's log reads split under its chain's range (the endpoint
    // refuses a wider one, as the real one does).
    let rpc = diorama_anvil::Rpc::new_capped(&gateway.rpc, Duration::from_secs(row.rpc_timeout_secs), gateway.max_block_range)?;
    let poll = Duration::from_millis(row.gateway_poll_interval_ms);
    tokio::spawn(Gateway::new(rpc, params.zklighter, venue.clone(), poll).run());
    let api = spawn_api(row, venue.clone(), market, meter)?;
    tracing::info!(
        markets = %row.source.markets.join(" "),
        api = %format!("{}:{}", row.api.addr, row.api.port),
        source = %row.source.rest,
        gateway = %diorama_anvil::endpoint_label(&gateway.rpc),
        "lighter venue running"
    );
    Ok(Running { control: venue, api })
}

/// The venue's API: its own routes and the relay of the venue's market data
/// (`crate::relay`, spending the relays' share of the upstream's `meter`),
/// served on the row's address. IO: the listener (a spawned task).
fn spawn_api(row: &VenueSection, venue: Arc<Venue>, market: Arc<LighterMarket>, meter: Arc<diorama_market::meter::Meter>) -> Result<tokio::task::JoinHandle<()>> {
    let addr = format!("{}:{}", row.api.addr, row.api.port);
    let relay = crate::relay::Relay::new(market, row.source.rest.primary(), meter, Duration::from_secs(row.source.timeout_secs))?;
    let router = crate::api::router(venue).merge(crate::relay::router(Arc::new(relay)));
    Ok(tokio::spawn(async move {
        if let Err(e) = diorama_devnet::engine::serve_router::<crate::Error>("lighter api", diorama_config::served::Requests::Api, addr, router).await {
            tracing::error!(error = %e, "lighter api stopped");
        }
    }))
}

/// The venue's deployment figures: its LLP, its recorded withdrawal delay,
/// its memory bound and how it verifies signatures.
fn settings(params: &LighterParams, row: &VenueSection) -> Settings {
    Settings {
        llp: params.llp_account_index,
        withdrawal_delay_ms: params.withdrawal_delay_secs.saturating_mul(1000),
        terminal_orders: row.terminal_orders,
        signatures: Signatures {
            verify: row.verify_signatures,
            chain_id: params.chain_id,
        },
    }
}

/// How the live source follows the upstream: its cadence, depth, the funding
/// premium's impact notional, the seeded side of a one-sided book.
fn follow_policy(params: &LighterParams, row: &VenueSection) -> FollowPolicy {
    FollowPolicy {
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
        pace: crate::follow::pace(params.source_requests_per_minute),
    }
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
