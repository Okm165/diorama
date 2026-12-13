//! The pool keeper's error taxonomy.
use axum::http::StatusCode;
use axum::response::IntoResponse;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Config(#[from] diorama_config::ConfigError),

    #[error(transparent)]
    Rpc(#[from] diorama_anvil::Error),

    #[error(transparent)]
    Shell(#[from] diorama_devnet::engine::ShellFault),

    /// Built only by the `From` below, which drops the request URL from
    /// reqwest's own message.
    #[error("http transport failed")]
    Http(#[source] reqwest::Error),

    /// A refusal of the caller's request, its reason served verbatim.
    #[error("{reason}")]
    BadRequest { reason: String },

    /// A route that needs wiring the deployment did not provide.
    #[error("{what} is not configured for this deployment")]
    NotConfigured { what: &'static str },

    /// A money step would leave the decimal range: refused cleanly.
    #[error("amount overflow: {what}")]
    Overflow { what: &'static str },

    /// The keeper could not move a pool: its inventory, the pool's liquidity,
    /// a silent venue (`crate::arbitrage::Fault` names which).
    #[error(transparent)]
    Arbitrage(Box<crate::arbitrage::Fault>),

    /// The run book refused (outside a run, a conflict, an unknown run).
    #[error(transparent)]
    Run(#[from] diorama_devnet::Error),
}

impl From<reqwest::Error> for Error {
    fn from(source: reqwest::Error) -> Self {
        Self::Http(source.without_url())
    }
}

impl Error {
    /// A refused request with its reason.
    pub(crate) fn bad_request(reason: impl Into<String>) -> Self {
        Self::BadRequest {
            reason: reason.into(),
        }
    }
}

/// The crate's result.
pub type Result<T, E = Error> = std::result::Result<T, E>;

impl IntoResponse for Error {
    /// A refused request is 400, an absent wiring or a move the chain's state
    /// refuses 409, a transport fault at a boundary 502, anything else 500.
    fn into_response(self) -> axum::response::Response {
        let status = match &self {
            Error::BadRequest { .. } | Error::Overflow { .. } => StatusCode::BAD_REQUEST,
            Error::NotConfigured { .. } | Error::Arbitrage(_) => StatusCode::CONFLICT,
            Error::Rpc(_) | Error::Http(_) => StatusCode::BAD_GATEWAY,
            Error::Config(_) | Error::Shell(_) => StatusCode::INTERNAL_SERVER_ERROR,
            Error::Run(e) => diorama_devnet::handlers::devnet_status(e).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        };
        if status == StatusCode::INTERNAL_SERVER_ERROR {
            tracing::error!(error = %self, "request failed");
        }
        (status, self.to_string()).into_response()
    }
}
