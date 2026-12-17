//! This venue's recorded test runs (`diorama_devnet::runs`): the routes that
//! open and end them and serve their log, and the loop that ends a run at its
//! deadline. A run's names are this venue's markets (the coins `price`,
//! `crash` and `rally` name); its end hands every one back to the live
//! source, whatever ended it.
use super::{Control, Fault, State};
use axum::Json;
use diorama_config::boot::now_ms;
use diorama_devnet::runs::{EndWhy, Run, RunEnd, RunStart, RunsView};
use std::sync::Arc;
use std::time::Duration;

/// How often the venue looks for a run past its deadline.
const DEADLINE_POLL: Duration = Duration::from_secs(5);

/// `POST /control/run/start`: open a run on this venue over exactly the
/// run's names it lists (an asset's row names every venue's spelling, and a
/// venue lists only some: Lighter lists `HYPE`, not Hyperliquid's spot
/// `@107`). A run naming none of its markets is refused (404), so the
/// scenario verb's fan-out skips the venues without the asset.
pub(crate) async fn start(axum::extract::State(control): State, Json(start): Json<RunStart>) -> Result<Json<Run>, Fault> {
    let names: Vec<String> =
        start.names.iter().filter(|coin| control.venue.instrument_of(coin).is_some()).cloned().collect();
    if names.is_empty() {
        return Err(Fault::Venue(diorama_market::Error::NotFound {
            what: format!("{:?} (this venue lists none of them)", start.names),
        }));
    }
    let run = control.runs.start(RunStart { names, ..start }, now_ms())?;
    tracing::warn!(run = %run.start.id, asset = %run.start.asset, markets = ?run.start.names, by = %run.start.by, deadline_ms = run.deadline_ms, "test run started");
    Ok(Json(run))
}

/// `POST /control/run/end`: end a run now (served without controls too: an
/// end only hands back).
pub(crate) async fn end(axum::extract::State(control): State, Json(end): Json<RunEnd>) -> Result<Json<Run>, Fault> {
    end_run(&control, &end.id, EndWhy::Ended).map(Json)
}

/// `GET /control/runs`: the open runs and the audit log.
pub(crate) async fn view(axum::extract::State(control): State) -> Json<RunsView> {
    Json(control.runs.view())
}

/// End run `id`: hand each of its markets back to the live source, then
/// record the end with what was handed back. A hand-back that fails leaves
/// the run open, ended again by the next request or poll.
pub(crate) fn end_run(control: &Control, id: &str, why: EndWhy) -> Result<Run, Fault> {
    let run = control.runs.to_end(id)?;
    for coin in &run.start.names {
        let instrument = control.venue.instrument_of(coin).unwrap_or_else(|| coin.clone());
        control.venue.hand_back(&instrument)?;
    }
    control.runs.ended(id, why, run.start.names.clone(), now_ms())?;
    tracing::warn!(run = id, ?why, markets = ?run.start.names, "test run ended: its markets follow the live source again");
    Ok(run)
}

/// End every run past its deadline at `now_ms`.
pub(crate) fn end_due(control: &Control, now_ms: u64) {
    for run in control.runs.due(now_ms) {
        if let Err(e) = end_run(control, &run.start.id, EndWhy::Deadline) {
            tracing::warn!(run = %run.start.id, error = %e, "ending a test run at its deadline failed; will retry");
        }
    }
}

/// The deadline loop: the venue ends its runs by itself, whether or not
/// the verb that started them is still alive.
pub(crate) async fn deadlines(control: Arc<Control>) {
    loop {
        end_due(&control, now_ms());
        tokio::time::sleep(DEADLINE_POLL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::super::prices::{self, PriceSetRequest};
    use super::super::tests::{control, Fake};
    use super::*;
    use diorama_devnet::runs::Event;
    use rust_decimal::Decimal;

    fn set(coin: &str, price: Option<&str>) -> Json<PriceSetRequest> {
        let body = match price {
            Some(price) => format!(r#"{{"coin":"{coin}","price":"{price}","mode":"market"}}"#),
            None => format!(r#"{{"coin":"{coin}"}}"#),
        };
        Json(serde_json::from_str(&body).unwrap())
    }

    fn weth(id: &str, deadline_secs: u64) -> Json<RunStart> {
        Json(RunStart {
            id: id.into(),
            asset: "WETH".into(),
            names: vec!["ETH".into()],
            moves: "PCT=-18 STEPS=2 STEP_SECS=30".into(),
            steps: 2,
            by: "master".into(),
            deadline_secs,
        })
    }

    /// Law (the owner's test, 2026-12-13): outside a run a move is refused
    /// (403) and the market stays live; a run moves ETH -18 % in two steps;
    /// its end hands the market back to the live source; after it a move is
    /// refused again; the log holds every act, the restore with its market.
    #[tokio::test]
    async fn a_run_moves_weth_down_18_percent_in_two_steps_then_restores() {
        let venue = Fake::new(true);
        let ctl = control(venue.clone(), "http://127.0.0.1:1");
        let live = venue.plane.mark("ETH").unwrap();
        let refused = prices::price(axum::extract::State(ctl.clone()), set("ETH", Some("1230"))).await;
        assert!(matches!(&refused, Err(Fault::Run(diorama_devnet::Error::Run(_)))));
        assert_eq!(venue.plane.mark("ETH"), Some(live), "a refused move moves nothing");

        let run = start(axum::extract::State(ctl.clone()), weth("weth-18", 600)).await.unwrap().0;
        assert_eq!((run.start.id.as_str(), run.deadline_ms - run.started_ms), ("weth-18", 600_000));
        let first = live * Decimal::new(91, 2);
        let second = live * Decimal::new(82, 2);
        for step in [first, second] {
            let out = prices::price(axum::extract::State(ctl.clone()), set("ETH", Some(&step.to_string()))).await.unwrap();
            assert_eq!(out.mark, Some(step));
            assert_eq!(venue.plane.mark("ETH"), Some(step));
        }
        assert_eq!(venue.plane.mark("ETH"), Some(live * Decimal::new(82, 2)), "-18 %");

        let ended = end(axum::extract::State(ctl.clone()), Json(RunEnd { id: "weth-18".into() })).await.unwrap().0;
        assert_eq!(ended.start.names, ["ETH"]);
        assert_eq!(venue.plane.mark("ETH"), Some(live), "restored to the live source");
        assert!(venue.plane.holds().is_empty());
        assert!(prices::price(axum::extract::State(ctl.clone()), set("ETH", Some("1230"))).await.is_err());
        assert!(prices::price(axum::extract::State(ctl.clone()), set("ETH", None)).await.is_ok(), "a hand-back is always served");

        let log = ctl.runs.log();
        let kinds: Vec<&str> = log
            .iter()
            .map(|entry| match &entry.event {
                Event::Started { .. } => "started",
                Event::Moved { .. } => "moved",
                Event::Refused { .. } => "refused",
                Event::Ended { .. } => "ended",
            })
            .collect();
        assert_eq!(kinds, ["refused", "started", "moved", "moved", "ended", "refused"]);
        assert!(matches!(&log[4].event, Event::Ended { why: EndWhy::Ended, restored, .. } if restored == &["ETH".to_string()]));
    }

    /// The deadline ends a run by itself, hands its market back and logs it;
    /// a market this venue does not list cannot be in its runs.
    #[tokio::test]
    async fn a_run_past_its_deadline_is_ended_and_restored_by_the_venue() {
        let venue = Fake::new(true);
        let ctl = control(venue.clone(), "http://127.0.0.1:1");
        let live = venue.plane.mark("ETH").unwrap();
        assert_eq!(start(axum::extract::State(ctl.clone()), weth("short", 1)).await.unwrap().0.start.id, "short");
        let moved = prices::price(axum::extract::State(ctl.clone()), set("ETH", Some("1000"))).await.unwrap().0;
        assert_eq!(moved.mark, Some(Decimal::from(1_000)));
        end_due(&ctl, now_ms() + 2_000);
        assert_eq!(venue.plane.mark("ETH"), Some(live));
        assert!(ctl.runs.open_runs().is_empty());
        assert!(matches!(ctl.runs.log().last().unwrap().event, Event::Ended { why: EndWhy::Deadline, .. }));
        let gold = Json(RunStart { names: vec!["GOLD".into()], ..weth("gold", 60).0 });
        assert!(matches!(start(axum::extract::State(ctl), gold).await, Err(Fault::Venue(diorama_market::Error::NotFound { .. }))));
    }

    /// A run whose row names markets this venue does not list (another
    /// venue's spelling) opens over the ones it lists; a move of an unlisted
    /// one is 404 (skipped by the fan-out), never the no-run 403.
    #[tokio::test]
    async fn a_run_opens_over_the_names_this_venue_lists_and_an_unlisted_move_is_not_found() {
        let venue = Fake::new(true);
        let ctl = control(venue.clone(), "http://127.0.0.1:1");
        let both = Json(RunStart { names: vec!["ETH".into(), "@107".into()], ..weth("both", 60).0 });
        let run = start(axum::extract::State(ctl.clone()), both).await.unwrap().0;
        assert_eq!(run.start.names, ["ETH".to_string()]);
        let moved = prices::price(axum::extract::State(ctl.clone()), set("ETH", Some("1000"))).await.unwrap().0;
        assert_eq!(moved.mark, Some(Decimal::from(1_000)));
        let unlisted = prices::price(axum::extract::State(ctl.clone()), set("@107", Some("1"))).await;
        assert!(matches!(unlisted, Err(Fault::Venue(diorama_market::Error::NotFound { .. }))));
        assert!(!ctl.runs.log().iter().any(|e| matches!(e.event, Event::Refused { .. })), "an unlisted market is not a refusal");
    }
}
