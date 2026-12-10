//! The market core's faults: arithmetic that cannot be done, and a rule or a
//! parameter the inputs do not carry. Each names what it was computing; an
//! adapter folds them into its own taxonomy one to one.

/// A fault of the core's arithmetic or of its inputs.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// A request the engine refuses (the venue's own wording where it has
    /// one): nothing moved. `refusal` is the kind, which each venue's adapter
    /// maps to its own code or status; the reason is only ever served.
    #[error("{reason}")]
    BadRequest { reason: String, refusal: Refusal },

    /// No live market context for the coin (no mark, no oracle).
    #[error("no live market context for `{coin}`")]
    NoMarket { coin: String },

    /// The market plane has not landed yet: retry, nothing is wrong.
    #[error("the market plane is warming up (no venue data yet)")]
    Warming,

    /// A panic happened while the engine's state was locked: the value may
    /// be mid-update, so it is refused loudly, never recovered silently.
    #[error("shared state `{what}` is poisoned (a panic occurred mid-update)")]
    Poisoned { what: &'static str },

    #[error("amount overflow: {what}")]
    Overflow { what: &'static str },

    #[error("division by zero: {what}")]
    DivideByZero { what: &'static str },

    /// A rule the venue's instance does not define (a close-out level under a
    /// tiered schedule).
    #[error("{what} is not configured for this deployment")]
    NotConfigured { what: &'static str },

    /// A fault the venue's adapter reported (its store, its source).
    #[error("{reason}")]
    Venue { reason: String },

    /// A parameter the instrument does not carry (a zero max leverage).
    #[error("not found: {what}")]
    NotFound { what: String },
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// The kind of a refusal, named where the engine refuses. A venue answers a
/// refused order in its own vocabulary (Hyperliquid's error strings,
/// Lighter's `canceled-…` statuses and codes); the adapter maps this kind and
/// never reads the reason's text, so a reworded reason cannot change what a
/// venue serves. A refusal no venue distinguishes is a [`Refusal::Request`].
/// It is persisted with an order a venue records as refused
/// (`crate::engine::order::TerminalStatus::Rejected`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Refusal {
    /// A request the rules refuse that no venue answers by kind (its reason
    /// says which).
    Request,
    /// A reduce-only order that would increase its position.
    ReduceOnly,
    /// The account cannot carry the order: its initial margin, or the
    /// leverage tier the resulting position would need.
    Margin,
    /// A post-only order that would take, or cannot rest.
    PostOnly,
    /// An immediate order with nothing to take at its limit.
    NoLiquidity,
    /// A limit price outside the venue's band around the oracle.
    OracleBand,
    /// An order below its market's least size or value (Lighter judges it
    /// for an order that may rest, Hyperliquid for every order: its $10).
    BelowMinimum,
    /// A limit price outside the venue's fat-finger band around the mark and
    /// the book's best opposite price.
    FatFinger,
    /// A price off the market's tick grid.
    Tick,
    /// A trigger order's trigger price: not positive, or on the wrong side of
    /// the mid for its kind.
    TriggerPrice,
    /// A spot order the account's free balance cannot hold.
    SpotBalance,
}

impl Error {
    /// A refusal no venue distinguishes by kind, with its reason.
    pub fn bad_request(reason: impl Into<String>) -> Self {
        Self::refused(Refusal::Request, reason)
    }

    /// A refusal of `kind`, with its reason.
    pub fn refused(refusal: Refusal, reason: impl Into<String>) -> Self {
        Self::BadRequest {
            reason: reason.into(),
            refusal,
        }
    }

    /// The refusal's kind (`None`: the fault is not a refusal).
    #[must_use]
    pub fn refusal(&self) -> Option<Refusal> {
        match self {
            Self::BadRequest { refusal, .. } => Some(*refusal),
            Self::NoMarket { .. }
            | Self::Warming
            | Self::Poisoned { .. }
            | Self::Overflow { .. }
            | Self::DivideByZero { .. }
            | Self::NotConfigured { .. }
            | Self::Venue { .. }
            | Self::NotFound { .. } => None,
        }
    }
}
