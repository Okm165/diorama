//! The venue's control API (`[venue.control]`, 8091): the venue-neutral
//! routes every venue serves over its `VenueControl`, whatever its protocol,
//! beside the venue's own control routes (merged by the process).
//!
//! - the probes and metrics: `/healthz` (the venue's state can serve),
//!   `/readyz` (its market plane serves), `/metrics`;
//! - the price controls on this venue's book (`prices`): `price`, `crash`,
//!   `rally`, `stall`, the scenario record and the reference prices;
//! - the account controls (`accounts`): `deal`, `reset`, `epoch_new`.
//!
//! A move across several venues is its caller's: this API acts on its own
//! venue only (the scenario verb asks every venue's API in turn).
mod accounts;
mod prices;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use diorama_market::control::VenueControl;
use std::sync::Arc;

/// What the routes act on.
pub(crate) struct Control {
    /// The venue.
    pub venue: Arc<dyn VenueControl>,
    /// The gateway chain's engine admin (`/admin/epoch`, for `epoch_new`).
    pub gateway_admin: String,
    /// The client for the engine admin call (the deployment's timeout).
    pub http: reqwest::Client,
}

/// The venue-neutral routes: the reads and the funding deal always; the
/// operator controls (a price move or hold, a crash or rally, a stall, an
/// account reset, a new epoch) only when the unit's `[unit] controls` says so
/// (`diorama_config::UnitMeta::controls`).
pub(crate) fn router(control: Control, controls: bool) -> Router {
    let reads = Router::new()
        .route(diorama_devnet::handlers::HEALTHZ, get(healthz))
        .route("/readyz", get(readyz))
        .route(diorama_devnet::handlers::METRICS, get(metrics))
        .route("/control/scenarios", get(prices::scenarios))
        .route("/control/references", get(prices::references))
        .route("/control/deal", post(accounts::deal));
    let routes = if controls {
        reads
            .route("/control/price", post(prices::price))
            .route("/control/crash", post(prices::crash))
            .route("/control/rally", post(prices::rally))
            .route("/control/stall", post(prices::stall))
            .route("/control/reset", post(accounts::reset))
            .route("/control/epoch_new", post(accounts::epoch_new))
    } else {
        reads
    };
    routes.with_state(Arc::new(control))
}

type State = axum::extract::State<Arc<Control>>;

/// `GET /healthz`: 503 once the venue's state is poisoned (the one state a
/// restart repairs).
async fn healthz(axum::extract::State(control): State) -> Response {
    match control.venue.live() {
        Ok(()) => (StatusCode::OK, "ok").into_response(),
        Err(fault) => (StatusCode::SERVICE_UNAVAILABLE, fault.to_string()).into_response(),
    }
}

/// `GET /readyz`: 503 while the venue's market plane is not serving, the
/// body naming the gate (a 503 with no reason made a flapping readiness
/// indistinguishable from an outage).
async fn readyz(axum::extract::State(control): State) -> Response {
    match control.venue.ready() {
        Ok(()) => (StatusCode::OK, "ready").into_response(),
        Err(fault) => (StatusCode::SERVICE_UNAVAILABLE, fault.to_string()).into_response(),
    }
}

async fn metrics(axum::extract::State(control): State) -> String {
    control.venue.metrics()
}

/// A control request's failure, as its status and its reason.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Fault {
    /// The venue refused or failed (its kind decides the status).
    #[error(transparent)]
    Venue(#[from] diorama_market::Error),
    /// The request itself is wrong.
    #[error("{0}")]
    BadRequest(String),
    /// The gateway chain's engine answered the re-pin with an error.
    #[error("the gateway engine answered {status}: {body}")]
    Engine { status: u16, body: String },
    /// The gateway chain's engine could not be reached or read.
    #[error("the gateway engine: {0}")]
    Unreachable(String),
}

impl IntoResponse for Fault {
    fn into_response(self) -> Response {
        use diorama_market::Error as E;
        let status = match &self {
            Fault::BadRequest(_) | Fault::Venue(E::BadRequest { .. } | E::Overflow { .. } | E::DivideByZero { .. }) => {
                StatusCode::BAD_REQUEST
            }
            Fault::Venue(E::NotFound { .. } | E::NoMarket { .. }) => StatusCode::NOT_FOUND,
            Fault::Venue(E::NotConfigured { .. }) => StatusCode::CONFLICT,
            Fault::Venue(E::Warming | E::Poisoned { .. }) => StatusCode::SERVICE_UNAVAILABLE,
            Fault::Engine { .. } | Fault::Unreachable(_) => StatusCode::BAD_GATEWAY,
            Fault::Venue(E::Venue { .. }) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        if status == StatusCode::INTERNAL_SERVER_ERROR {
            tracing::error!(error = %self, "control request failed");
        }
        (status, self.to_string()).into_response()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    //! A venue over a bare price plane: the laws the neutral routes hold,
    //! whatever the protocol behind them.
    use super::*;
    use diorama_market::hold::Hold;
    use diorama_market::plane::{PriceOverride, PricePlane, Quote};
    use rust_decimal::Decimal;
    use std::sync::Mutex;

    /// A venue listing HYPE, quoted at 60, whose accounts reset.
    pub(crate) struct Fake {
        pub plane: PricePlane,
        pub epoch: Mutex<u64>,
        pub resets: bool,
    }

    impl Fake {
        pub(crate) fn new(resets: bool) -> Arc<Self> {
            let plane = PricePlane::default();
            let quote = Quote {
                mark: Decimal::from(60),
                oracle: Decimal::from(60),
                funding: Decimal::ZERO,
            };
            plane.put_quote("HYPE", quote, diorama_config::boot::now_ms());
            Arc::new(Self {
                plane,
                epoch: Mutex::new(1),
                resets,
            })
        }
    }

    impl VenueControl for Fake {
        fn plane(&self) -> &PricePlane {
            &self.plane
        }
        fn instrument_of(&self, asset: &str) -> Option<String> {
            (asset == "HYPE").then(|| asset.to_string())
        }
        fn hold_at(&self, instrument: &str, price: Decimal, hold: Hold) -> diorama_market::Result<()> {
            let now = diorama_config::boot::now_ms();
            let entry = self.plane.hold_price(instrument, PriceOverride { mark: price, oracle: price }, hold, now);
            self.plane.record(entry);
            Ok(())
        }
        fn hand_back(&self, instrument: &str) -> diorama_market::Result<()> {
            if let Some(entry) = self.plane.clear_price(instrument, diorama_config::boot::now_ms()) {
                self.plane.record(entry);
            }
            Ok(())
        }
        fn live(&self) -> diorama_market::Result<()> {
            Ok(())
        }
        fn ready(&self) -> diorama_market::Result<()> {
            Ok(())
        }
        fn metrics(&self) -> String {
            String::new()
        }
        fn deal(&self, request: serde_json::Value) -> diorama_market::Result<serde_json::Value> {
            Ok(request)
        }
        fn reset(&self, dry_run: bool) -> diorama_market::Result<u64> {
            if !self.resets {
                return Err(diorama_market::Error::NotConfigured { what: "a reset here" });
            }
            let mut epoch = self.epoch.lock().unwrap();
            if !dry_run {
                *epoch += 1;
            }
            Ok(*epoch)
        }
    }

    pub(crate) fn control(venue: Arc<Fake>, gateway_admin: &str) -> Arc<Control> {
        Arc::new(Control {
            venue,
            gateway_admin: gateway_admin.to_string(),
            http: reqwest::Client::new(),
        })
    }

    /// The status of `method path` against the routes on a local port.
    async fn status_of(router: Router, method: reqwest::Method, path: &str) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}{path}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        reqwest::Client::new().request(method, url).json(&serde_json::json!({})).send().await.unwrap().status().as_u16()
    }

    /// Law: a venue's operator controls (a price move or hold, a crash or a
    /// rally, a stall, an account reset, a new epoch) are served only when the
    /// unit's `[unit] controls` says so; the reads and the funding deal are
    /// served either way (the owner's order, 2026-12-11: nobody overrides the
    /// mirror's prices).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_operator_controls_are_served_only_when_the_unit_says_so() {
        use reqwest::Method;
        let routes = |controls| {
            let venue = Fake::new(true);
            router(Control { venue, gateway_admin: "http://127.0.0.1:1".into(), http: reqwest::Client::new() }, controls)
        };
        for path in ["/control/price", "/control/crash", "/control/rally", "/control/stall", "/control/reset", "/control/epoch_new"] {
            assert_eq!(status_of(routes(false), Method::POST, path).await, 404, "{path} served with controls off");
            assert_ne!(status_of(routes(true), Method::POST, path).await, 404, "{path} not served with controls on");
        }
        assert_eq!(status_of(routes(false), Method::GET, "/control/scenarios").await, 200, "a read");
        assert_ne!(status_of(routes(false), Method::POST, "/control/deal").await, 404, "the funding deal");
    }
}
