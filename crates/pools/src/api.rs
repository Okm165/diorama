//! The keeper's control API: the arbitrageur's status, the scenario verb's
//! pool step, and a scenario's hold on a pool.
//!
//! | route | body | effect |
//! |---|---|---|
//! | `GET /healthz` | | 200 while the process answers (liveness) |
//! | `GET /readyz` | | 200 once every kept pool is read from its chain and has a price to be held to; 503 naming each that has not (readiness) |
//! | `GET /control/arbitrage` | | every declared pool against its reference, the holds, the inventory |
//! | `POST /control/arbitrage/step` | `{"pool": "WHYPE", "price": "52"}` | swap the pool to `price`; without `price`, to the venue's price now |
//! | `POST /control/arbitrage/steps` | `{"pools": [{"pool": "0x88e6…", "price": "1239.1"}, {"pool": "0x99ac…", "price": "41632.5"}]}` | the joint step: every pool (all on one chain) to its price, their swaps in one transaction, so one block shows them all; a pool left short is settled alone after it |
//! | `POST /control/arbitrage/hold` | `{"pool": "WHYPE", "seconds": 600, "reason": "…"}` | the arbitrageur leaves the pool alone until the expiry |
//! | `POST /control/arbitrage/release` | `{"pool": "WHYPE"}` | end the hold now |
//! | `POST /control/arbitrage/pass` | `{}` | one pass on every chain now: every pool outside its fee band is traded back |
//! | `POST /control/arbitrage/check` | `{"prices": [{"venue": "hyperliquid", "market": "ETH", "price": "861.5"}]}` | nothing sent: each kept pool's verdict at the new prices (`inside`, `moves` with the input it needs and the stock, `held`, `silent`, `refused` with the reason) and `ok` |
//!
//! | `POST /control/run/start` | a `diorama_devnet::runs::RunStart` (`names`: pools) | open a recorded test run |
//! | `POST /control/run/end` | `{"id": "…"}` | end it: each pool released and stepped to its venue's price |
//! | `GET /control/runs` | | the open runs and the audit log |
//!
//! `pool` is the asset's name in `config/scenario.toml` (its first pool) or a
//! pool's address, on whichever chain declares it. The step and the pass are
//! how `scripts/price.sh` moves pools: there is no second sender. A step to a
//! stated price, a joint step and a hold move a pool away from its venue's
//! price: each is taken only inside an open test run naming the pool (the
//! owner's decision, 2026-12-13; 403 outside one); a step to the venue's
//! price, a release and a pass are always served.
use crate::arbitrage::{Arbitrageurs, HoldStatus, Move, Statuses};
use crate::error::{Error, Result};
use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// The routes, over the keeper's arbitrageurs, served whatever the unit's
/// `[unit] controls` says: a scenario's priced step, joint step and hold are
/// taken only inside an open test run naming the pool (the owner's decision,
/// 2026-12-13; 403 outside one).
pub(crate) fn router(state: Arc<Arbitrageurs>) -> Router {
    let routes = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(readyz))
        .route("/control/arbitrage", get(status))
        .route("/control/arbitrage/pass", post(pass))
        .route("/control/arbitrage/check", post(check))
        .route("/control/arbitrage/release", post(release))
        .route("/control/runs", get(runs_view))
        .route("/control/run/start", post(run_start))
        .route("/control/run/end", post(run_end))
        .route("/control/arbitrage/step", post(step))
        .route("/control/arbitrage/steps", post(steps))
        .route("/control/arbitrage/hold", post(hold));
    routes.with_state(state)
}

/// `GET /readyz`: the probes' convention (the venues' and the engines'): 503
/// with one line per kept pool the keeper cannot hold yet.
pub(crate) async fn readyz(State(state): State<Arc<Arbitrageurs>>) -> (axum::http::StatusCode, String) {
    let unready = state.unready();
    if unready.is_empty() {
        (axum::http::StatusCode::OK, "ready".into())
    } else {
        (axum::http::StatusCode::SERVICE_UNAVAILABLE, unready.join("\n"))
    }
}

/// `GET /control/arbitrage`.
pub(crate) async fn status(State(state): State<Arc<Arbitrageurs>>) -> Result<Json<Statuses>> {
    Ok(Json(state.status(crate::now_ms()).await))
}

/// `POST /control/arbitrage/pass`: one pass on every chain, now; answers
/// the swaps it made.
pub(crate) async fn pass(State(state): State<Arc<Arbitrageurs>>) -> Result<Json<Vec<Move>>> {
    Ok(Json(state.pass(crate::now_ms()).await))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CheckRequest {
    /// The venue markets' prices the scenario is about to set.
    pub prices: Vec<crate::arbitrage::NewPrice>,
}

/// `POST /control/arbitrage/check`: whether every kept pool can follow the
/// prices whole (each pool's verdict: inside, moves, held, silent, refused).
/// Nothing is sent: the scenario verb asks before it moves any plane.
pub(crate) async fn check(
    State(state): State<Arc<Arbitrageurs>>,
    Json(req): Json<CheckRequest>,
) -> Result<Json<crate::arbitrage::Checked>> {
    if req.prices.iter().any(|p| p.price <= Decimal::ZERO) {
        return Err(Error::bad_request("every price must be positive"));
    }
    Ok(Json(state.check(&req.prices, crate::now_ms()).await))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StepRequest {
    pub pool: String,
    /// The price to put the pool at; absent = the venue's price now.
    #[serde(default)]
    pub price: Option<Decimal>,
}

/// `POST /control/arbitrage/step` — the scenario verb's pool step.
pub(crate) async fn step(
    State(state): State<Arc<Arbitrageurs>>,
    Json(req): Json<StepRequest>,
) -> Result<Json<Move>> {
    if req.price.is_some_and(|price| price <= Decimal::ZERO) {
        return Err(Error::bad_request("price must be positive"));
    }
    let run = match req.price {
        Some(_) => Some(in_run(&state, &req.pool)?),
        None => None,
    };
    let moved = state
        .lane(&req.pool)?
        .step(&req.pool, req.price)
        .await?;
    if let (Some((run, name)), Some(price)) = (run, req.price) {
        state.runs.moved(&run, &name, format!("stepped to {price}"), crate::now_ms())?;
    }
    Ok(Json(moved))
}

/// The joint step's body: every pool with its price.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StepsRequest {
    pub pools: Vec<PoolPrice>,
}

/// One pool of a joint step and the price to put it at (required: a joint
/// step is a scenario's, never the venue's price now).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PoolPrice {
    pub pool: String,
    pub price: Decimal,
}

/// `POST /control/arbitrage/steps` — the path verb's joint step: every pool
/// to its price in one transaction. The pools must share one chain: one
/// transaction lands on one chain. IO: the lane's chain.
pub(crate) async fn steps(
    State(state): State<Arc<Arbitrageurs>>,
    Json(req): Json<StepsRequest>,
) -> Result<Json<Vec<Move>>> {
    let Some(first) = req.pools.first() else {
        return Err(Error::bad_request("give at least one pool"));
    };
    if req.pools.iter().any(|p| p.price <= Decimal::ZERO) {
        return Err(Error::bad_request("every price must be positive"));
    }
    let lane = state.lane(&first.pool)?;
    for p in &req.pools {
        if !Arc::ptr_eq(state.lane(&p.pool)?, lane) {
            return Err(Error::bad_request(format!(
                "the pools of one joint step share one chain: {} is not on {}'s",
                p.pool, first.pool
            )));
        }
    }
    let runs = req.pools.iter().map(|p| in_run(&state, &p.pool)).collect::<Result<Vec<_>>>()?;
    let moves: Vec<(String, Decimal)> = req.pools.iter().map(|p| (p.pool.clone(), p.price)).collect();
    let swaps = lane.step_together(&moves).await?;
    for ((run, name), p) in runs.into_iter().zip(&req.pools) {
        state.runs.moved(&run, &name, format!("stepped jointly to {}", p.price), crate::now_ms())?;
    }
    Ok(Json(swaps))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HoldRequest {
    pub pool: String,
    /// How long the hold lasts. Required: a hold always expires.
    pub seconds: u64,
    /// Who holds it and why (the attestation prints this).
    pub reason: String,
}

/// `POST /control/arbitrage/hold`.
pub(crate) async fn hold(
    State(state): State<Arc<Arbitrageurs>>,
    Json(req): Json<HoldRequest>,
) -> Result<Json<HoldStatus>> {
    let (run, name) = in_run(&state, &req.pool)?;
    let held = state
        .lane(&req.pool)?
        .hold(&req.pool, req.seconds, &req.reason, crate::now_ms())?;
    state.runs.moved(&run, &name, format!("held {} s", req.seconds), crate::now_ms())?;
    Ok(Json(held))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleaseRequest {
    pub pool: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct ReleaseResponse {
    pub pool: String,
    /// Whether there was a hold to end.
    pub released: bool,
}

/// `POST /control/arbitrage/release`.
pub(crate) async fn release(
    State(state): State<Arc<Arbitrageurs>>,
    Json(req): Json<ReleaseRequest>,
) -> Result<Json<ReleaseResponse>> {
    let released = state.lane(&req.pool)?.release(&req.pool)?;
    Ok(Json(ReleaseResponse {
        pool: req.pool,
        released,
    }))
}

/// The open run that may move `pool` (its id, and the pool as runs name it);
/// outside one, the refusal.
fn in_run(state: &Arbitrageurs, pool: &str) -> Result<(String, String)> {
    let name = state.pool_name(pool)?;
    let run = state.runs.allows(&name, crate::now_ms())?;
    Ok((run, name))
}

/// `POST /control/run/start`: open a run on the keeper; every name is a
/// pool it keeps (an asset or an address), recorded as its address.
pub(crate) async fn run_start(
    State(state): State<Arc<Arbitrageurs>>,
    Json(mut start): Json<diorama_devnet::runs::RunStart>,
) -> Result<Json<diorama_devnet::runs::Run>> {
    start.names = start.names.iter().map(|pool| state.pool_name(pool)).collect::<Result<_>>()?;
    let run = state.runs.start(start, crate::now_ms())?;
    tracing::warn!(run = %run.start.id, asset = %run.start.asset, pools = ?run.start.names, by = %run.start.by, "test run started");
    Ok(Json(run))
}

/// `POST /control/run/end`: end a run now (served without controls too).
pub(crate) async fn run_end(
    State(state): State<Arc<Arbitrageurs>>,
    Json(end): Json<diorama_devnet::runs::RunEnd>,
) -> Result<Json<diorama_devnet::runs::Run>> {
    Ok(Json(end_run(&state, &end.id, diorama_devnet::runs::EndWhy::Ended).await?))
}

/// `GET /control/runs`: the open runs and the audit log.
pub(crate) async fn runs_view(State(state): State<Arc<Arbitrageurs>>) -> Json<diorama_devnet::runs::RunsView> {
    Json(state.runs.view())
}

/// End run `id`: release each of its pools and step it to its venue's
/// price, then record the end. A step that fails leaves the run open, ended
/// again by the next request or poll.
async fn end_run(state: &Arbitrageurs, id: &str, why: diorama_devnet::runs::EndWhy) -> Result<diorama_devnet::runs::Run> {
    let run = state.runs.to_end(id)?;
    for pool in &run.start.names {
        let lane = state.lane(pool)?;
        lane.release(pool)?;
        lane.step(pool, None).await?;
    }
    state.runs.ended(id, why, run.start.names.clone(), crate::now_ms())?;
    tracing::warn!(run = id, ?why, pools = ?run.start.names, "test run ended: its pools follow their venues' prices again");
    Ok(run)
}

/// The deadline loop: the keeper ends its runs by itself.
pub(crate) async fn deadlines(state: Arc<Arbitrageurs>) {
    loop {
        for run in state.runs.due(crate::now_ms()) {
            if let Err(e) = end_run(&state, &run.start.id, diorama_devnet::runs::EndWhy::Deadline).await {
                tracing::warn!(run = %run.start.id, error = %e, "ending a test run at its deadline failed; will retry");
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
}
