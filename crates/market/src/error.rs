//! The market core's faults: arithmetic that cannot be done, and a rule or a
//! parameter the inputs do not carry. Each names what it was computing; an
//! adapter folds them into its own taxonomy one to one.

/// A fault of the core's arithmetic or of its inputs.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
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
