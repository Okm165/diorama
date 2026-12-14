//! The venue engine's HTTP surface: health, status, metrics, and the shared
//! admin routes (deal / shadow / rewind / pause / resume / epoch / probes).
//!
//! The admin *semantics* live in `diorama-devnet`'s [`AdminSurface`] (shared
//! with the Mainnet Mirror); this module owns the routes and the HTTP mapping
//! of the error taxonomy: request refusals (the devnet's `NoCursor` /
//! `InvalidRewind` / `InvalidShadow`) are 4xx; a poisoned registry is 503;
//! everything else is a server-side fault, logged with its typed cause.
//!
//! `/admin/rewind` is the venue's own-write journal: the engine records the
//! before-values of the writes it performs on V (the deal faucet's silent
//! storage writes) under the devnet's coordinate — the scan cursor — and the
//! shared rewind undoes the last N scanned blocks newest-first. The follow's
//! source windows are not journaled (a rewind restores devnet writes, never
//! source history), so the devnet re-creates its own state; the
//! driver's range marker clears once the head passes the rewound range.
//! `/admin/time` stays absent by design: V's clock is native anvil
//! (`setNextBlockTimestamp`/`evm_mine`, measured), which the harness calls
//! directly — an engine offset nobody re-aligns would be a no-op route.
use crate::window::ctx::Ctx;
use crate::window::error::{Error, Result};
use axum::{
    extract::State,
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use diorama_devnet::engine::SharedStatus;
use diorama_devnet::named_feeds::{
    FeedAck, FeedNameRequest, FeedOverrideRequest, FeedOwner, FeedStatus,
};
use serde::Serialize;
use std::sync::Arc;

/// `/status` — the venue's diagnostic report: the shared fields
/// (`SharedStatus`) flattened beside this profile's own. A typed shape:
/// scripts read it by field name.
#[derive(Debug, Serialize)]
pub struct StatusResponse {
    #[serde(flatten)]
    shared: SharedStatus,
    fork_pin: Option<u64>,
    epoch_pin: Option<u64>,
    probes: usize,
    /// The primary source URL the pin derives from (the unshadow truth's home).
    source: String,
    /// Every source endpoint the engine's read pool may use.
    sources: Vec<String>,
    /// The source pool's per-endpoint health at scrape time. A caller can
    /// distinguish "the source is degraded" from "the source is down" and
    /// name the endpoint that is cooling.
    source_pool: Vec<diorama_anvil::EndpointSnapshot>,
}

/// The document's gathering: the shared fields from the shell, the rest from
/// this engine's own state.
pub(crate) async fn status_doc(ctx: &Ctx) -> Result<StatusResponse> {
    let shared =
        SharedStatus::gather(ctx.target_rpc.as_ref(), &ctx.plane, ctx.mirror.as_ref(), (diorama_devnet::engine::Engine::gap_latch(ctx), ctx.engine.loops.ready_max_age_secs)).await?;
    Ok(StatusResponse {
        fork_pin: diorama_devnet::pin::resolved_pin(&ctx.pin),
        epoch_pin: ctx.plane.state.epoch_pin()?,
        probes: ctx.engine.verifier.probes.len(),
        source: ctx.source_rpc.url().to_string(),
        sources: ctx.source_rpc.urls().to_vec(),
        source_pool: ctx.source_rpc.pool().snapshot(),
        shared,
    })
}

// The HTTP mapping of the error taxonomy: request refusals are 4xx, the
// upstream boundaries a bad gateway, everything else a server-side fault.
diorama_devnet::http_status_map!(Error, "request failed" {
    Error::BadRequest { .. } => StatusCode::BAD_REQUEST,
    Error::NotFound { .. } => StatusCode::NOT_FOUND,
    Error::Rpc(_) | Error::Http(_) => StatusCode::BAD_GATEWAY,
});

/// The engine's control surface: the shared route table, this profile's own
/// routes added beside it (the exact routes this process serves — the table
/// the control-plane docs list).
///
/// The named-feed contract (`diorama_devnet::named_feeds`): the same routes
/// and shapes the mainnet engine serves for its bridge; the override and the
/// pause are taken only inside an open test run naming the feed (the owner's
/// decision, 2026-12-13; 403 outside one), so they are served whatever the
/// unit's `[unit] controls` says.
pub(crate) fn app(ctx: Arc<Ctx>) -> Router {
    let routes = diorama_devnet::handlers::shared_routes::<Ctx>()
        .route("/admin/feed", get(feed_list))
        .route("/admin/feed/resume", post(feed_resume))
        .route("/admin/runs", get(runs_view))
        .route("/admin/run/start", post(run_start))
        .route("/admin/run/end", post(run_end))
        .route("/admin/feed/override", post(feed_override))
        .route("/admin/feed/pause", post(feed_pause));
    routes.with_state(ctx)
}

/// `GET /admin/feed` — chain 999's named feeds and the round each serves.
async fn feed_list(State(ctx): State<Arc<Ctx>>) -> Json<Vec<FeedStatus>> {
    Json(ctx.feeds.list(&ctx).await)
}

/// `POST /admin/feed/override` — hold a feed at a scripted answer, inside
/// an open test run that names it (403 outside one).
async fn feed_override(
    State(ctx): State<Arc<Ctx>>,
    Json(req): Json<FeedOverrideRequest>,
) -> Result<Json<FeedAck>> {
    let run = ctx.feeds.runs.allows(&req.name, now_ms())?;
    ctx.feeds.override_answer(&ctx, &req.name, req.answer).await?;
    ctx.feeds
        .runs
        .moved(&run, &req.name, format!("override: answer {}", req.answer), now_ms())?;
    Ok(Json(FeedAck {
        name: req.name,
        owner: FeedOwner::Scenario,
    }))
}

/// `POST /admin/feed/pause` — the outage: the feed's round ages; inside an
/// open test run that names it (403 outside one).
async fn feed_pause(
    State(ctx): State<Arc<Ctx>>,
    Json(req): Json<FeedNameRequest>,
) -> Result<Json<FeedAck>> {
    let run = ctx.feeds.runs.allows(&req.name, now_ms())?;
    ctx.feeds.pause(&ctx, &req.name)?;
    ctx.feeds.runs.moved(&run, &req.name, "pause".into(), now_ms())?;
    Ok(Json(FeedAck {
        name: req.name,
        owner: FeedOwner::Scenario,
    }))
}

/// `POST /admin/feed/resume` — the feed follows its source again.
async fn feed_resume(
    State(ctx): State<Arc<Ctx>>,
    Json(req): Json<FeedNameRequest>,
) -> Result<Json<FeedAck>> {
    ctx.feeds.resume(&ctx, &req.name).await?;
    Ok(Json(FeedAck {
        name: req.name,
        owner: FeedOwner::Bridge,
    }))
}

/// `POST /admin/run/start` — open a recorded test run on V
/// (`diorama_devnet::runs`): its names are V's feeds.
async fn run_start(
    State(ctx): State<Arc<Ctx>>,
    Json(start): Json<diorama_devnet::runs::RunStart>,
) -> Result<Json<diorama_devnet::runs::Run>> {
    Ok(Json(ctx.feeds.start_run(start)?))
}

/// `POST /admin/run/end` — end a run now: its feeds follow their sources
/// again (served without controls too: an end only hands back).
async fn run_end(
    State(ctx): State<Arc<Ctx>>,
    Json(end): Json<diorama_devnet::runs::RunEnd>,
) -> Result<Json<diorama_devnet::runs::Run>> {
    Ok(Json(
        ctx.feeds
            .end_run(&ctx, &end.id, diorama_devnet::runs::EndWhy::Ended)
            .await?,
    ))
}

/// `GET /admin/runs` — the open runs and the audit log.
async fn runs_view(State(ctx): State<Arc<Ctx>>) -> Json<diorama_devnet::runs::RunsView> {
    Json(ctx.feeds.runs.view())
}

fn now_ms() -> u64 {
    diorama_config::boot::now_ms()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::IntoResponse;

    /// The shared taxonomy, pinned per service (the same test name lives in
    /// the Ethereum engine, the CCTP bridge and the Hyperliquid adapter): a
    /// request refusal is 400, a transport fault at a boundary is 502, an
    /// unavailable state is 503, a named absence keeps its 404.
    #[test]
    fn the_http_status_mapping_follows_the_shared_convention() {
        let status = |e: Error| e.into_response().status();
        let anvil = || diorama_anvil::Error::Status {
            endpoint: "anvil-v".into(),
            method: "eth_call".into(),
            status: 503,
            body: String::new(),
        };
        assert_eq!(status(Error::Devnet(diorama_devnet::Error::NoCursor)), StatusCode::BAD_REQUEST);
        assert_eq!(status(Error::bad_request("no")), StatusCode::BAD_REQUEST);
        assert_eq!(status(Error::NotFound { what: "feed".into() }), StatusCode::NOT_FOUND);
        assert_eq!(status(Error::Rpc(anvil())), StatusCode::BAD_GATEWAY);
        assert_eq!(
            status(Error::Devnet(diorama_devnet::Error::Poisoned { what: "shadow registry" })),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
}
