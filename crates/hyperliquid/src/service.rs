//! Hyperliquid's start in its venue process ([`start`]): the market and
//! account planes over the unit's upstream, then the market plane, the
//! gateway boundary, the engine's tick and the venue's API; it hands back
//! what the process's control API serves: the venue's `VenueControl` and its
//! own control routes.
use crate::Result;
use diorama_config::adapters::HyperliquidParams;
use diorama_config::{ChainRow, Unit, VenueSection};
use diorama_market::control::VenueControl;
use std::sync::Arc;
use std::time::Duration;

/// A Hyperliquid venue with its planes built, not yet serving.
struct Opened {
    row: VenueSection,
    params: HyperliquidParams,
    gateway: ChainRow,
    feed: Arc<crate::feed::MarketFeed>,
    sim: Arc<crate::sim::Sim>,
    /// The bridge's cursor, saved in the engine's file with the engine.
    cursor: Arc<diorama_devnet::venue_store::ChainCursor>,
    api_client: crate::feed::rest::RestClient,
    ws_pool: diorama_anvil::EndpointPool,
    /// Whether the operator controls are served (`[unit] controls`).
    controls: bool,
}

/// A serving Hyperliquid venue: what its process's control API serves, and
/// what its shutdown needs.
pub struct Running {
    /// The venue as the process's venue-neutral control routes drive it.
    pub control: Arc<dyn VenueControl>,
    /// Hyperliquid's own control routes, merged into the control API.
    pub routes: axum::Router,
    sim: Arc<crate::sim::Sim>,
    api: tokio::task::JoinHandle<Result<()>>,
    /// Every task the venue started (the market plane, its heartbeat, the
    /// bridge, the tick): stopped before the final save.
    tasks: tokio::task::JoinSet<()>,
}

/// How long the stop waits for the venue's tasks to end before it saves
/// anyway: an aborted task ends at its next await, so only one inside a
/// blocking call (a save's fsync) takes longer.
const STOP_TASKS_WITHIN: Duration = Duration::from_secs(5);

impl Running {
    /// Stop the venue, then save it ([`stop_then_save`]). IO: the engine's
    /// file.
    pub async fn stop(self) -> Result<()> {
        self.api.abort();
        stop_then_save(self.tasks, &self.sim).await
    }
}

/// Abort every task and wait for them (at most [`STOP_TASKS_WITHIN`]), then
/// save the engine once: the final save is the last write, and no bridge pass
/// is half way through a block when it is taken. The stop is logged with how
/// long each half took, so a slow exit names its cause. IO: the engine's file.
async fn stop_then_save(mut tasks: tokio::task::JoinSet<()>, sim: &crate::sim::Sim) -> Result<()> {
    let started = std::time::Instant::now();
    tasks.abort_all();
    let stopped = tokio::time::timeout(STOP_TASKS_WITHIN, async { while tasks.join_next().await.is_some() {} })
        .await
        .is_ok();
    let tasks_ms = started.elapsed().as_millis();
    let saving = std::time::Instant::now();
    let saved = sim.save();
    tracing::info!(tasks_stopped = stopped, tasks_ms, save_ms = saving.elapsed().as_millis(), saved = saved.is_ok(), "hyperliquid venue stopped, then saved");
    Ok(saved?)
}

/// Start the venue from its unit: build its planes, then start its tasks and
/// its API.
pub fn start(cfg: &Unit, row: &VenueSection) -> Result<Running> {
    open(cfg, row)?.serve()
}

/// Build the venue's planes: the market plane over its upstream, the engine
/// with Hyperliquid's rules over its state root, the clients.
fn open(cfg: &Unit, row: &VenueSection) -> Result<Opened> {
    let params: HyperliquidParams = row
        .adapter(&cfg.unit.name)
        .map_err(|reason| crate::Error::MarketFault { reason })?;
    let gateway = cfg.chain_row(&row.gateway)?.clone();
    let source = &row.source;
    let feed = Arc::new(
        crate::feed::MarketFeed::load(row.state_dir.join("feed.json"), source.markets.clone())?
            .with_spot_markets(source.spot_markets.clone())
            .with_reserve(source.reserve_per_minute),
    );
    // The mirror moment (`[venue] clock`): from the first write on, the real
    // venue's live values wait until the followed chains have applied their
    // time (`diorama_market::moment`; the venue process's clock releases them).
    if !row.clock.is_empty() {
        diorama_market::market::Market::plane(feed.as_ref()).hold_live();
    }
    let engine = crate::sim::load(row.state_dir.join("sim.json"), row.terminal_orders, crate::rules::rules())?;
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
        feed,
        sim: Arc::new(engine.sim),
        cursor: engine.cursor,
        api_client,
        controls: cfg.unit.controls,
    })
}

impl Opened {
    /// Start every task and the venue's API.
    fn serve(self) -> Result<Running> {
        let process = &self.row;
        let bridge_metrics = Arc::new(crate::bridge::metrics::BridgeMetrics::default());
        let state = Arc::new(
            crate::api::ApiState::new(
                self.feed.clone(),
                self.sim.clone(),
                self.api_client.clone(),
                Some(bridge_metrics.clone()),
                Duration::from_millis(process.tick_interval_ms),
            )
            .with_ws_pool(self.ws_pool.clone())
            .with_signatures(self.row.verify_signatures),
        );
        let mut tasks = tokio::task::JoinSet::new();
        spawn_market_plane(&mut tasks, &self.feed, self.api_client.clone(), self.ws_pool.clone(), &self.row.source);
        spawn_plane_heartbeat(
            &mut tasks,
            (&self.feed, &self.sim),
            self.row.source.rest.primary(),
            &bridge_metrics,
            Duration::from_secs(process.heartbeat_interval_secs),
        );
        spawn_bridge(&mut tasks, process, &self, &bridge_metrics)?;
        spawn_tick(&mut tasks, &self.sim, &self.feed, Duration::from_millis(process.tick_interval_ms));
        let addr = format!("{}:{}", self.row.api.addr, self.row.api.port);
        let api = tokio::spawn(crate::api::serve(addr.clone(), crate::api::info_router(state.clone())));
        tracing::info!(
            api = %addr,
            markets = self.row.source.markets.len(),
            source = %self.row.source.rest,
            "hyperliquid venue running"
        );
        Ok(Running {
            routes: crate::api::control_router(state.clone(), self.controls),
            control: state,
            sim: self.sim,
            api,
            tasks,
        })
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

/// The market plane: REST snapshots + WS pushes (both write the same cache).
fn spawn_market_plane(
    tasks: &mut tokio::task::JoinSet<()>,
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
    tasks.spawn(poller.run());
    tasks.spawn(ws.run());
}

/// The market plane's heartbeat: one INFO line per configured interval naming
/// the live
/// market — each coin's mark and its age (the live-following visibility the
/// WS connect line alone never gives; a scripted coin's mark reads
/// `scripted`).
fn spawn_plane_heartbeat(
    tasks: &mut tokio::task::JoinSet<()>,
    (feed, sim): (&Arc<crate::feed::MarketFeed>, &Arc<crate::sim::Sim>),
    api_url: &str,
    bridge: &Arc<crate::bridge::metrics::BridgeMetrics>,
    interval: Duration,
) {
    let feed = feed.clone();
    let sim = sim.clone();
    let bridge = bridge.clone();
    let via = diorama_devnet::engine::source_host(api_url).to_string();
    tasks.spawn(async move {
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
    tasks: &mut tokio::task::JoinSet<()>,
    process: &VenueSection,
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
    tasks.spawn(bridge.run());
    Ok(())
}

/// The account plane's self-advance tick: funding + liquidations + persist.
fn spawn_tick(tasks: &mut tokio::task::JoinSet<()>, sim: &Arc<crate::sim::Sim>, feed: &Arc<crate::feed::MarketFeed>, tick: Duration) {
    let tick_feed = feed.clone();
    let tick_sim = sim.clone();
    tasks.spawn(async move {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Marks its task's end in the shared log when the task is dropped
    /// (aborted or finished).
    struct Ended(Arc<Mutex<Vec<&'static str>>>);
    impl Drop for Ended {
        fn drop(&mut self) {
            self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push("task ended");
        }
    }

    /// Law: the stop ends every task the venue started before its one final
    /// save, so the save is the engine's last write (a bridge task writing
    /// the engine after every block, here once every 10 ms, is ended first).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_stop_ends_every_task_before_its_last_save() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let journal = log.clone();
        let saver: diorama_market::engine::Saver = Box::new(move |_| {
            journal.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push("saved");
            Ok(())
        });
        let sim = Arc::new(crate::sim::Sim::new(Default::default(), Some(saver), (16, crate::rules::rules()), crate::now_ms));
        let mut tasks = tokio::task::JoinSet::new();
        let (writer, ended) = (sim.clone(), Ended(log.clone()));
        tasks.spawn(async move {
            let _ended = ended;
            loop {
                writer.touch();
                let _ = writer.save_if_dirty();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        log.lock().unwrap().clear();
        stop_then_save(tasks, &sim).await.expect("saved");
        let log = log.lock().unwrap().clone();
        assert_eq!(log.last(), Some(&"saved"), "the final save is the last write: {log:?}");
        assert!(log.contains(&"task ended"), "the task was ended: {log:?}");
        assert_eq!(log.iter().filter(|e| **e == "saved").count(), 1, "one final save after the task: {log:?}");
    }
}
