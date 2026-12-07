//! The simulator service's composition root (the `diorama-venue-sim` bin is the
//! shell over [`sim_entry`] — the same shell as the engines').
//!
//! Boot order: load the instance, build the market plane (REST
//! poller + WS client) and the account plane (persisted registry), then serve
//! the consumer-facing info API (8090) and the control API (8091) beside the
//! self-advance tick (the configured cadence: accrue funding, check
//! liquidations, persist when
//! something moved).
use crate::ctx::Ctx;
use crate::Result;
use crate::{driver, http};
use clap::{Parser, Subcommand};
use diorama_config::boot;
use std::sync::Arc;
use std::time::Duration;

pub async fn sim_entry(args: Vec<String>) -> crate::Result<()> {
    boot::init_logging();
    let config = boot::service_config_or_exit(&args);
    let mut cfg = load_wiring(&config)?;
    let venues = cfg.take_venues()?;
    let hl = Hyperliquid::of(&cfg, &venues)?;
    let lighter = spawn_lighter(&cfg, &venues)?;
    let Planes {
        feed,
        sim,
        cursor,
        api_client,
        ws_pool,
        bridge_metrics,
        state,
    } = build_planes(&cfg, &venues, &hl, lighter)?;

    spawn_market_plane(&feed, api_client, ws_pool, &hl.row.source);
    spawn_plane_heartbeat(
        &feed,
        &sim,
        hl.row.source.rest.primary(),
        &bridge_metrics,
        Duration::from_secs(venues.process.heartbeat_interval_secs),
    );
    spawn_bridge(&venues.process, &hl, (&sim, &cursor), &feed, &bridge_metrics)?;
    if let Some(pools) = &venues.pools {
        let chain = cfg.chain_row(&pools.print_sync.chain)?;
        crate::print_sync::spawn(&pools.print_sync, chain, &venues.process, &feed, state.http.clone());
    }
    spawn_arbitrageur(&state);
    spawn_tick(
        &sim,
        &feed,
        Duration::from_millis(venues.process.tick_interval_ms),
    );
    let (info, control) = serve(&hl.row.api, &venues.process.control, &state);
    tracing::info!(
        info = %format!("{}:{}", hl.row.api.addr, hl.row.api.port),
        control = %format!("{}:{}", venues.process.control.addr, venues.process.control.port),
        markets = hl.row.source.markets.len(),
        api = %hl.row.source.rest,
        "venue simulator listening"
    );

    boot::shutdown_signal().await;
    tracing::info!("shutdown signal received");
    info.abort();
    control.abort();
    sim.save()?;
    Ok(())
}

/// The process's Hyperliquid row (`protocol = "hyperliquid"`): its row, its
/// protocol's parameters and its gateway chain.
struct Hyperliquid {
    row: diorama_config::VenueRow,
    params: diorama_config::adapters::HyperliquidParams,
    gateway: diorama_config::ChainRow,
}

impl Hyperliquid {
    /// The one Hyperliquid row this process serves.
    fn of(cfg: &diorama_config::Unit, venues: &diorama_config::Venues) -> crate::Result<Self> {
        let mut rows = venues
            .rows
            .iter()
            .filter(|(_, row)| row.protocol == diorama_config::Protocol::Hyperliquid);
        let (Some((name, row)), None) = (rows.next(), rows.next()) else {
            return Err(crate::Error::NotConfigured {
                what: "exactly one [venue.<name>] row with protocol = \"hyperliquid\"",
            });
        };
        let params = row
            .adapter(name)
            .map_err(|reason| crate::Error::MarketFault { reason })?;
        Ok(Self {
            row: row.clone(),
            params,
            gateway: cfg.chain_row(&row.gateway)?.clone(),
        })
    }
}

/// The simulator's planes and the API state built over them.
struct Planes {
    feed: Arc<crate::feed::MarketFeed>,
    sim: Arc<crate::sim::Sim>,
    /// The bridge's cursor, saved in the engine's file with the engine.
    cursor: Arc<diorama_devnet::venue_store::ChainCursor>,
    api_client: crate::feed::rest::RestClient,
    ws_pool: diorama_anvil::EndpointPool,
    bridge_metrics: Arc<crate::bridge::metrics::BridgeMetrics>,
    state: Arc<crate::api::ApiState>,
}

/// The process's Lighter rows (`protocol = "lighter"`, at most one here):
/// each its own source, engine, API and gateway, and its side of the price
/// authority.
fn spawn_lighter(
    cfg: &diorama_config::Unit,
    venues: &diorama_config::Venues,
) -> crate::Result<Option<Arc<dyn diorama_market::authority::PriceHolder>>> {
    let Some((name, row)) = venues
        .rows
        .iter()
        .find(|(_, row)| row.protocol == diorama_config::Protocol::Lighter)
    else {
        return Ok(None);
    };
    let fault = |reason: String| crate::Error::MarketFault {
        reason: format!("the lighter venue: {reason}"),
    };
    let params = row.adapter(name).map_err(fault)?;
    let gateway = cfg.chain_row(&row.gateway)?;
    let shared = diorama_lighter::service::Shared {
        state_dir: &venues.process.state_dir,
        terminal_orders: venues.process.terminal_orders,
        tick: Duration::from_millis(venues.process.tick_interval_ms),
        rpc_timeout: Duration::from_secs(venues.process.rpc_timeout_secs),
        gateway_rpc: &gateway.rpc,
    };
    let running = diorama_lighter::service::spawn(row, &params, &shared).map_err(|e| fault(e.to_string()))?;
    Ok(Some(running.market))
}

/// Build the market/account planes and the API state from the unit's
/// endpoint specs and the Hyperliquid row; `lighter` joins the price
/// authority.
fn build_planes(
    cfg: &diorama_config::Unit,
    venues: &diorama_config::Venues,
    hl: &Hyperliquid,
    lighter: Option<Arc<dyn diorama_market::authority::PriceHolder>>,
) -> crate::Result<Planes> {
    let (process, source) = (&venues.process, &hl.row.source);
    let policy = cfg.endpoint_policy();
    let feed = Arc::new(
        crate::feed::MarketFeed::load(process.state_dir.join("feed.json"), source.markets.clone())?
            .with_spot_markets(source.spot_markets.clone()),
    );
    let engine = crate::sim::load(
        process.state_dir.join("sim.json"),
        process.terminal_orders,
        crate::hyperliquid::rules(),
    )?;
    let (sim, cursor) = (Arc::new(engine.sim), engine.cursor);
    let api_client = crate::feed::rest::RestClient::with_specs(
        cfg.endpoint_specs(source.rest.as_slice()),
        policy,
        Duration::from_secs(source.timeout_secs),
    )?;
    // The order door's on-demand book read fills a coin's gap before it fills.
    feed.attach_rest(api_client.clone());
    let ws_pool = ws_pool(cfg, source)?;
    let bridge_metrics = Arc::new(crate::bridge::metrics::BridgeMetrics::default());
    let state = Arc::new(
        crate::api::ApiState::new(
            feed.clone(),
            sim.clone(),
            api_client.clone(),
            Some(hl.gateway.admin.clone()),
            Some(bridge_metrics.clone()),
            Duration::from_secs(process.admin_timeout_secs),
            Duration::from_millis(process.tick_interval_ms),
        )?
        .with_ws_pool(ws_pool.clone())
        .with_arbitrageur(build_arbitrageur(cfg, venues, &feed)?)
        .with_venue(lighter)
        .with_signatures(hl.row.verify_signatures),
    );
    Ok(Planes {
        feed,
        sim,
        cursor,
        api_client,
        ws_pool,
        bridge_metrics,
        state,
    })
}

/// The websocket pool the market plane subscribes through: the row's `ws`,
/// which a venue whose follow subscribes must name.
fn ws_pool(cfg: &diorama_config::Unit, source: &diorama_config::VenueSource) -> crate::Result<diorama_anvil::EndpointPool> {
    if source.ws.is_empty() {
        return Err(crate::Error::NotConfigured {
            what: "the hyperliquid row's source.ws (its follow subscribes to the venue's websocket)",
        });
    }
    Ok(diorama_anvil::EndpointPool::from_specs(
        cfg.endpoint_specs(source.ws.as_slice()),
        diorama_anvil::Scheme::Ws,
        cfg.endpoint_policy(),
    )?)
}

/// The arbitrageur of the mounted scenario table's pools (`[pools]`). No
/// table, or a table with no pool, is a process without one. A table that
/// declares pools on a chain `[chains]` has no row for is a boot error: a
/// declared writer that cannot write must not start as if it could.
fn build_arbitrageur(
    cfg: &diorama_config::Unit,
    venues: &diorama_config::Venues,
    feed: &Arc<crate::feed::MarketFeed>,
) -> crate::Result<Option<Arc<crate::arbitrage::Arbitrageurs>>> {
    let Some(pools) = &venues.pools else {
        return Ok(None);
    };
    let table = diorama_config::ScenarioTable::load(&pools.scenario)?;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(venues.process.admin_timeout_secs))
        .build()?;
    let mut lanes = Vec::new();
    for (id, declared) in table.pool_chains() {
        let chain = id
            .parse()
            .ok()
            .and_then(|id| cfg.chain_by_id(id))
            .map(|(_, row)| row)
            .ok_or(crate::Error::NotConfigured {
                what: "a [chains] row for every chain the scenario table declares pools on",
            })?;
        let rpc = diorama_anvil::Rpc::new(&chain.rpc, Duration::from_secs(venues.process.rpc_timeout_secs))?;
        let chain = Arc::new(crate::arbitrage::AnvilChain::new(rpc, http.clone(), &chain.admin, declared));
        if let Some(lane) = crate::arbitrage::Arbitrageur::from_table(&table, (id, chain), feed.clone()) {
            lanes.push(Arc::new(lane));
        }
    }
    Ok(crate::arbitrage::Arbitrageurs::new(lanes).map(Arc::new))
}

/// The arbitrageur's passes, when the deployment has one.
fn spawn_arbitrageur(state: &Arc<crate::api::ApiState>) {
    let Some(arbitrageur) = &state.arbitrage else {
        return;
    };
    tracing::info!(
        kept = %arbitrageur.kept().join(" "),
        "arbitrageur: keeping the scenario table's pools on every chain at the price authority's (inside each pool's own fee band)"
    );
    arbitrageur.spawn();
}

/// Load the unit and require this pod's wiring to be resolved: every venue's
/// upstream and the state root.
fn load_wiring(config: &std::path::Path) -> crate::Result<diorama_config::Unit> {
    let (cfg, unresolved) = diorama_config::Unit::inspect(config)?;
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

/// The market plane: REST snapshots + WS pushes (both write the same cache).
fn spawn_market_plane(
    feed: &Arc<crate::feed::MarketFeed>,
    api_client: crate::feed::rest::RestClient,
    ws_pool: diorama_anvil::EndpointPool,
    source: &diorama_config::VenueSource,
) {
    let poller = crate::feed::rest::Poller::new(
        feed.clone(),
        api_client,
        Duration::from_millis(source.poll_interval_ms),
    );
    let ws = crate::feed::ws::WsClient::new(feed.clone(), ws_pool);
    tokio::spawn(poller.run());
    tokio::spawn(ws.run());
}

/// The market plane's heartbeat: one INFO line per configured interval naming
/// the live
/// market — each coin's mark and its age (the live-following visibility the
/// WS connect line alone never gives; a scripted coin's mark reads
/// `scripted`).
fn spawn_plane_heartbeat(
    feed: &Arc<crate::feed::MarketFeed>,
    sim: &Arc<crate::sim::Sim>,
    api_url: &str,
    bridge: &Arc<crate::bridge::metrics::BridgeMetrics>,
    interval: Duration,
) {
    let feed = feed.clone();
    let sim = sim.clone();
    let bridge = bridge.clone();
    let via = diorama_devnet::engine::source_host(api_url).to_string();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
            let now = crate::now_ms();
            let coins: Vec<String> = feed
                .markets
                .iter()
                .map(|c| match (feed.mark(c), feed.stale_ms(c, now)) {
                    (Some(m), age) => format!(
                        "{c}={m}@{}",
                        age.map(|a| format!("{a}ms"))
                            .unwrap_or_else(|| "scripted".to_string())
                    ),
                    _ => format!("{c}=-"),
                })
                .collect();
            // The account plane beside the market plane: the registered
            // accounts, the scenario-owned book levels, and the identity
            // violations (any nonzero value is a construction regression).
            tracing::info!(
                coins = %coins.join(" "),
                via = %via,
                // The chain side beside the market: how old V's newest block
                // is (V mines one a second). The bridge's block lag read 0
                // through a 198 s stall (measured 2026-11-25 13:51-13:53Z):
                // it is caught up to a chain that is not moving.
                v_head_age_s = %bridge
                    .head_age_s(now)
                    .map_or_else(|| "-".to_owned(), |s| s.to_string()),
                v_bridge_lag = bridge.lag_blocks(),
                accounts = sim.metrics.accounts.load(std::sync::atomic::Ordering::Relaxed),
                owned_levels = feed.owned_levels(),
                identity_violations = sim
                    .metrics
                    .identity_violations
                    .load(std::sync::atomic::Ordering::Relaxed),
                "market plane live"
            );
        }
    });
}

/// The Core↔EVM bridge on the gateway chain: system-address credits and
/// CoreWriter actions become sim state.
fn spawn_bridge(
    process: &diorama_config::VenuesSection,
    hl: &Hyperliquid,
    (sim, cursor): (&Arc<crate::sim::Sim>, &Arc<diorama_devnet::venue_store::ChainCursor>),
    feed: &Arc<crate::feed::MarketFeed>,
    metrics: &Arc<crate::bridge::metrics::BridgeMetrics>,
) -> crate::Result<()> {
    let rpc = diorama_anvil::Rpc::new(&hl.gateway.rpc, Duration::from_secs(process.rpc_timeout_secs))?;
    let bridge = crate::bridge::Bridge::new(
        rpc,
        (sim.clone(), cursor.clone()),
        feed.clone(),
        metrics.clone(),
        crate::bridge::BridgePolicy {
            poll: Duration::from_millis(hl.row.gateway_poll_interval_ms),
            system_gas_stipend: hl.params.system_gas_stipend_wei,
        },
    );
    tokio::spawn(bridge.run());
    Ok(())
}

/// The account plane's self-advance tick: funding + liquidations + persist.
fn spawn_tick(sim: &Arc<crate::sim::Sim>, feed: &Arc<crate::feed::MarketFeed>, tick: Duration) {
    let tick_feed = feed.clone();
    let tick_sim = sim.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(tick);
        loop {
            ticker.tick().await;
            // A coin an account holds or rests an order on keeps its book
            // wanted: the poller refreshes it however long it sits idle.
            match tick_sim.held_coins() {
                Ok(coins) => tick_feed.want_books(coins.iter().map(String::as_str)),
                Err(e) => {
                    tracing::warn!(error = %e, "held coins unavailable; books not kept wanted");
                }
            }
            if let Err(e) = tick_sim.evaluate(&tick_feed) {
                tracing::warn!(error = %e, "sim tick failed; will retry");
            }
        }
    });
}

/// Serve the two listeners: the info API the consumer reads, the control API the
/// harness drives. The handles are the shutdown tail's.
fn serve(
    info: &diorama_config::HttpSection,
    control: &diorama_config::HttpSection,
    state: &Arc<crate::api::ApiState>,
) -> (
    tokio::task::JoinHandle<crate::Result<()>>,
    tokio::task::JoinHandle<crate::Result<()>>,
) {
    let info_addr = format!("{}:{}", info.addr, info.port);
    let control_addr = format!("{}:{}", control.addr, control.port);
    let info = tokio::spawn(crate::api::serve(
        info_addr,
        crate::api::info_router(state.clone()),
    ));
    let control = tokio::spawn(crate::api::serve(
        control_addr,
        crate::api::control_router(state.clone()),
    ));
    (info, control)
}

// ---- the engine entry -----------------------------------------------------

/// The Venue Mirror engine's CLI.
#[derive(Parser)]
#[command(name = "diorama-venue-engine", version, about)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

/// The subcommands: `run` | `selftest` (the same shape as the mainnet
/// engine's, minus `rewind` — the venue's journal holds only the engine's own
/// writes, so a parent-diff rewind is not a venue operation).
#[derive(Subcommand)]
enum Cmd {
    /// Run the engine loops and the HTTP API.
    Run {
        #[arg(long, default_value = diorama_config::boot::DEFAULT_UNIT_PATH)]
        config: std::path::PathBuf,
    },
    /// Run the forwarder anvil V forks through (bounded attempts, failover
    /// between the instance's fork sources).
    ForkSource {
        #[arg(long, default_value = diorama_config::boot::DEFAULT_UNIT_PATH)]
        config: std::path::PathBuf,
    },
    /// Write the unit's anvil start values to a file the anvil pod sources.
    AnvilEnv {
        #[arg(long, default_value = diorama_config::boot::DEFAULT_UNIT_PATH)]
        config: std::path::PathBuf,
        #[arg(long)]
        out: std::path::PathBuf,
    },
    /// End-to-end self test against a public RPC + one scratch Anvil fork.
    Selftest {
        #[arg(long)]
        rpc: String,
        #[arg(long)]
        target_rpc: String,
        #[arg(long, default_value = diorama_config::boot::DEFAULT_UNIT_PATH)]
        config: std::path::PathBuf,
        /// Minimum windows to compose (the run continues until a window
        /// composes a change).
        #[arg(long, default_value_t = 5)]
        windows: u64,
        /// The wait bound for one window's source movement (the operator's
        /// observed source cadence, not a code constant).
        #[arg(long)]
        move_wait_secs: u64,
        /// Stop after this many windows even if none composed a change.
        /// `0` = no code-side cap (the process/Job deadline bounds the run).
        #[arg(long, default_value_t = 0)]
        max_windows: u64,
    },
}

/// The Venue Mirror engine's entrypoint (the bin is the shell over this; the
/// same shell as `diorama-mainnet-engine`, R3).
///
/// Boot order: wait for anvil V, assert the chain, reconcile the
/// registry (reset detection + the epoch rule; the reconcile also anchors the
/// epoch pin before any writes exist — the counterpart of the mainnet
/// engine's explicit boot anchor), run the at-pin probes, then serve the HTTP
/// surface and the driver loop. A boot fault is fatal: a driver over the wrong
/// chain or a broken registry must not serve.
///
/// Shutdown mirrors the mainnet engine's: the signal aborts the tasks; every
/// mutation persists its state as it happens (shadow registry, cursor), so
/// there is nothing to drain.
pub async fn main_entry(args: Vec<String>) -> Result<()> {
    diorama_config::boot::init_logging();
    let cli: Cli = boot::parse_cli("diorama-venue-engine", args);
    match cli.cmd {
        Cmd::Run { config } => run(config).await,
        Cmd::ForkSource { config } => diorama_devnet::fork_source::run(&config).await,
        Cmd::AnvilEnv { config, out } => Ok(diorama_config::boot::write_anvil_env(&config, &out)?),
        Cmd::Selftest {
            rpc,
            target_rpc,
            config,
            windows,
            move_wait_secs,
            max_windows,
        } => {
            selftest_cmd(
                config,
                crate::selftest::Targets {
                    rpc,
                    anvil: target_rpc,
                },
                windows,
                std::time::Duration::from_secs(move_wait_secs),
                max_windows,
            )
            .await
        }
    }
}

/// The `selftest` subcommand: load the instance, run the scratch-anvil
/// pipeline against the real source, and exit with its verdict.
async fn selftest_cmd(
    config: std::path::PathBuf,
    targets: crate::selftest::Targets,
    windows: u64,
    move_wait: std::time::Duration,
    max_windows: u64,
) -> Result<()> {
    diorama_devnet::engine::selftest_entry(
        &config,
        |cfg, unresolved| {
            // The scratch run's endpoints come from the CLI: only the
            // boundaries `Ctx::new` builds regardless are this command's to
            // require.
            require_wiring(cfg, unresolved, "venue selftest wiring", &[])
                .map_err(crate::error::Error::from)
        },
        move |cfg| {
            Box::pin(crate::selftest::run(
                cfg,
                targets,
                windows,
                move_wait,
                max_windows,
            ))
        },
    )
    .await
}

async fn run(config: std::path::PathBuf) -> Result<()> {
    diorama_devnet::engine::run_engine::<Ctx>(config).await
}

/// This command's wiring, by name: the endpoint values it needs (`endpoints`
/// — empty when the CLI supplies them) plus the state dir, which `Ctx::new`
/// builds unconditionally. Unresolved here is a boot error naming the
/// variable, never a literal used as an endpoint; the other services'
/// references in the same instance file are not this pod's to provide.
fn require_wiring(
    cfg: &diorama_config::Unit,
    unresolved: &[String],
    what: &'static str,
    endpoints: &[&str],
) -> std::result::Result<(), diorama_config::ConfigError> {
    diorama_devnet::engine::require_engine_wiring(cfg, unresolved, what, endpoints, &[])
}

/// The shell's service hooks (`diorama_devnet::engine::EngineService`): the
/// sequence is the spine's; these are V's own pieces.
impl diorama_devnet::engine::EngineService for Ctx {
    fn wiring_label() -> &'static str {
        "venue engine wiring"
    }

    fn urls(cfg: &diorama_config::Unit) -> Result<(diorama_config::Endpoints, String)> {
        Ok(cfg.chain_urls()?)
    }

    fn context(
        cfg: diorama_config::Unit,
        source_urls: &diorama_config::Endpoints,
        target_url: &str,
    ) -> Result<Self> {
        Ctx::new(cfg, source_urls, target_url)
    }

    fn boot(ctx: &Self) -> futures_util::future::BoxFuture<'_, Result<()>> {
        Box::pin(driver::boot(ctx))
    }

    fn log_start(ctx: &Self) {
        tracing::info!(
            source = %diorama_anvil::endpoint_label(ctx.source_rpc.url()),
            target_rpc = %diorama_anvil::endpoint_label(ctx.target_rpc.url()),
            pin = ?diorama_devnet::pin::resolved_pin(&ctx.pin),
            watchlist = ctx.mirror.scope().watch().accounts.len(),
            "mirror engine starting"
        );
    }

    fn spawn_loops(
        ctx: &std::sync::Arc<Ctx>,
    ) -> futures_util::future::BoxFuture<'_, Result<Vec<tokio::task::JoinHandle<()>>>> {
        Box::pin(async move {
            let tasks = vec![
                diorama_devnet::engine::spawn_http(ctx, http::app(ctx.clone())),
                tokio::spawn(driver::follow_loop(ctx.clone())),
                tokio::spawn(driver::mine_loop(ctx.clone())),
                tokio::spawn(crate::feeds::run(ctx.clone())),
            ];
            Ok(tasks)
        })
    }
}
