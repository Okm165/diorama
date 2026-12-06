//! The control API's pool routes: the arbitrageur's status, the scenario
//! verb's pool step, and a scenario's hold on a pool.
//!
//! | route | body | effect |
//! |---|---|---|
//! | `GET /control/arbitrage` | | every declared pool against its reference, the holds, the inventory |
//! | `POST /control/arbitrage/step` | `{"pool": "WHYPE", "price": "52"}` | swap the pool to `price`; without `price`, to the venue's price now |
//! | `POST /control/arbitrage/hold` | `{"pool": "WHYPE", "seconds": 600, "reason": "…"}` | the arbitrageur leaves the pool alone until the expiry |
//! | `POST /control/arbitrage/release` | `{"pool": "WHYPE"}` | end the hold now |
//! | `POST /control/arbitrage/pass` | `{}` | one pass on every chain now: every pool outside its fee band is traded back |
//!
//! `pool` is the asset's name in `config/scenario.toml` (its first pool) or a
//! pool's address, on whichever chain declares it. The step and the pass are
//! how `scripts/price.sh` moves pools: there is no second sender.
use super::ApiState;
use crate::arbitrage::{Arbitrageurs, HoldStatus, Move, Statuses};
use crate::error::{Error, Result};
use axum::extract::State;
use axum::Json;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// The arbitrageur, or the refusal naming what a deployment without one
/// lacks.
fn arbitrageurs(state: &ApiState) -> Result<&Arc<Arbitrageurs>> {
    state.arbitrage.as_ref().ok_or(Error::NotConfigured {
        what: "the arbitrageur (services.venue_sim.scenario: the scenario table's pools)",
    })
}

/// `GET /control/arbitrage`.
pub(crate) async fn status(State(state): State<Arc<ApiState>>) -> Result<Json<Statuses>> {
    Ok(Json(arbitrageurs(&state)?.status(crate::now_ms()).await))
}

/// `POST /control/arbitrage/pass`: one pass on every chain, now; answers
/// the swaps it made.
pub(crate) async fn pass(State(state): State<Arc<ApiState>>) -> Result<Json<Vec<Move>>> {
    Ok(Json(arbitrageurs(&state)?.pass(crate::now_ms()).await))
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
    State(state): State<Arc<ApiState>>,
    Json(req): Json<StepRequest>,
) -> Result<Json<Move>> {
    if req.price.is_some_and(|price| price <= Decimal::ZERO) {
        return Err(Error::bad_request("price must be positive"));
    }
    let moved = arbitrageurs(&state)?
        .lane(&req.pool)?
        .step(&req.pool, req.price, crate::now_ms())
        .await?;
    Ok(Json(moved))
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
    State(state): State<Arc<ApiState>>,
    Json(req): Json<HoldRequest>,
) -> Result<Json<HoldStatus>> {
    arbitrageurs(&state)?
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
    State(state): State<Arc<ApiState>>,
    Json(req): Json<ReleaseRequest>,
) -> Result<Json<ReleaseResponse>> {
    let released = arbitrageurs(&state)?.lane(&req.pool)?.release(&req.pool)?;
    Ok(Json(ReleaseResponse {
        pool: req.pool,
        released,
    }))
}
