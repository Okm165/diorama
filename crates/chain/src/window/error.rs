//! The HyperEVM follower's error taxonomy (boundary-discipline).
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

    /// The engine admin's HTTP transport (a feed hold's read of the source).
    /// Built only by the `From` below, which drops the request URL from
    /// reqwest's own message.
    #[error("http transport failed")]
    Http(#[source] reqwest::Error),

    /// A refusal of the caller's request, its reason served verbatim.
    #[error("{reason}")]
    BadRequest { reason: String },

    /// A read for a target the engine does not have (a feed name): 404.
    #[error("not found: {what}")]
    NotFound { what: String },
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
    /// A transport fault on any node call, however the call's layer wrapped
    /// it ([`diorama_anvil::Error::is_transport`]).
    pub(crate) fn is_transport(&self) -> bool {
        match self {
            Self::Rpc(e) | Self::Devnet(diorama_devnet::Error::Rpc(e)) => e.is_transport(),
            _ => false,
        }
    }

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
mod shell_fault {
    use super::*;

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
