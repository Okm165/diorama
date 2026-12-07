//! The account controls: a deal in the venue's own shape, the reset that
//! blanks every account, and `epoch_new`, the reset paired with a re-pin of
//! the venue's gateway chain (its engine's `/admin/epoch`).
//!
//! The destructive two require the confirmation that names them
//! (`diorama_devnet::confirm`); a venue whose accounts hold only its
//! gateway's deposits refuses both (409), and `epoch_new` asks it before the
//! chain is touched.
use super::{Control, Fault, State};
use axum::Json;
use diorama_devnet::confirm::ConfirmRequest;
use serde::Serialize;

/// `POST /control/deal`: the body is the venue's own deal request, the
/// answer its own.
pub(crate) async fn deal(
    axum::extract::State(control): State,
    Json(request): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, Fault> {
    Ok(Json(control.venue.deal(request)?))
}

#[derive(Debug, Serialize)]
pub(crate) struct ResetResponse {
    pub epoch: u64,
    pub accounts: usize,
    /// True when the request was a `dry_run`: nothing was blanked.
    pub dry_run: bool,
}

/// `POST /control/reset`: every account blank, every price handed back, the
/// epoch bumped. The chains keep their history: the venue says so in its log.
pub(crate) async fn reset(
    axum::extract::State(control): State,
    Json(request): Json<ConfirmRequest>,
) -> Result<Json<ResetResponse>, Fault> {
    request.require("reset").map_err(Fault::BadRequest)?;
    let epoch = control.venue.reset(request.dry_run)?;
    Ok(Json(ResetResponse {
        epoch,
        accounts: 0,
        dry_run: request.dry_run,
    }))
}

#[derive(Debug, Serialize)]
pub(crate) struct EpochNewResponse {
    pub epoch: u64,
    /// The engine accepted the re-pin (`POST {gateway admin}/admin/epoch`).
    pub engine_repinned: bool,
    /// The fork source the engine re-pinned to (the engine's answer).
    pub engine_source: String,
    /// True when the request was a `dry_run`: nothing was blanked or
    /// re-pinned.
    pub dry_run: bool,
}

/// `POST /control/epoch_new`: blank the venue and re-pin its gateway chain
/// through that chain's engine.
///
/// The engine call goes first, after the venue said it resets: if the re-pin
/// fails, nothing has changed yet (a 502 means "retry the whole thing"), and
/// a retry after a success is idempotent on both sides (the reset blanks an
/// already-blank venue; the engine re-pins to the then-current latest).
pub(crate) async fn epoch_new(
    axum::extract::State(control): State,
    Json(request): Json<ConfirmRequest>,
) -> Result<Json<EpochNewResponse>, Fault> {
    request.require("epoch_new").map_err(Fault::BadRequest)?;
    let epoch = control.venue.reset(true)?;
    if request.dry_run {
        return Ok(Json(EpochNewResponse {
            epoch,
            engine_repinned: false,
            engine_source: "dry-run".into(),
            dry_run: true,
        }));
    }
    let engine = repin(&control).await?;
    let epoch = control.venue.reset(false)?;
    tracing::warn!(epoch, source = %engine.source, "epoch_new: the venue blanked, its gateway chain re-pinned");
    Ok(Json(EpochNewResponse {
        epoch,
        engine_repinned: engine.reset,
        engine_source: engine.source,
        dry_run: false,
    }))
}

/// Re-pin the gateway chain: its engine's own answer (the engine's wire
/// type, `diorama_devnet::admin`, so both ends are one definition).
async fn repin(control: &Control) -> Result<diorama_devnet::admin::EpochResponse, Fault> {
    let url = format!("{}/admin/epoch", control.gateway_admin.trim_end_matches('/'));
    let unreachable = |e: reqwest::Error| Fault::Unreachable(e.without_url().to_string());
    let resp = control.http.post(&url).send().await.map_err(unreachable)?;
    let status = resp.status();
    let body = resp.text().await.map_err(unreachable)?;
    if !status.is_success() {
        return Err(Fault::Engine {
            status: status.as_u16(),
            body,
        });
    }
    serde_json::from_str(&body).map_err(|e| Fault::Unreachable(format!("its epoch answer: {e}")))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{control, Fake};
    use super::*;

    fn confirm(action: &str, dry_run: bool) -> Json<ConfirmRequest> {
        Json(ConfirmRequest {
            confirm: action.to_string(),
            dry_run,
        })
    }

    /// A reset needs its confirmation; a dry run blanks nothing; the reset
    /// bumps the epoch.
    #[tokio::test]
    async fn a_reset_is_confirmed_and_a_dry_run_blanks_nothing() {
        let venue = Fake::new(true);
        let ctl = control(venue.clone(), "http://127.0.0.1:1");
        let bare = reset(axum::extract::State(ctl.clone()), confirm("", false)).await;
        assert!(matches!(bare, Err(Fault::BadRequest(_))));
        let dry = reset(axum::extract::State(ctl.clone()), confirm("reset", true)).await.unwrap();
        assert_eq!((dry.epoch, dry.dry_run), (1, true));
        let done = reset(axum::extract::State(ctl), confirm("reset", false)).await.unwrap();
        assert_eq!((done.epoch, done.dry_run), (2, false));
    }

    /// `epoch_new` asks the venue before the chain: a venue that does not
    /// reset is refused without a call to the engine (the address here
    /// answers nothing, so a call would be a 502, not the venue's 409), and
    /// an unreachable engine leaves the venue unblanked.
    #[tokio::test]
    async fn epoch_new_asks_the_venue_first_and_blanks_nothing_when_the_chain_fails() {
        let deposits_only = Fake::new(false);
        let refused = epoch_new(axum::extract::State(control(deposits_only, "http://127.0.0.1:1")), confirm("epoch_new", false)).await;
        assert!(matches!(refused, Err(Fault::Venue(diorama_market::Error::NotConfigured { .. }))));
        let venue = Fake::new(true);
        let failed = epoch_new(axum::extract::State(control(venue.clone(), "http://127.0.0.1:1")), confirm("epoch_new", false)).await;
        assert!(matches!(failed, Err(Fault::Unreachable(_))));
        assert_eq!(*venue.epoch.lock().unwrap(), 1, "nothing was blanked");
    }
}
