//! The Iris-compatible API (8095, §15.4): the local substitution for Circle's
//! attestation service, serving Circle's own shapes (its API reference,
//! `GET /v2/messages`) so a client of the real service reads it unchanged.
//!
//! Served paths:
//!
//! - `GET /v2/messages/{sourceDomain}?transactionHash=0x…`. Unknown tx →
//!   **404** `{"error":"Message not found for provided parameters"}` (Circle:
//!   "Don't treat 404 as a failure"); otherwise one entry per burn,
//!   `{"message":"0x…","attestation":"0x…","status":"complete"}` once signed
//!   and `{"message":"0x","attestation":"PENDING","status":"pending_confirmations"}`
//!   while the emulated PENDING window is open, each with the mirror's
//!   `burnLogIndex`.
//! - `GET /v2/publicKeys` — `{"publicKeys":[{"publicKey":"0x04…","cctpVersion":2}]}`
//!   with the devnet attester's 66-byte uncompressed key.
//! - `GET /v2/burn/USDC/fees/{source}/{destination}` — the lane's configured
//!   fee table, else the measured pair (`0→19` = `[{1000,1},{2000,0}]`,
//!   `19→0` = `[{1000,0},{2000,0}]`); a configured lane with neither 404s.
//! - `GET /v2/fastBurn/USDC/allowance` — `{allowance, lastUpdated}`: the one
//!   global Fast Transfer allowance remaining, as Circle serves it (with or
//!   without a `sourceDomain`, which it ignores: measured 2026-12-10 against
//!   iris-api.circle.com). The unit's starting figure (or the control set
//!   point) less the Fast burns not yet final.
//!
//! This module owns only the Iris vocabulary: the store's faults map to 500s
//! here, and the exact 404 body lives in one place ([`IrisError::not_found`]).
use crate::attester::Attester;
use crate::chains::{Domain, FINALITY_THRESHOLD_FINALIZED};
use crate::error::{Error, Result};
use crate::store::{MessageRecord, RelayState, Store};
use alloy_primitives::{B256, U256};
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Everything the Iris routes read.
pub struct IrisState {
    pub store: Arc<Store>,
    pub attester: Arc<Attester>,
    /// Both served chains: the reattest route anchors the fresh expiration at
    /// the *destination's* head (the field is checked there, §15.1).
    pub chains: Vec<crate::chains::Chain>,
    /// The configured directed lanes. The fee route is served only for a
    /// configured lane, never for an arbitrary domain pair.
    pub(crate) lanes: Vec<crate::service::Lane>,
    /// The configured expiration window (0 = no expiry; the same value the
    /// watcher signs with).
    pub expiration_blocks: u64,
    /// The Fast Transfer allowance the bridge starts from (USDC): a deployment
    /// fact, not a code constant (Circle's live figure rolls); the store's set
    /// point replaces it and its Fast burns are taken from it.
    pub fast_burn_allowance: f64,
}

/// The Iris router (8095), every request it answers logged
/// (`diorama_config::served`: a consumer's surface).
pub fn router(state: Arc<IrisState>) -> Router {
    let router = Router::new()
        .route("/healthz", get(healthz))
        .route("/v2/publicKeys", get(public_keys))
        .route("/v2/burn/USDC/fees/{source}/{destination}", get(fees))
        .route("/v2/fastBurn/USDC/allowance", get(allowance))
        .route("/v2/messages/{source_domain}", get(messages))
        .route("/v2/reattest/{nonce}", post(reattest))
        .with_state(state);
    diorama_config::served::logged("iris", diorama_config::served::Requests::Api, router)
}

pub async fn healthz() -> &'static str {
    "ok"
}

/// Serve one router on one listener (the bin's two ports): the same boundary
/// shape the engines' shell has (bind / serve faults, one listening line),
/// kept local — this crate's closure is anvil + config only (the fitness
/// gate pins it), so the shared fault type is out of reach by design.
pub async fn serve(addr: String, router: Router) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|source| Error::Bind {
            addr: addr.clone(),
            source,
        })?;
    tracing::info!(addr, "cctp http api listening");
    axum::serve(listener, router)
        .await
        .map_err(|source| Error::Io {
            what: "cctp http api",
            path: addr.into(),
            source,
        })
}

// ---- response shapes (the measured wire forms, §16.2) ----------------------

#[derive(Debug, Serialize)]
pub(crate) struct PublicKeysResponse {
    #[serde(rename = "publicKeys")]
    pub public_keys: Vec<PublicKeyEntry>,
}

#[derive(Debug, Serialize)]
pub(crate) struct PublicKeyEntry {
    #[serde(rename = "publicKey")]
    pub public_key: String,
    #[serde(rename = "cctpVersion")]
    pub cctp_version: u8,
}

#[derive(Debug, Serialize, PartialEq, Eq, Clone)]
pub(crate) struct FeeEntry {
    #[serde(rename = "finalityThreshold")]
    pub finality_threshold: u32,
    #[serde(rename = "minimumFee")]
    pub minimum_fee: u64,
}

#[derive(Debug, Serialize)]
pub(crate) struct AllowanceResponse {
    pub allowance: f64,
    #[serde(rename = "lastUpdated")]
    pub last_updated: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct MessagesResponse {
    pub messages: Vec<MessageEntry>,
}

/// The attestation Circle serves for a message it has not signed yet.
pub(crate) const PENDING: &str = "PENDING";

#[derive(Debug, Serialize)]
pub(crate) struct MessageEntry {
    /// The hex message; `0x` while pending (Circle's schema: "`0x` if the
    /// attestation is not yet available").
    pub message: String,
    /// The 65-byte hex once signed; [`PENDING`] until then.
    pub attestation: String,
    /// `complete` once signed; `pending_confirmations` until then.
    pub status: &'static str,
    /// The source log's index inside its transaction. Circle's live Iris does
    /// not need it (its nonces are unique); the mirror adds it so a client can
    /// select the right message when one transaction emitted several burns.
    #[serde(rename = "burnLogIndex")]
    pub burn_log_index: u64,
}

#[derive(Debug, Serialize)]
struct IrisErrorBody {
    error: String,
}

/// The Iris boundary's own refusal vocabulary (status + the exact body the
/// live API serves for it).
#[derive(Debug)]
pub(crate) struct IrisError {
    status: axum::http::StatusCode,
    error: String,
}

impl IrisError {
    /// The exact live 404 body, byte for byte: Circle's "not yet observed,
    /// keep polling".
    pub fn not_found() -> Self {
        Self {
            status: axum::http::StatusCode::NOT_FOUND,
            error: "Message not found for provided parameters".into(),
        }
    }

    fn not_found_what(what: String) -> Self {
        Self {
            status: axum::http::StatusCode::NOT_FOUND,
            error: what,
        }
    }

    fn bad_request(reason: impl Into<String>) -> Self {
        Self {
            status: axum::http::StatusCode::BAD_REQUEST,
            error: reason.into(),
        }
    }

    fn internal(e: &Error) -> Self {
        tracing::error!(error = %e, "iris request failed");
        Self {
            status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            error: e.to_string(),
        }
    }
}

impl IntoResponse for IrisError {
    fn into_response(self) -> Response {
        (self.status, Json(IrisErrorBody { error: self.error })).into_response()
    }
}

// ---- handlers --------------------------------------------------------------

async fn public_keys(State(state): State<Arc<IrisState>>) -> Json<PublicKeysResponse> {
    Json(PublicKeysResponse {
        public_keys: vec![PublicKeyEntry {
            public_key: state.attester.public_key_hex(),
            cctp_version: 2,
        }],
    })
}

async fn fees(
    State(state): State<Arc<IrisState>>,
    Path((source, destination)): Path<(u32, u32)>,
) -> Result<Json<Vec<FeeEntry>>, IrisError> {
    let configured = state
        .lanes
        .iter()
        .find(|lane| lane.source == Domain(source) && lane.destination == Domain(destination));
    let Some(lane) = configured else {
        return Err(IrisError::not_found_what(format!(
            "no fee data for sourceDomain {source}, destinationDomain {destination}"
        )));
    };
    // A lane's own configured table is served. A configured lane without one
    // has no honest fee answer — the route 404s rather than inventing a zero
    // table.
    let Some(entries) = lane.fee_table() else {
        return Err(IrisError::not_found_what(format!(
            "no fee data for sourceDomain {source}, destinationDomain {destination}"
        )));
    };
    Ok(Json(entries))
}

/// A query (`sourceDomain`) is accepted and ignored, as Circle's is: the pool
/// is global.
async fn allowance(State(state): State<Arc<IrisState>>) -> Result<Json<AllowanceResponse>, IrisError> {
    let configured = crate::service::usdc_base_units(state.fast_burn_allowance);
    let remaining = state
        .store
        .with(|s| Ok(s.fast_allowance(configured)))
        .map_err(|e| IrisError::internal(&e))?;
    Ok(Json(AllowanceResponse {
        allowance: remaining as f64 / 1_000_000.0,
        last_updated: iso8601_ms(crate::now_ms())?,
    }))
}

#[derive(Debug, Deserialize)]
pub(crate) struct MessageQuery {
    #[serde(rename = "transactionHash")]
    pub transaction_hash: Option<String>,
}

pub(crate) async fn messages(
    State(state): State<Arc<IrisState>>,
    Path(source_domain): Path<Domain>,
    Query(query): Query<MessageQuery>,
) -> Result<Json<MessagesResponse>, IrisError> {
    let Some(raw_hash) = query.transaction_hash else {
        return Err(IrisError::bad_request("transactionHash is required"));
    };
    let hash = raw_hash.parse::<alloy_primitives::B256>().map_err(|_| {
        IrisError::bad_request(format!(
            "transactionHash `{raw_hash}` is not a 32-byte hex hash"
        ))
    })?;
    // A transaction can emit more than one `MessageSent`; serve every message
    // it produced. Returning only the first made the second burn look already
    // relayed (its message selected the first nonce, the retry hit
    // `NonceAlreadyUsed`, and the burn was dropped).
    let records = state
        .store
        .with(|s| {
            Ok(s.messages
                .iter()
                .filter(|m| {
                    m.source_domain == source_domain
                        && m.burn_tx == hash
                        // A parked record is not a served attestation: it may be
                        // a re-orged burn or one this bridge proved unreceivable.
                        // Serving it let a second relayer mint a burn the bridge
                        // deliberately refused. `/v2/reattest` is the way back.
                        && m.state != RelayState::Parked
                })
                .cloned()
                .collect::<Vec<_>>())
        })
        .map_err(|e| IrisError::internal(&e))?;
    if records.is_empty() {
        return Err(IrisError::not_found());
    }
    Ok(Json(MessagesResponse {
        messages: records.iter().map(entry).collect(),
    }))
}

/// `POST /v2/reattest/{nonce}` — re-sign a watched message with a *fresh*
/// expiration window. The expiry revert rolled back, so the
/// nonce is unconsumed and the same nonce can be re-served; the refreshed
/// record goes back to `signed`, which is what re-arms the relayer (a
/// deliberate operator action, never a silent retry). The nonce is the burn
/// tx hash (the deterministic policy, §15.3), so the lookup matches the GET's.
async fn reattest(
    State(state): State<Arc<IrisState>>,
    Path(nonce): Path<String>,
) -> Result<Json<MessagesResponse>, IrisError> {
    let nonce = parse_nonce(&nonce)?;
    let record = find_record(&state, nonce)?;
    let expiration = fresh_expiration(&state, &record).await?;
    let message = record
        .decoded()
        .map_err(|e| IrisError::internal(&e))?
        .with_attester_fields(nonce, FINALITY_THRESHOLD_FINALIZED, U256::ZERO, expiration);
    let attestation = state
        .attester
        .sign(&message.encode())
        .map_err(|e| IrisError::internal(&e))?;
    let refreshed = refresh_record(&state, nonce, &message, attestation)?;
    tracing::warn!(%nonce, expiration = %expiration, "cctp message re-attested with a fresh expiration");
    Ok(Json(MessagesResponse {
        messages: vec![entry(&refreshed)],
    }))
}

/// The path's nonce (a 32-byte hash, the burn tx — the deterministic policy).
fn parse_nonce(raw: &str) -> Result<B256, IrisError> {
    raw.parse::<B256>()
        .map_err(|_| IrisError::bad_request(format!("nonce `{raw}` is not a 32-byte hex hash")))
}

/// The message the nonce names, or the 404.
fn find_record(state: &IrisState, nonce: B256) -> Result<MessageRecord, IrisError> {
    state
        .store
        .find_message(|m| m.nonce == nonce)
        .map_err(|e| IrisError::internal(&e))?
        .ok_or_else(IrisError::not_found)
}

/// The re-attestation's `expirationBlock`: 0 (never expires) or the
/// destination chain's head plus the configured window. The expiry revert
/// rolled back, so the nonce is unconsumed and the same nonce can be
/// re-served; the refreshed record goes back to `signed`, which is what
/// re-arms the relayer (a deliberate operator action, never a silent retry).
async fn fresh_expiration(state: &IrisState, record: &MessageRecord) -> Result<U256, IrisError> {
    if state.expiration_blocks == 0 {
        return Ok(U256::ZERO);
    }
    let destination = state
        .chains
        .iter()
        .find(|c| c.domain == record.destination_domain)
        .ok_or_else(|| IrisError::bad_request("no served chain for the message's destination"))?;
    let head = destination
        .rpc
        .block_number()
        .await
        .map_err(|e| IrisError::internal(&Error::Rpc(e)))?;
    Ok(U256::from(head.saturating_add(state.expiration_blocks)))
}

/// Write the fresh signature back and return the refreshed record (the 404
/// case: the record vanished between the read and the write).
fn refresh_record(
    state: &IrisState,
    nonce: B256,
    message: &crate::transfer::Message,
    attestation: alloy_primitives::Bytes,
) -> Result<MessageRecord, IrisError> {
    state
        .store
        .update_message(
            |m| m.nonce == nonce,
            move |rec| {
                rec.message_hash = message.keccak();
                rec.message = message.encode();
                rec.attestation = Some(attestation);
                rec.state = RelayState::Signed;
                rec.park_reason = None;
                rec.relay_tx = None;
                rec.attempts = 0;
                // The gone-observation count deliberately survives a re-arm:
                // re-arming a source-gone record and finding it gone again is
                // exactly the evidence chain the retirement proof counts, and
                // a burn that came back resets the counter on the relay path
                // (`burn_exists`), not here.
                rec.clone()
            },
        )
        .map_err(|e| IrisError::internal(&e))?
        .ok_or_else(IrisError::not_found)
}

fn entry(record: &MessageRecord) -> MessageEntry {
    let burn_log_index = record.burn_log_index;
    match record.attestation_hex() {
        Some(attestation) => MessageEntry {
            message: record.message_hex(),
            attestation,
            status: "complete",
            burn_log_index,
        },
        None => MessageEntry {
            message: "0x".into(),
            attestation: PENDING.into(),
            status: "pending_confirmations",
            burn_log_index,
        },
    }
}

// ---- ISO 8601 (the `lastUpdated` shape) ------------------------------------

/// UTC `YYYY-MM-DDTHH:MM:SS.mmmZ` from epoch milliseconds (chrono: a calendar
/// is a library's job — this replaced a hand-rolled civil-from-days). A value
/// outside the representable range is refused by name, never served as the
/// epoch (a time this process did not observe).
pub(crate) fn iso8601_ms(ms: u64) -> std::result::Result<String, IrisError> {
    let out_of_range =
        || IrisError::bad_request(format!("timestamp {ms} is outside the ISO 8601 range"));
    let ms = i64::try_from(ms).map_err(|_| out_of_range())?;
    let time = chrono::DateTime::from_timestamp_millis(ms).ok_or_else(out_of_range)?;
    Ok(time.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{MessageRecord, RelayState};
    use crate::transfer::measured_fees;
    use crate::transfer::tests_support::sample_raw_message;
    use crate::transfer::Message;
    use alloy_primitives::{Bytes, B256};

    fn record(signed: bool) -> MessageRecord {
        let message = Message::decode(&sample_raw_message())
            .unwrap()
            .with_attester_fields(
                B256::repeat_byte(0xab),
                2000,
                Default::default(),
                Default::default(),
            );
        MessageRecord {
            source_domain: Domain(0),
            destination_domain: Domain(19),
            nonce: B256::repeat_byte(0xab),
            burn_tx: B256::repeat_byte(0xab),
            burn_log_index: 0,
            burn_block: 1,
            raw_message: sample_raw_message(),
            message_hash: message.keccak(),
            message: message.encode(),
            attestation: signed.then(|| Bytes::from(vec![7u8; 65])),
            state: if signed {
                RelayState::Signed
            } else {
                RelayState::Pending
            },
            created_ms: 0,
            attest_after_ms: 0,
            attest_at_block: None,
            fast: None,
            relay_tx: None,
            relayed_ms: None,
            attempts: 0,
            park_reason: None,
            source_gone_observations: 0,
        }
    }

    /// The measured wire shapes, asserted as exact JSON.
    #[test]
    fn response_shapes_are_the_measured_ones() {
        let keys = PublicKeysResponse {
            public_keys: vec![PublicKeyEntry {
                public_key: "0x04aa".into(),
                cctp_version: 2,
            }],
        };
        assert_eq!(
            serde_json::to_string(&keys).unwrap(),
            r#"{"publicKeys":[{"publicKey":"0x04aa","cctpVersion":2}]}"#
        );

        let fees: Vec<FeeEntry> = measured_fees(0, 19).unwrap().into_iter().collect();
        assert_eq!(
            serde_json::to_string(&fees).unwrap(),
            r#"[{"finalityThreshold":1000,"minimumFee":1},{"finalityThreshold":2000,"minimumFee":0}]"#
        );

        let pending = MessagesResponse {
            messages: vec![entry(&record(false))],
        };
        let parsed: serde_json::Value = serde_json::to_value(&pending).unwrap();
        assert_eq!(
            parsed["messages"][0],
            serde_json::json!({
                "message": "0x",
                "attestation": "PENDING",
                "status": "pending_confirmations",
                "burnLogIndex": 0
            }),
            "Circle's pending entry"
        );
        let signed = MessagesResponse {
            messages: vec![entry(&record(true))],
        };
        let parsed: serde_json::Value = serde_json::to_value(&signed).unwrap();
        assert_eq!(
            parsed["messages"][0]["attestation"],
            serde_json::Value::String(format!("0x{}", "07".repeat(65)))
        );
        assert_eq!(parsed["messages"][0]["status"], "complete");
        assert_eq!(parsed["messages"][0]["message"], record(true).message_hex());

        let allowance = AllowanceResponse {
            allowance: 42.5,
            last_updated: iso8601_ms(0).unwrap(),
        };
        assert_eq!(
            serde_json::to_string(&allowance).unwrap(),
            r#"{"allowance":42.5,"lastUpdated":"1970-01-01T00:00:00.000Z"}"#
        );
    }

    /// The fee route is lane-scoped: a configured pair is served (the
    /// measured 0→19 table), an unconfigured pair is the exact Iris 404. This
    /// closes the "burn on a lane no watcher serves" path.
    #[tokio::test]
    async fn fees_are_served_only_for_configured_lanes() {
        let (state, _, dir) = iris_state("fees");
        let fee = |finality_threshold, minimum_fee| diorama_config::LaneFee {
            finality_threshold,
            minimum_fee,
        };
        let state = Arc::new(IrisState {
            store: state.store.clone(),
            attester: state.attester.clone(),
            chains: Vec::new(),
            lanes: vec![crate::service::Lane {
                source: Domain(0),
                destination: Domain(19),
                fees: vec![fee(1000, 1), fee(2000, 0)],
            }],
            expiration_blocks: 0,
            fast_burn_allowance: 1_000_000_000.0,
        });
        let served = fees(State(state.clone()), Path((0, 19)))
            .await
            .expect("the configured lane is served");
        assert_eq!(served.0.len(), 2);
        assert_eq!(served.0[0].minimum_fee, 1, "the measured 0→19 fast fee");
        let refused = fees(State(state), Path((19, 0)))
            .await
            .expect_err("an unconfigured lane is a 404");
        assert_eq!(refused.status, axum::http::StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A configured lane without a fee table has no honest answer: the route
    /// 404s instead of inventing a zero table.
    #[tokio::test]
    async fn a_configured_lane_without_fee_data_is_refused() {
        let (state, _, dir) = iris_state("fees-unpriced");
        let state = Arc::new(IrisState {
            store: state.store.clone(),
            attester: state.attester.clone(),
            chains: Vec::new(),
            lanes: vec![crate::service::Lane {
                source: Domain(1),
                destination: Domain(2),
                fees: Vec::new(),
            }],
            expiration_blocks: 0,
            fast_burn_allowance: 1_000_000_000.0,
        });
        let refused = fees(State(state), Path((1, 2)))
            .await
            .expect_err("no configured table: a 404");
        assert_eq!(refused.status, axum::http::StatusCode::NOT_FOUND);
        assert!(refused.error.contains("no fee data"), "{}", refused.error);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A lane's configured table is served verbatim.
    #[tokio::test]
    async fn a_lane_serves_its_configured_fee_table() {
        let (state, _, dir) = iris_state("fees-configured");
        let state = Arc::new(IrisState {
            store: state.store.clone(),
            attester: state.attester.clone(),
            chains: Vec::new(),
            lanes: vec![crate::service::Lane {
                source: Domain(1),
                destination: Domain(2),
                fees: vec![diorama_config::LaneFee {
                    finality_threshold: 2000,
                    minimum_fee: 7,
                }],
            }],
            expiration_blocks: 0,
            fast_burn_allowance: 1_000_000_000.0,
        });
        let served = fees(State(state), Path((1, 2)))
            .await
            .expect("the configured table is served");
        assert_eq!(
            served.0,
            vec![FeeEntry {
                finality_threshold: 2000,
                minimum_fee: 7,
            }]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The allowance is the deployment's configured figure, not a code
    /// constant: the same route serves whatever the instance pinned.
    #[tokio::test]
    async fn the_allowance_is_the_configured_value() {
        let (state, _, dir) = iris_state("allowance");
        let chain = crate::chains::Chain::ethereum(
            "http://127.0.0.1:1",
            std::time::Duration::from_secs(1),
            diorama_anvil::PoolPolicy::default(),
        )
        .unwrap();
        let state = Arc::new(IrisState {
            store: state.store.clone(),
            attester: state.attester.clone(),
            chains: vec![chain],
            lanes: Vec::new(),
            expiration_blocks: 0,
            fast_burn_allowance: 42.5,
        });
        let served = allowance(State(state.clone())).await.expect("served without a query, as Circle's");
        assert_eq!(served.0.allowance, 42.5, "nothing in flight: the unit's figure");
        // A Fast burn in flight holds its amount until its finality returns it.
        let mut fast = record(true);
        fast.fast = Some(crate::store::FastTerms { debit: 2_500_000, credit_at_block: 100, credited: false });
        state
            .store
            .with(|s| {
                s.messages.push(fast);
                Ok(())
            })
            .unwrap();
        assert_eq!(allowance(State(state.clone())).await.unwrap().0.allowance, 40.0, "42.5 less the 2.5 in flight");
        state
            .store
            .with(|s| {
                s.messages.iter_mut().filter_map(|m| m.fast.as_mut()).for_each(|f| f.credited = true);
                Ok(())
            })
            .unwrap();
        assert_eq!(allowance(State(state)).await.unwrap().0.allowance, 42.5, "its finality credits it back");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The 404 body Circle serves for an unknown transaction, byte for byte.
    #[test]
    fn not_found_is_the_live_body() {
        let error = IrisError::not_found();
        assert_eq!(error.status, axum::http::StatusCode::NOT_FOUND);
        assert_eq!(error.error, "Message not found for provided parameters");
    }

    /// A scratch Iris state on a fresh per-test temp dir (the tests may run
    /// concurrently).
    fn iris_state(name: &str) -> (Arc<IrisState>, Arc<Store>, std::path::PathBuf) {
        let dir = crate::test_dir(&format!("iris-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Arc::new(Store::load(dir.join("cctp.json")).unwrap());
        let state = Arc::new(IrisState {
            store: store.clone(),
            attester: Arc::new(crate::attester::Attester::from_seed("iris-test").unwrap()),
            chains: Vec::new(),
            lanes: Vec::new(),
            expiration_blocks: 0,
            fast_burn_allowance: 1_000_000_000.0,
        });
        (state, store, dir)
    }

    /// The messages handler's three answers: unknown → the exact 404 (Circle's
    /// "keep polling"), pending → `attestation: "PENDING"`, signed → the hex;
    /// a wrong domain is not the same lookup.
    #[tokio::test]
    async fn messages_handler_serves_404_pending_and_signed() {
        let (state, store, dir) = iris_state("messages");
        let tx = B256::repeat_byte(0xab);
        let query = || MessageQuery {
            transaction_hash: Some(tx.to_string()),
        };

        let err = messages(State(state.clone()), Path(Domain(0)), Query(query()))
            .await
            .unwrap_err();
        assert_eq!(err.status, axum::http::StatusCode::NOT_FOUND);
        assert_eq!(err.error, "Message not found for provided parameters");

        store
            .with(|s| {
                s.messages.push(record(false));
                Ok(())
            })
            .unwrap();
        let served = messages(State(state.clone()), Path(Domain(0)), Query(query()))
            .await
            .unwrap();
        assert_eq!(
            served.0.messages[0].attestation, PENDING,
            "pending serves PENDING"
        );

        store
            .with(|s| {
                s.messages[0].attestation = Some(Bytes::from(vec![9u8; 65]));
                s.messages[0].state = RelayState::Signed;
                Ok(())
            })
            .unwrap();
        let served = messages(State(state.clone()), Path(Domain(0)), Query(query()))
            .await
            .unwrap();
        assert_eq!(
            served.0.messages[0].attestation,
            format!("0x{}", "09".repeat(65))
        );

        let err = messages(State(state), Path(Domain(19)), Query(query()))
            .await
            .unwrap_err();
        assert_eq!(err.status, axum::http::StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One transaction can emit two burns. Iris must serve both, and a parked
    /// record must not be served (it may be a re-orged burn the bridge
    /// deliberately refused).
    // One fixture transaction with two burns and a parked record; the three
    // assertions share setup that splitting would duplicate.
    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn messages_serves_every_burn_in_a_transaction_and_hides_parked_records() {
        let (state, store, dir) = iris_state("multi");
        let tx = B256::repeat_byte(0xab);
        store
            .with(|s| {
                let mut first = record(false);
                first.burn_tx = tx;
                first.nonce = B256::repeat_byte(0x01);
                first.burn_log_index = 0;
                let mut second = record(false);
                second.burn_tx = tx;
                second.nonce = B256::repeat_byte(0x02);
                second.burn_log_index = 1;
                s.messages.push(first);
                s.messages.push(second);
                Ok(())
            })
            .unwrap();
        let served = messages(
            State(state.clone()),
            Path(Domain(0)),
            Query(MessageQuery {
                transaction_hash: Some(tx.to_string()),
            }),
        )
        .await
        .expect("both burns are served");
        assert_eq!(served.0.messages.len(), 2);
        assert_eq!(served.0.messages[0].burn_log_index, 0);
        assert_eq!(served.0.messages[1].burn_log_index, 1);

        store
            .with(|s| {
                s.messages[0].state = RelayState::Parked;
                s.messages[0].park_reason = Some("re-orged".into());
                Ok(())
            })
            .unwrap();
        let served = messages(
            State(state.clone()),
            Path(Domain(0)),
            Query(MessageQuery {
                transaction_hash: Some(tx.to_string()),
            }),
        )
        .await
        .expect("the live burn is still served");
        assert_eq!(served.0.messages.len(), 1);
        assert_eq!(served.0.messages[0].burn_log_index, 1);

        // **A handed-off record is the opposite of parked**: the burn is valid
        // and another integrator is its `destinationCaller` (a cross-chain
        // recovery's wrapper). Production Circle attests such a message and
        // delivers none, so the mirror must serve it or the designated caller
        // has no attestation to deliver — the lane would be dead end to end.
        store
            .with(|s| {
                s.messages[0] = {
                    let mut handed = record(true);
                    handed.burn_tx = tx;
                    handed.nonce = B256::repeat_byte(0x01);
                    handed.burn_log_index = 0;
                    handed.state = RelayState::HandedOff;
                    handed
                };
                Ok(())
            })
            .unwrap();
        let served = messages(
            State(state),
            Path(Domain(0)),
            Query(MessageQuery {
                transaction_hash: Some(tx.to_string()),
            }),
        )
        .await
        .expect("a handed-off burn is served");
        assert_eq!(served.0.messages.len(), 2);
        assert_eq!(
            served.0.messages[0].status, "complete",
            "the handed-off record's attestation is what its destinationCaller delivers"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `POST /v2/reattest/{nonce}`: a parked message is re-signed and re-armed
    /// (`signed`), the expiration window is fresh, the attestation covers the
    /// new message bytes (with `expiration_blocks` at its default 0 the window
    /// stays 0 = no expiry); an unknown nonce is the live 404 body.
    #[tokio::test]
    async fn reattest_rearms_a_parked_message() {
        let (state, store, dir) = iris_state("reattest");
        let tx = B256::repeat_byte(0xab);
        store
            .with(|s| {
                s.messages.push(record(false));
                s.messages[0].state = RelayState::Parked;
                s.messages[0].park_reason = Some("must be re-signed".into());
                s.messages[0].relay_tx = Some(B256::repeat_byte(0x11));
                Ok(())
            })
            .unwrap();

        let refreshed = reattest(State(state.clone()), Path(tx.to_string()))
            .await
            .unwrap();
        let attestation = refreshed.0.messages[0].attestation.clone();
        assert_eq!(attestation.len(), 132, "0x + 65 bytes");
        let record = store.with(|s| Ok(s.messages[0].clone())).unwrap();
        assert_eq!(record.state, RelayState::Signed, "re-armed for the relayer");
        assert!(record.park_reason.is_none());
        assert!(record.relay_tx.is_none());
        assert_eq!(
            record.decoded().unwrap().body.expiration_block,
            U256::ZERO,
            "0 = no expiry, unchanged"
        );

        let err = reattest(State(state), Path(B256::repeat_byte(0x77).to_string()))
            .await
            .unwrap_err();
        assert_eq!(err.status, axum::http::StatusCode::NOT_FOUND);
        assert_eq!(err.error, "Message not found for provided parameters");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
