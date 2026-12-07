//! Hyperliquid's start in the venues process: [`open`] builds the market and
//! account planes over the row's upstream and hands back the venue's side of
//! the price authority; [`Opened::serve`] starts the market plane, the
//! gateway boundary, the engine's tick, the pool keeper's passes and the
//! listeners (the row's API and the process's control API) over the
//! authority every venue of the process shares.
use crate::Result;
use diorama_config::adapters::HyperliquidParams;
use diorama_config::{ChainRow, HttpSection, PoolsSection, Unit, VenueRow, VenuesSection};
use diorama_market::authority::{PriceAuthority, PriceHolder};
use std::sync::Arc;
use std::time::Duration;

/// A Hyperliquid row with its planes built, not yet serving.
pub struct Opened {
    row: VenueRow,
    params: HyperliquidParams,
    gateway: ChainRow,
    process: VenuesSection,
    feed: Arc<crate::feed::MarketFeed>,
    sim: Arc<crate::sim::Sim>,
    /// The bridge's cursor, saved in the engine's file with the engine.
    cursor: Arc<diorama_devnet::venue_store::ChainCursor>,
    api_client: crate::feed::rest::RestClient,
    ws_pool: diorama_anvil::EndpointPool,
}

/// A serving Hyperliquid venue: what the process's shutdown needs.
pub struct Running {
    sim: Arc<crate::sim::Sim>,
    listeners: [tokio::task::JoinHandle<Result<()>>; 2],
}

impl Running {
    /// Stop the listeners and save the engine.
    pub fn stop(self) -> Result<()> {
        for listener in &self.listeners {
            listener.abort();
        }
        Ok(self.sim.save()?)
    }
}

/// Build the row's planes: the market plane over its upstream, the engine
/// with Hyperliquid's rules over the process's state root, the clients.
pub fn open(cfg: &Unit, process: &VenuesSection, name: &str, row: &VenueRow) -> Result<Opened> {
    let params: HyperliquidParams = row
        .adapter(name)
        .map_err(|reason| crate::Error::MarketFault { reason })?;
    let gateway = cfg.chain_row(&row.gateway)?.clone();
    let source = &row.source;
    let feed = Arc::new(
        crate::feed::MarketFeed::load(process.state_dir.join("feed.json"), source.markets.clone())?
            .with_spot_markets(source.spot_markets.clone()),
    );
    let engine = crate::sim::load(
        process.state_dir.join("sim.json"),
        process.terminal_orders,
        crate::rules::rules(),
    )?;
    let api_client = crate::feed::rest::RestClient::with_specs(
        cfg.endpoint_specs(source.rest.as_slice()),
        cfg.endpoint_policy(),
        Duration::from_secs(source.timeout_secs),
    )?;
    // The order door's on-demand book read fills a coin's gap before it fills.
    feed.attach_rest(api_client.clone());
    Ok(Opened {
        ws_pool: ws_pool(cfg, source)?,
        row: row.clone(),
        params,
        gateway,
        process: process.clone(),
        feed,
        sim: Arc::new(engine.sim),
        cursor: engine.cursor,
        api_client,
    })
}

impl Opened {
    /// The venue's side of the process's price authority.
    pub fn holder(&self) -> Arc<dyn PriceHolder> {
        self.feed.clone()
    }

    /// Start every task and both listeners. `pools` is the pool keeper's rows
    /// when this process runs it; `control` the process's control API.
    pub fn serve(
        self,
        cfg: &Unit,
        authority: PriceAuthority,
        pools: Option<&PoolsSection>,
        control: &HttpSection,
    ) -> Result<Running> {
        let process = &self.process;
        let bridge_metrics = Arc::new(crate::bridge::metrics::BridgeMetrics::default());
        let state = Arc::new(
            crate::api::ApiState::new(
                self.feed.clone(),
                self.sim.clone(),
                self.api_client.clone(),
                Some(self.gateway.admin.clone()),
                Some(bridge_metrics.clone()),
                Duration::from_secs(process.admin_timeout_secs),
                Duration::from_millis(process.tick_interval_ms),
            )?
            .with_prices(authority)
            .with_ws_pool(self.ws_pool.clone())
            .with_arbitrageur(build_arbitrageur(cfg, process, pools, &self.feed)?)
            .with_signatures(self.row.verify_signatures),
        );
        spawn_market_plane(&self.feed, self.api_client.clone(), self.ws_pool.clone(), &self.row.source);
        spawn_plane_heartbeat(
            &self.feed,
            &self.sim,
            self.row.source.rest.primary(),
            &bridge_metrics,
            Duration::from_secs(process.heartbeat_interval_secs),
        );
        spawn_bridge(process, &self, &bridge_metrics)?;
        if let Some(pools) = pools {
            let chain = cfg.chain_row(&pools.print_sync.chain)?;
            crate::print_sync::spawn(&pools.print_sync, chain, process, &self.feed, state.http.clone());
        }
        spawn_arbitrageur(&state);
        spawn_tick(&self.sim, &self.feed, Duration::from_millis(process.tick_interval_ms));
        let listeners = serve(&self.row.api, control, &state);
        tracing::info!(
            api = %format!("{}:{}", self.row.api.addr, self.row.api.port),
            control = %format!("{}:{}", control.addr, control.port),
            markets = self.row.source.markets.len(),
            source = %self.row.source.rest,
            "hyperliquid venue running"
        );
        Ok(Running { sim: self.sim, listeners })
    }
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
    process: &VenuesSection,
    pools: Option<&PoolsSection>,
    feed: &Arc<crate::feed::MarketFeed>,
) -> crate::Result<Option<Arc<crate::arbitrage::Arbitrageurs>>> {
    let Some(pools) = pools else {
        return Ok(None);
    };
    let table = diorama_config::ScenarioTable::load(&pools.scenario)?;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(process.admin_timeout_secs))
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
        let rpc = diorama_anvil::Rpc::new(&chain.rpc, Duration::from_secs(process.rpc_timeout_secs))?;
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
    process: &VenuesSection,
    hl: &Opened,
    metrics: &Arc<crate::bridge::metrics::BridgeMetrics>,
) -> crate::Result<()> {
    let rpc = diorama_anvil::Rpc::new(&hl.gateway.rpc, Duration::from_secs(process.rpc_timeout_secs))?;
    let bridge = crate::bridge::Bridge::new(
        rpc,
        (hl.sim.clone(), hl.cursor.clone()),
        hl.feed.clone(),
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
    info: &HttpSection,
    control: &HttpSection,
    state: &Arc<crate::api::ApiState>,
) -> [tokio::task::JoinHandle<crate::Result<()>>; 2] {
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
    [info, control]
}
