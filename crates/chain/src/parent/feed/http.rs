//! The feed bridge's HTTP surface: `/admin/feed` (list), `/admin/feed/pause`,
//! `/admin/feed/resume`, `/admin/feed/override`. The bridge owns its routes
//! (the venue's simulator API does the same); the engine's `http.rs` merges
//! them beside the shared table.
use crate::parent::ctx::Ctx;
use crate::parent::error::{Error, Result};
use crate::parent::feed::FeedBridge;
use axum::{
    extract::State,
    routing::{get, post},
    Json, Router,
};
use diorama_devnet::named_feeds::{
    FeedAck, FeedNameRequest, FeedOverrideRequest, FeedOwner, FeedStatus,
};
use std::sync::Arc;

/// The feed bridge's routes need both the context (override publishes a tx)
/// and the bridge itself; a separate state keeps the main router untouched.
#[derive(Clone)]
struct FeedState {
    ctx: Arc<Ctx>,
    bridge: Option<Arc<FeedBridge>>,
}

/// The feed bridge's routes, with their own state (the engine merges them).
/// The override and the pause (which hold a feed away from its source) are
/// taken only inside an open test run naming the feed (the owner's decision,
/// 2026-12-13; 403 outside one), so they are served whatever the unit's
/// `[unit] controls` says.
pub(crate) fn admin_routes(ctx: Arc<Ctx>, bridge: Option<Arc<FeedBridge>>) -> Router {
    Router::new()
        .route("/admin/feed", get(feed_list))
        .route("/admin/feed/resume", post(feed_resume))
        .route("/admin/runs", get(runs_view))
        .route("/admin/run/start", post(run_start))
        .route("/admin/run/end", post(run_end))
        .route("/admin/feed/pause", post(feed_pause))
        .route("/admin/feed/override", post(feed_override))
        .with_state(FeedState { ctx, bridge })
}

/// `/admin/feed` — the bridged feeds and their state.
async fn feed_list(State(state): State<FeedState>) -> Result<Json<Vec<FeedStatus>>> {
    let bridge = state.bridge.as_ref().ok_or(Error::FeedBridgeUnconfigured)?;
    Ok(Json(bridge.list()))
}

/// `/admin/feed/pause` — inside an open test run that names the feed (403
/// outside one), the scenario takes the value (the bridge stops
/// writing this feed; divergence detection does the same automatically).
async fn feed_pause(
    State(state): State<FeedState>,
    Json(req): Json<FeedNameRequest>,
) -> Result<Json<FeedAck>> {
    let bridge = state.bridge.as_ref().ok_or(Error::FeedBridgeUnconfigured)?;
    let run = bridge.runs.allows(&req.name, now_ms())?;
    bridge.pause(&req.name)?;
    bridge.runs.moved(&run, &req.name, "pause".into(), now_ms())?;
    Ok(Json(FeedAck {
        name: req.name,
        owner: FeedOwner::Scenario,
    }))
}

/// `/admin/feed/resume` — hand the feed back: the bridge forgets what it last
/// wrote, so the next pass re-establishes the parent chain's value.
async fn feed_resume(
    State(state): State<FeedState>,
    Json(req): Json<FeedNameRequest>,
) -> Result<Json<FeedAck>> {
    let bridge = state.bridge.as_ref().ok_or(Error::FeedBridgeUnconfigured)?;
    bridge.resume(&req.name)?;
    Ok(Json(FeedAck {
        name: req.name,
        owner: FeedOwner::Bridge,
    }))
}

/// `/admin/feed/override` — inside an open test run that names the feed (403
/// outside one), publish a scripted value now and hold the feed
/// (the same net effect as a scenario's crash write, driven explicitly).
async fn feed_override(
    State(state): State<FeedState>,
    Json(req): Json<FeedOverrideRequest>,
) -> Result<Json<FeedAck>> {
    let bridge = state.bridge.as_ref().ok_or(Error::FeedBridgeUnconfigured)?;
    let run = bridge.runs.allows(&req.name, now_ms())?;
    bridge
        .override_answer(&state.ctx, &req.name, req.answer)
        .await?;
    bridge
        .runs
        .moved(&run, &req.name, format!("override: answer {}", req.answer), now_ms())?;
    Ok(Json(FeedAck {
        name: req.name,
        owner: FeedOwner::Scenario,
    }))
}

/// `POST /admin/run/start` — open a recorded test run on T
/// (`diorama_devnet::runs`): its names are bridged feeds.
async fn run_start(
    State(state): State<FeedState>,
    Json(start): Json<diorama_devnet::runs::RunStart>,
) -> Result<Json<diorama_devnet::runs::Run>> {
    let bridge = state.bridge.as_ref().ok_or(Error::FeedBridgeUnconfigured)?;
    Ok(Json(bridge.start_run(start)?))
}

/// `POST /admin/run/end` — end a run now: its feeds follow their sources
/// again (served without controls too: an end only hands back).
async fn run_end(
    State(state): State<FeedState>,
    Json(end): Json<diorama_devnet::runs::RunEnd>,
) -> Result<Json<diorama_devnet::runs::Run>> {
    let bridge = state.bridge.as_ref().ok_or(Error::FeedBridgeUnconfigured)?;
    Ok(Json(
        bridge.end_run(&end.id, diorama_devnet::runs::EndWhy::Ended)?,
    ))
}

/// `GET /admin/runs` — the open runs and the audit log.
async fn runs_view(State(state): State<FeedState>) -> Result<Json<diorama_devnet::runs::RunsView>> {
    let bridge = state.bridge.as_ref().ok_or(Error::FeedBridgeUnconfigured)?;
    Ok(Json(bridge.runs.view()))
}

fn now_ms() -> u64 {
    diorama_config::boot::now_ms()
}
