//! The Hyperliquid adapter's error taxonomy (boundary-discipline).
//!
//! The sub-boundaries keep their own vocabularies with their modules —
//! `diorama_anvil::Error` (the JSON-RPC boundary), `diorama_devnet::Error` (the
//! devnet plane, incl. the admin refusals) — and compose here. V itself has
//! three answers at boot: it is the venue chain, it is not (a typed refusal
//! naming what answered), or it never came up (a boot timeout).
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Config(#[from] diorama_config::ConfigError),

    #[error(transparent)]
    Rpc(#[from] diorama_anvil::Error),

    #[error(transparent)]
    Devnet(#[from] diorama_devnet::Error),

    #[error("{what}: {path}")]
    Io {
        what: &'static str,
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// The HTTP listener could not bind.
    #[error("binding the http api at {addr}")]
    Bind {
        addr: String,
        #[source]
        source: std::io::Error,
    },

    /// Anvil V answered with a different chain id: the profile would fork the
    /// wrong chain (state, addresses and the CCTP domain all follow from it).
    #[error("{anvil} is not the venue chain: chain id {got}, expected {want}")]
    WrongChain {
        anvil: &'static str,
        got: u64,
        want: u64,
    },

    // ---- the venue's public API boundary (market plane, passthrough) ------
    /// Built only by the `From` below, which drops the request URL from
    /// reqwest's own message: the venue's API upstream can be a keyed URL.
    #[error("the venue api transport failed")]
    Http(#[source] reqwest::Error),

    /// The venue refused the call (non-2xx); its body carries the reason.
    #[error("the venue api answered {status}: {body}")]
    ApiStatus { status: u16, body: String },

    /// The venue understood the request and refused it (a method-level 4xx).
    /// Every endpoint would answer the same way, so this is the venue's
    /// answer, never an endpoint fault to fail over.
    #[error("the venue refused the request ({status}): {body}")]
    ApiMethodRefusal { status: u16, body: String },

    /// Every venue API endpoint refused across every round. The last fault
    /// is kept as text so the error stays small; a throttled/gateway body is
    /// never surfaced as a successful read.
    #[error("all {attempts} venue api endpoint attempt(s) failed; last: {last}")]
    ApiExhausted { attempts: u32, last: String },

    /// Every venue API endpoint is cooling. A retry-later signal, distinct
    /// from an exhaustion so the caller can honour the delay.
    #[error("every venue api endpoint is cooling; retry in {retry_after_ms} ms")]
    ApiCooling { retry_after_ms: u64 },

    #[error("decoding a venue api response as {what}")]
    Decode {
        what: &'static str,
        #[source]
        source: serde_json::Error,
    },

    /// A read that needs a coin's live prices and the market plane has none
    /// (and no override owns it): a named fault, never a zero price.
    #[error("no live market context for `{coin}`")]
    NoMarket { coin: String },

    // ---- request refusals (the sim maps them to 4xx) ----------------------
    /// A refusal of the caller's request. The reason carries its own surface
    /// context ("invalid info request: …" from the info boundary; the venue's
    /// own string from the order lane), so no prefix is added here — the
    /// control plane and `/info` both serve exactly what their reason says.
    #[error("{reason}")]
    BadRequest { reason: String },

    /// A control route that needs wiring the deployment did not provide.
    #[error("{what} is not configured for this deployment")]
    NotConfigured { what: &'static str },

    /// A money mutation would leave the decimal range: refused cleanly.
    /// rust_decimal panics on overflow, and a panic under the state lock
    /// poisons the whole account plane — so every arithmetic step that an
    /// input can reach is checked (measured: `Decimal::MAX` + 1 in `deal`
    /// bricked every account path until a restart).
    #[error("amount overflow: {what}")]
    Overflow { what: &'static str },

    /// A division by zero: refused cleanly (rust_decimal's `/` panics on it,
    /// the same measured hazard as the overflow above — a panic under the
    /// state lock poisons every account path).
    #[error("division by zero: {what}")]
    DivideByZero { what: &'static str },

    /// A market read before the first venue poll landed (or an untouched
    /// account the venue cannot answer for): warming up, 503.
    #[error("the market plane is warming up (no venue data yet)")]
    Warming,

    /// The arbitrageur could not move a pool: its inventory, the pool's
    /// liquidity, a silent venue (`crate::arbitrage::Fault` names which).
    #[error(transparent)]
    Arbitrage(Box<crate::arbitrage::Fault>),

    /// A read (or an order) for a target the sim does not have (a coin with
    /// no book, a margin table id the meta lacks, an order on a coin the
    /// meta does not carry): named, 404 at the API.
    #[error("not found: {what}")]
    NotFound { what: String },

    /// A fault the venue's own adapter reported through the market core
    /// (its store, its source).
    #[error("{reason}")]
    MarketFault { reason: String },
}

/// The market core's faults, one to one onto this taxonomy's own variants:
/// an arithmetic fault or a missing rule reads exactly as it did when the
/// venue computed it itself.
impl From<diorama_market::Error> for Error {
    fn from(fault: diorama_market::Error) -> Self {
        match fault {
            diorama_market::Error::Overflow { what } => Self::Overflow { what },
            diorama_market::Error::DivideByZero { what } => Self::DivideByZero { what },
            diorama_market::Error::NotConfigured { what } => Self::NotConfigured { what },
            diorama_market::Error::NotFound { what } => Self::NotFound { what },
            diorama_market::Error::Venue { reason } => Self::MarketFault { reason },
            diorama_market::Error::BadRequest { reason, .. } => Self::BadRequest { reason },
            diorama_market::Error::NoMarket { coin } => Self::NoMarket { coin },
            diorama_market::Error::Warming => Self::Warming,
            diorama_market::Error::Poisoned { what } => {
                Self::Devnet(diorama_devnet::Error::Poisoned { what })
            }
        }
    }
}

impl From<reqwest::Error> for Error {
    /// reqwest prints the request URL in its own message, and the error chain
    /// is what a fatal fault logs.
    fn from(source: reqwest::Error) -> Self {
        Self::Http(source.without_url())
    }
}

/// The crate's result: `Result<T>` everywhere (the error is fixed).
pub type Result<T, E = Error> = std::result::Result<T, E>;

impl diorama_devnet::engine::ShellError for Error {}

// The shell contract (`diorama_devnet::engine::ShellError`): this taxonomy
// accepts the spine's shared errors — the devnet's own, the anvil boundary,
// and the shared `ShellFault`s the boot/serve helpers construct (the
// conversion is the spine's one expansion). The rest of the taxonomy stays
// this mirror's own.
diorama_devnet::shell_fault_conversion!(Error);

impl Error {
    /// A refused request with its reason — one constructor for the most
    /// common error (the routes answer it as a 400 with the reason verbatim).
    pub(crate) fn bad_request(reason: impl Into<String>) -> Self {
        Self::BadRequest {
            reason: reason.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A wrapped boundary fault keeps its cause chain (the mainnet's `Step`
    /// wrapper test pins the same rule).
    #[test]
    fn a_wrapped_fault_keeps_its_cause_chain() {
        let io = std::io::Error::new(std::io::ErrorKind::NotFound, "missing");
        let e = Error::Io {
            what: "journal directory",
            path: "/tmp/x".into(),
            source: io,
        };
        let source = std::error::Error::source(&e).expect("source is preserved");
        assert!(source.to_string().contains("missing"), "{source}");
    }
}

#[cfg(test)]
mod size_guard {
    use super::*;

    /// The error travels in every `Result` on the hot paths; clippy's
    /// `result_large_err` threshold is 128 bytes (the mainnet's mirror test
    /// pins its own enum the same way).
    #[test]
    fn error_size_is_bounded() {
        assert!(
            std::mem::size_of::<Error>() <= 128,
            "venue Error grew to {} bytes",
            std::mem::size_of::<Error>()
        );
    }
    /// The spine's shared fault converts into this taxonomy, this mirror's
    /// message and all (the other mirror's test pins its own wording).
    #[test]
    fn the_shell_fault_converts_into_the_taxonomy() {
        let e: Error = diorama_devnet::engine::ShellFault::WrongChain {
            anvil: "anvil-v",
            got: 1,
            want: 999,
        }
        .into();
        assert!(
            matches!(
                e,
                Error::WrongChain {
                    got: 1,
                    want: 999,
                    ..
                }
            ),
            "{e}"
        );
        assert!(e.to_string().contains("is not the venue chain"), "{e}");
    }
}

// The HTTP status each fault answers with on the venue's API.
diorama_devnet::http_status_map!(Error, "request failed" {
    Error::BadRequest { .. } => axum::http::StatusCode::BAD_REQUEST,
    Error::NotFound { .. } | Error::NoMarket { .. } => axum::http::StatusCode::NOT_FOUND,
    Error::NotConfigured { .. } => axum::http::StatusCode::CONFLICT,
    Error::Arbitrage(_) => axum::http::StatusCode::CONFLICT,
    Error::Rpc(_) | Error::ApiStatus { .. } | Error::ApiExhausted { .. } | Error::Http(_) => axum::http::StatusCode::BAD_GATEWAY,
    Error::ApiMethodRefusal { status, .. } => axum::http::StatusCode::from_u16(*status).unwrap_or(axum::http::StatusCode::BAD_REQUEST),
    Error::Warming => axum::http::StatusCode::SERVICE_UNAVAILABLE,
});

#[cfg(test)]
mod http_status {
    use super::*;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    /// The shared taxonomy, pinned per service (the same test name lives in
    /// the chain engines and the CCTP bridge): a request refusal is 400, a
    /// transport fault at a boundary (anvil, the venue API) is 502, an
    /// unavailable/warming state is 503, a named absence/conflict keeps its
    /// 4xx.
    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "the status-mapping table: one row per error variant, all in one place"
    )]
    fn the_http_status_mapping_follows_the_shared_convention() {
        let status = |e: Error| e.into_response().status();
        let anvil = || diorama_anvil::Error::Status {
            endpoint: "anvil-v".into(),
            method: "eth_call".into(),
            status: 503,
            body: String::new(),
        };
        assert_eq!(
            status(Error::Devnet(diorama_devnet::Error::NoCursor)),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(status(Error::bad_request("no")), StatusCode::BAD_REQUEST);
        assert_eq!(
            status(Error::NotFound {
                what: "coin".into()
            }),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status(Error::NoMarket { coin: "BTC".into() }),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status(Error::NotConfigured { what: "sim" }),
            StatusCode::CONFLICT
        );
        assert_eq!(status(Error::Rpc(anvil())), StatusCode::BAD_GATEWAY);
        assert_eq!(
            status(Error::ApiStatus {
                status: 429,
                body: "slow down".into()
            }),
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(status(Error::Warming), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            status(Error::Devnet(diorama_devnet::Error::Poisoned {
                what: "shadow registry"
            })),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            status(Error::Decode {
                what: "meta",
                source: serde_json::from_str::<i32>("nope").unwrap_err()
            }),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        // A pool move the arbitrageur could not make is the state's refusal,
        // with the fault's own words as the body.
        let silent = crate::arbitrage::Fault::NoReference {
            asset: "WHYPE".into(),
            market: "HYPE".into(),
        };
        assert_eq!(status(silent.into()), StatusCode::CONFLICT);
    }
}
