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
//! `pool` is the asset's name in `config/scenario.toml` (its first pool) or a
//! pool's address, on whichever chain declares it. The step and the pass are
//! how `scripts/price.sh` moves pools: there is no second sender.
use crate::arbitrage::{Arbitrageurs, HoldStatus, Move, Statuses};
use crate::error::{Error, Result};
use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// The routes, over the keeper's arbitrageurs: the status, the check, a pass
/// and a release always; a scenario's step and hold (which move or keep a
/// pool away from the venue's price) only when the unit's `[unit] controls`
/// says so.
pub(crate) fn router(state: Arc<Arbitrageurs>, controls: bool) -> Router {
    let routes = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(readyz))
        .route("/control/arbitrage", get(status))
        .route("/control/arbitrage/pass", post(pass))
        .route("/control/arbitrage/check", post(check))
        .route("/control/arbitrage/release", post(release));
    let routes = if controls {
        routes
            .route("/control/arbitrage/step", post(step))
            .route("/control/arbitrage/steps", post(steps))
            .route("/control/arbitrage/hold", post(hold))
    } else {
        routes
    };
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
    let moved = state
        .lane(&req.pool)?
        .step(&req.pool, req.price)
        .await?;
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
    let moves: Vec<(String, Decimal)> = req.pools.iter().map(|p| (p.pool.clone(), p.price)).collect();
    Ok(Json(lane.step_together(&moves).await?))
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
    state
        .lane(&req.pool)?
        .hold(&req.pool, req.seconds, &req.reason, crate::now_ms())
        .map(Json)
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
