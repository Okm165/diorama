//! The Lighter venue's start in its venue process, from its unit's `[venue]`
//! (`protocol = "lighter"`): the live source (the venue's stream through the
//! shared follower, and its REST listing and reconciliation, both on one
//! upstream meter), the engine's self-advance tick, the gateway on its chain
//! and the served API. The returned venue is what
//! the process's control API serves (`VenueControl`); Lighter has no control
//! routes of its own.
use crate::delay::DelaySource;
use crate::error::Result;
use crate::follow::{Follow, RestSource};
use crate::gateway::Gateway;
use crate::market::LighterMarket;
use crate::venue::{Settings, Signatures, Venue};
use diorama_config::adapters::LighterParams;
use diorama_config::{Unit, VenueSection};
use diorama_market::control::VenueControl;
use std::sync::Arc;
use std::time::Duration;

/// The running venue: what its process's control API serves, and what its
/// shutdown needs.
pub struct Running {
    /// The venue as the process's venue-neutral control routes drive it.
    pub control: Arc<dyn VenueControl>,
    venue: Arc<Venue>,
    /// Every task the venue started (the stream, the REST loop, the delay
    /// read, the tick, the gateway, the API): stopped before the final save.
    tasks: tokio::task::JoinSet<()>,
}

impl Running {
    /// Stop every task, then save the engine once, as every venue stops
    /// (`diorama_devnet::venue_store::stop_then_save`); the venue's own state
    /// is written at each change. IO: the engine's file.
    pub async fn stop(self) -> Result<()> {
        let venue = self.venue;
        venue.sessions.close("lighter", diorama_devnet::venue_store::CLOSE_SOCKETS).await;
        Ok(diorama_devnet::venue_store::stop_then_save(self.tasks, "lighter", || venue.sim.save()).await?)
    }
}

/// Build the venue from its unit and spawn its processes (see the module
/// docs). A follower reserve past the venue's minute is the unit's mistake
/// and is refused here by name, before any state is opened or seeded.
pub fn start(cfg: &Unit, row: &VenueSection) -> Result<Running> {
    let params: LighterParams = row.adapter(&cfg.unit.name).map_err(|reason| crate::Error::Config { reason })?;
    let gateway = cfg.chain_row(&row.gateway).map_err(|e| crate::Error::Config { reason: e.to_string() })?;
    let limits = crate::follow::limits(&params);
    limits.check_reserve(row.source.reserve_per_minute).map_err(|reason| crate::Error::Config { reason })?;
    let market = Arc::new(LighterMarket::load_with(row.state_dir.join("lighter-feed.json"), row.source.markets.clone(), params.aliases.clone())?);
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
    // One meter for the upstream IP: the stream, the REST listing and
    // reconciliation, the delay read and the relays all spend from it
    // (`diorama_market::meter`).
    let meter = Arc::new(diorama_market::meter::Meter::new(limits, row.source.reserve_per_minute));
    let timeout = Duration::from_secs(row.source.timeout_secs);
    let source = Arc::new(RestSource::new(row.source.rest.primary(), timeout, meter.clone(), params.book_depth)?);
    market.attach_rest(source.clone());
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(Follow::new(market.clone(), source, Duration::from_millis(row.source.poll_interval_ms)).run());
    let depth = usize::try_from(params.book_depth).unwrap_or(usize::MAX);
    tasks.spawn(crate::stream::client(market.clone(), ws_pool(cfg, row)?, meter.clone(), depth).run());
    tracing::info!(
        seconds = venue.withdrawal_delay_ms() / 1000,
        source = %venue.withdrawal_delay_source(),
        "lighter: withdrawal delay in force at boot; the venue's own is read every minute"
    );
    let delay = DelaySource::new(row.source.rest.primary(), timeout, meter.clone())?;
    tasks.spawn(crate::delay::follow(venue.clone(), delay));
    spawn_tick(&mut tasks, venue.clone(), Duration::from_millis(row.tick_interval_ms));
    spawn_heartbeat(&mut tasks, venue.clone(), row.source.rest.primary(), Duration::from_secs(row.heartbeat_interval_secs));
    // The gateway's log reads split under its chain's range (the endpoint
    // refuses a wider one, as the real one does).
    let rpc = diorama_anvil::Rpc::new_capped(&gateway.node, Duration::from_secs(row.rpc_timeout_secs), gateway.max_block_range)?;
    let poll = Duration::from_millis(row.gateway_poll_interval_ms);
    tasks.spawn(Gateway::new(rpc, params.zklighter, venue.clone(), poll).run());
    let relay_share = meter.relay_share();
    spawn_api(&mut tasks, row, venue.clone(), (market, meter))?;
    tracing::info!(
        kept = %row.source.markets.join(" "),
        api = %format!("{}:{}", row.api.addr, row.api.port),
        source = %row.source.rest,
        stream = %row.source.ws.as_slice().join(" "),
        gateway = %diorama_anvil::endpoint_label(&gateway.node),
        poll_interval_ms = row.source.poll_interval_ms,
        timeout_secs = row.source.timeout_secs,
        reserve_per_minute = row.source.reserve_per_minute,
        relay_share_per_minute = relay_share,
        book_depth = params.book_depth,
        "lighter venue running"
    );
    Ok(Running { control: venue.clone(), venue, tasks })
}

/// The venue's API: its own routes and the relay of the venue's market data
/// (`crate::relay`, spending the relays' share of the upstream's `meter`),
/// served on the row's address. IO: the listener (a task of the venue's).
fn spawn_api(tasks: &mut tokio::task::JoinSet<()>, row: &VenueSection, venue: Arc<Venue>, (market, meter): (Arc<LighterMarket>, Arc<diorama_market::meter::Meter>)) -> Result<()> {
    let addr = format!("{}:{}", row.api.addr, row.api.port);
    let relay = crate::relay::Relay::new(market, row.source.rest.primary(), meter, Duration::from_secs(row.source.timeout_secs))?;
    let router = crate::api::router(venue).merge(crate::relay::router(Arc::new(relay)));
    tasks.spawn(async move {
        if let Err(e) = diorama_devnet::engine::serve_router::<crate::Error>("lighter api", diorama_config::served::Requests::Api, addr, router).await {
            tracing::error!(error = %e, "lighter api stopped");
        }
    });
    Ok(())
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
        served: crate::follow::limits(params),
    }
}

/// The websocket pool the stream follows through: the row's `ws`, which the
/// venue must name (its live values come from the stream).
fn ws_pool(cfg: &Unit, row: &VenueSection) -> Result<diorama_anvil::EndpointPool> {
    if row.source.ws.is_empty() {
        return Err(crate::Error::Config {
            reason: "the lighter row's source.ws (its follow subscribes to the venue's /stream)".into(),
        });
    }
    Ok(diorama_anvil::EndpointPool::from_specs(cfg.endpoint_specs(row.source.ws.as_slice()), diorama_anvil::Scheme::Ws, cfg.endpoint_policy())?)
}

/// The market plane's heartbeat, as the Hyperliquid sim's: one INFO line per
/// interval naming each kept market's mark and the age of its live quote
/// (`diorama_market::plane::PricePlane::marks_line`), whether the follower's
/// websocket is live and the streams it carries, the accounts and the
/// scenario-owned levels, and the identity violations (any nonzero is a
/// construction regression). IO: the log (a task of the venue's).
fn spawn_heartbeat(tasks: &mut tokio::task::JoinSet<()>, venue: Arc<Venue>, source: &str, interval: Duration) {
    let via = diorama_devnet::engine::source_host(source).to_string();
    tasks.spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
            let market = &venue.market;
            let plane = diorama_market::market::Market::plane(market.as_ref());
            let now = crate::now_ms();
            let metrics = &venue.sim.metrics;
            tracing::info!(
                coins = %plane.marks_line(market.kept().iter(), now),
                via = %via,
                ws_live = market.follow_metrics().is_live(),
                accounts = metrics.accounts.load(std::sync::atomic::Ordering::Relaxed),
                owned_levels = plane.owned_levels(),
                identity_violations = metrics.identity_violations.load(std::sync::atomic::Ordering::Relaxed),
                "market plane live"
            );
        }
    });
}

/// The engine's self-advance: funding, liquidations, persist; and a market
/// an account holds or rests an order on keeps its book wanted, however long
/// it sits idle.
fn spawn_tick(tasks: &mut tokio::task::JoinSet<()>, venue: Arc<Venue>, tick: Duration) {
    tasks.spawn(async move {
        // The hours missed while the venue was down charge the rate the venue
        // paid, read back before the first charge (`diorama_follow::funding`).
        // The listing comes first: the history is read by market id.
        for _ in 0..30 {
            if venue.market.listing().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        venue.market.backfill_funding(&venue.sim).await;
        let mut ticker = tokio::time::interval(tick);
        loop {
            ticker.tick().await;
            match venue.sim.held_coins() {
                Ok(coins) => venue.market.want_books(coins.iter().map(String::as_str), crate::now_ms()),
                Err(e) => tracing::warn!(error = %e, "lighter: held markets unavailable; their books not kept wanted"),
            }
            if let Err(e) = venue.tick() {
                tracing::warn!(error = %e, "lighter tick failed; will retry");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// D21. Law: a follower reserve past Lighter's minute is refused at the
    /// venue's start, naming the reserve and the venue's limit, before any
    /// state is opened: the tracked unit with one request more than the
    /// minute holds does not boot, and its state directory is never created.
    #[test]
    fn a_reserve_past_lighters_minute_is_refused_at_start_before_any_state() {
        let unit = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/units/lighter/unit.toml");
        let (cfg, _) = Unit::inspect(&unit).unwrap();
        let mut row = cfg.venue.clone().unwrap();
        row.state_dir = std::env::temp_dir().join(format!("diorama-lighter-refused-{}", std::process::id()));
        let limit = crate::follow::unit_limits().rest_per_minute;
        row.source.reserve_per_minute = limit + 1;
        let refused = start(&cfg, &row).err().expect("a reserve past the limit does not boot").to_string();
        assert!(refused.contains(&format!("reserve_per_minute = {} exceeds the venue's REST limit of {limit} a minute", limit + 1)), "{refused}");
        assert!(!row.state_dir.exists(), "refused before any state was opened");
    }

    /// Law (ORCH 22 Dec 2026: the limits come from the venue's policy file,
    /// never a literal): the meter is built from the unit's
    /// `[venue.adapter.limits]`. A unit stating a 40-request minute refuses a
    /// reserve of 41, which Lighter's published 60 would hold; a unit without
    /// the table does not boot. Mutation: the compiled 60 boots the first.
    #[test]
    fn the_meter_spends_from_the_units_limits() {
        let unit = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/units/lighter/unit.toml");
        let (cfg, _) = Unit::inspect(&unit).unwrap();
        let mut row = cfg.venue.clone().unwrap();
        row.state_dir = std::env::temp_dir().join(format!("diorama-lighter-limits-{}", std::process::id()));
        row.adapter["limits"]["rest_per_minute"] = toml::Value::Integer(40);
        row.source.reserve_per_minute = 41;
        let refused = start(&cfg, &row).err().expect("the unit's 40 is the limit").to_string();
        assert!(refused.contains("exceeds the venue's REST limit of 40 a minute"), "{refused}");
        let mut row = cfg.venue.clone().unwrap();
        row.adapter.remove("limits");
        let refused = start(&cfg, &row).err().expect("no limits, no boot").to_string();
        assert!(refused.contains("limits"), "{refused}");
    }
}
