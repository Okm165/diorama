//! The venue's faults. A refusal Lighter's API would serve is
//! [`Error::Rejected`], carrying the code and message of Lighter's own error
//! list (docs.lighter.xyz, Data Structures, Constants and Errors:
//! <https://docs.lighter.xyz/developers/reference/data-structures-constants-and-errors>),
//! served as `400 {"code", "message"}` (the `ResultCode` shape). Everything
//! else is this process's own fault.
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

/// One of Lighter's error codes and its message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Code {
    pub code: u32,
    pub message: &'static str,
}

impl Code {
    const fn new(code: u32, message: &'static str) -> Self {
        Self { code, message }
    }
}

/// `AppErrInvalidParam`.
pub const INVALID_PARAM: Code = Code::new(20_001, "invalid param ");
/// A read whose window does not run forward: the venue's own refusal of a
/// candle read with `start_timestamp` past `end_timestamp` (recorded
/// 2026-12-13, `fixtures/candles_inverted_window_400.json`: HTTP 400, this
/// code and this message, byte for byte).
pub const INVALID_TIMESTAMPS: Code = Code::new(22_400, "invalid timestamps: end_timestamp must be greater than start_timestamp");
/// `AppErrInactiveOrderBook`.
pub const INACTIVE_ORDER_BOOK: Code = Code::new(20_008, "order book does not exist or is delisted");
/// `AppErrInvalidAuth`: an auth token that does not parse, names no
/// registered key, has expired or is not the key's signature.
pub const INVALID_AUTH: Code = Code::new(20_013, "invalid auth");
/// `AppErrInvalidSignature`: a transaction's `Sig` is not its key's
/// signature of the transaction's hash.
pub const INVALID_SIGNATURE: Code = Code::new(21_120, "invalid signature");
/// `AppErrFailToL1Signature`: a key registration without the owner's L1
/// signature of its message.
pub const FAIL_TO_L1_SIGNATURE: Code = Code::new(21_504, "fail to l1 signature");
/// `AppErrInvalidExpireTime`.
pub const INVALID_EXPIRE_TIME: Code = Code::new(20_011, "invalid expired time");
/// `AppErrAccountNotFound`.
pub const ACCOUNT_NOT_FOUND: Code = Code::new(21_100, "account not found");
/// `AppErrInvalidAccountIndex`.
pub const INVALID_ACCOUNT_INDEX: Code = Code::new(21_102, "invalid account index");
/// `AppErrInvalidPubKey`: the key at the index is revoked or was never registered.
pub const INVALID_PUB_KEY: Code = Code::new(21_108, "invalid PublicKey, please run changePubKey");
/// `AppErrPreLiquidation`: the account is between its initial and maintenance
/// requirements and the order would grow a position or lower its health.
pub const PRE_LIQUIDATION: Code = Code::new(
    21_111,
    "account is in pre-liquidation and the transaction doesn't increase the account health",
);
/// `AppErrInvalidNonce`.
pub const INVALID_NONCE: Code = Code::new(21_104, "invalid nonce");
/// `AppErrWithdrawalAmountTooLow`.
pub const WITHDRAWAL_TOO_LOW: Code = Code::new(21_116, "withdrawal amount is too small");
/// `AppErrWithdrawalAmountTooHigh`.
pub const WITHDRAWAL_TOO_HIGH: Code = Code::new(21_117, "withdrawal amount is too high");
/// `AppErrRestrictedWithdrawal`.
pub const RESTRICTED_WITHDRAWAL: Code = Code::new(21_137, "Withdrawals are restricted for this asset");
/// `AppErrInvalidOrderAmount`.
pub const INVALID_ORDER_AMOUNT: Code = Code::new(21_706, "invalid order base or quote amount");
/// `AppErrNotEnoughOrderMargin`: a resting order the account cannot margin,
/// refused at the API (no nonce spent).
pub const NOT_ENOUGH_ORDER_MARGIN: Code = Code::new(21_739, "not enough margin to create the order");
/// `AppErrFatFingerPrice`.
pub const FAT_FINGER_PRICE: Code = Code::new(21_733, "order price flagged as an accidental price");
/// `AppErrTxNotFound`.
pub const TX_NOT_FOUND: Code = Code::new(21_500, "transaction not found");
/// `AppErrInvalidTxInfo`.
pub const INVALID_TX_INFO: Code = Code::new(21_501, "invalid tx info");
/// `AppErrUnsupportedTxType`.
pub const UNSUPPORTED_TX_TYPE: Code = Code::new(21_505, "unsupported tx type");

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A refusal in Lighter's own terms.
    #[error("{code}: {message}")]
    Rejected { code: u32, message: String },

    #[error(transparent)]
    Market(#[from] diorama_market::Error),

    #[error(transparent)]
    Store(#[from] diorama_devnet::Error),

    #[error(transparent)]
    Rpc(#[from] diorama_anvil::Error),

    #[error("lighter source: {0}")]
    Source(#[from] reqwest::Error),

    #[error(transparent)]
    Shell(#[from] diorama_devnet::engine::ShellFault),

    /// The venue's unit names something it cannot start with (its adapter
    /// table, its gateway chain).
    #[error("configuration: {reason}")]
    Config { reason: String },

    /// The upstream IP's request budget is spent for this minute
    /// (`diorama_market::meter`): the read is skipped, never queued, and the
    /// next pass retries.
    #[error("the upstream's request budget is spent: {what} skipped until the minute frees")]
    Metered { what: &'static str },

    #[error("decoding {what}: {source}")]
    Decode {
        what: &'static str,
        #[source]
        source: serde_json::Error,
    },
}

impl Error {
    /// A refusal with one of Lighter's codes.
    #[must_use]
    pub fn rejected(code: Code) -> Self {
        Self::Rejected {
            code: code.code,
            message: code.message.to_string(),
        }
    }

    /// A refusal with one of Lighter's codes and a detail after its message.
    #[must_use]
    pub fn rejected_with(code: Code, detail: &str) -> Self {
        Self::Rejected {
            code: code.code,
            message: format!("{}: {detail}", code.message.trim_end()),
        }
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Lighter's error document (`ResultCode`).
#[derive(Debug, serde::Serialize)]
struct ResultCode {
    code: u32,
    message: String,
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let (status, code) = match &self {
            Error::Rejected { code, .. } => (StatusCode::BAD_REQUEST, *code),
            Error::Market(diorama_market::Error::Warming) => (StatusCode::SERVICE_UNAVAILABLE, 503),
            _ => (StatusCode::INTERNAL_SERVER_ERROR, 500),
        };
        let message = match self {
            Error::Rejected { message, .. } => message,
            other => other.to_string(),
        };
        let response = (status, axum::Json(ResultCode { code, message })).into_response();
        if ANSWERS.contains(&code) {
            diorama_config::served::refusal(response, diorama_config::served::Refusal::Answer)
        } else {
            response
        }
    }
}

/// The codes that are Lighter's normal answer to what was asked, not a wrong
/// request: what does not exist (yet), and an amount below the venue's
/// minimum. The request log reads them at debug (`diorama_config::served`):
/// a client polls `account?by=l1_address` until its first deposit creates
/// the account.
const ANSWERS: [u32; 4] = [ACCOUNT_NOT_FOUND.code, TX_NOT_FOUND.code, WITHDRAWAL_TOO_LOW.code, INVALID_ORDER_AMOUNT.code];

#[cfg(test)]
mod tests {
    use super::*;
    use diorama_config::served::Refusal;

    /// Law: Lighter's normal answers (an account not found, an amount below
    /// the minimum) reach the request log as answers, a wrong request does
    /// not: one is debug, the other info.
    #[test]
    fn an_account_not_found_is_an_answer_and_a_bad_nonce_is_not() {
        let kind = |e: Error| e.into_response().extensions().get::<Refusal>().copied();
        assert_eq!(kind(Error::rejected_with(ACCOUNT_NOT_FOUND, "700")), Some(Refusal::Answer));
        assert_eq!(kind(Error::rejected(WITHDRAWAL_TOO_LOW)), Some(Refusal::Answer));
        assert_eq!(kind(Error::rejected(INVALID_NONCE)), None);
    }
}
