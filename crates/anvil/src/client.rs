//! Thin JSON-RPC client on alloy's official wire model: typed helpers +
//! chunked batching with per-item errors.
//!
//! Boundary rule (`answer`): a body that parses as a JSON-RPC answer *is*
//! the node's answer, whatever the HTTP status; the status only classifies
//! bodies that are not answers (gateway pages, auth walls, empty bodies).
//! Measured: drpc answers `-32601` with HTTP 400 — status-first classification
//! turned the node's typed refusal into a transport fault and the BAL→trace
//! fallback never engaged.
//!
//! Batching matters for two measured reasons: writes are 9.6-18 ms each when
//! issued one at a time, and public endpoints reject large batches with HTTP 413
//! (local reth tolerates the sizes we use here, but callers chunk regardless).
//!
//! The envelope (`Request`, `Response`, `ResponsePacket`, `ErrorPayload`, `Id`)
//! is `alloy_json_rpc`'s; the results and params are alloy's per-namespace
//! types (`alloy_rpc_types_eth`, `…-anvil`, `…-trace`, `…-txpool`). A wire
//! change upstream lands as a compile error here, never as a silent mismatch.
use crate::error::{missing_from_batch, Error, Result, RpcError};
use crate::trace::{Key, Value};
use alloy_eips::eip7928::BlockAccessList;
use alloy_json_rpc::{
    Id, Request, RequestPacket, Response, ResponsePacket, ResponsePayload, SerializedRequest,
};
use alloy_primitives::{Address, Bytes, TxKind, B256, U256, U64};
use alloy_rpc_types_anvil::{Forking, NodeInfo};
use alloy_rpc_types_eth::{
    state::StateOverride, Block, BlockNumberOrTag, Filter, Header, Log, Transaction,
    TransactionReceipt, TransactionRequest,
};
use alloy_rpc_types_trace::geth::{
    GethDebugTracingOptions, GethTrace, PreStateConfig, TraceResult,
};
use alloy_rpc_types_txpool::TxpoolStatus;
use serde::{de::DeserializeOwned, de::Error as _, Serialize};
use serde_json::value::RawValue;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::pool::{now_ms, Attempt, AttemptOutcome, EndpointPool, PoolError, PoolPolicy, Scheme, StateRead};

/// Positional params for methods that take none: the spec's `[]` (the
/// discouraged alternative is `null`, which not every node accepts). Public
/// so a batched caller can stage a no-param call beside typed ones.
pub const NO_PARAMS: [u8; 0] = [];

/// The JSON-RPC code a node answers when it does not implement a method
/// (measured: drpc answers `-32601` on HTTP 400 — see the module docs).
const METHOD_NOT_FOUND: i64 = -32601;

/// One call to send: alloy's own request object, params erased to the
/// official `RawValue` — exactly the shape a request serializes to. The id is
/// assigned per send; while staging, `Id::None`.
pub type Call = Request<Box<RawValue>>;

/// One chunk's answers: each call's raw result or its JSON-RPC error (the
/// batch's own shape; the official `RawValue` keeps the values untouched).
pub type ChunkAnswers = Vec<std::result::Result<Box<RawValue>, RpcError>>;

/// Stage a call. Params serialize to the JSON-RPC positional form: a tuple
/// for several (`(U64::from(n), true)`), a 1-tuple for one (`(raw,)`),
/// [`NO_PARAMS`] for none.
pub fn call(method: &'static str, params: impl Serialize) -> Result<Call> {
    let params = serde_json::value::to_raw_value(&params).map_err(|source| Error::Encode {
        method: method.to_string(),
        source,
    })?;
    Ok(Request::new(method, Id::None, params))
}

/// The state methods and the position of their block parameter: the reads
/// the multiplexer routes by state depth ([`StateRead`]).
const STATE_READS: [(&str, usize); 8] = [
    ("eth_getBalance", 1),
    ("eth_getCode", 1),
    ("eth_getTransactionCount", 1),
    ("eth_getStorageAt", 2),
    ("eth_call", 1),
    ("eth_getProof", 2),
    ("eth_estimateGas", 1),
    ("eth_createAccessList", 1),
];

/// The state one call reads: none for a method that reads no state; for a
/// state method, `latest` (or `pending`, or no block parameter) is the
/// latest state, a number is an archive read at it, and a hash or any other
/// tag (`safe`, `finalized`, `earliest`) an archive read of unknown depth.
/// Pure.
fn call_state_read(method: &str, params: Option<&serde_json::Value>) -> StateRead {
    let Some((_, at)) = STATE_READS.iter().find(|(name, _)| *name == method) else {
        return StateRead::None;
    };
    let block = params.and_then(|p| p.as_array()).and_then(|p| p.get(*at));
    match block {
        None | Some(serde_json::Value::Null) => StateRead::Latest,
        Some(serde_json::Value::String(tag)) => match tag.as_str() {
            "latest" | "pending" => StateRead::Latest,
            hex => u64::from_str_radix(hex.trim_start_matches("0x"), 16).map_or(StateRead::ByHash, StateRead::At),
        },
        Some(serde_json::Value::Object(named)) => match named.get("blockNumber").and_then(|n| n.as_str()) {
            Some(hex) => u64::from_str_radix(hex.trim_start_matches("0x"), 16).map_or(StateRead::ByHash, StateRead::At),
            None => StateRead::ByHash,
        },
        Some(_) => StateRead::ByHash,
    }
}

/// The state a JSON-RPC body reads: a single call's, or the most demanding
/// of a batch's (one node answers the whole body). Pure.
fn body_state_read(body: &RawValue) -> StateRead {
    let one = |value: &serde_json::Value| {
        call_state_read(value.get("method").and_then(|m| m.as_str()).unwrap_or(""), value.get("params"))
    };
    match serde_json::from_str::<serde_json::Value>(body.get()) {
        Ok(serde_json::Value::Array(calls)) => calls.iter().map(one).fold(StateRead::None, StateRead::and),
        Ok(call) => one(&call),
        Err(_) => StateRead::None,
    }
}

/// The calls one JSON-RPC body carries: a batch array's items, else one.
fn body_items(body: &RawValue) -> u64 {
    let text = body.get();
    if !text.trim_start().starts_with('[') {
        return 1;
    }
    serde_json::from_str::<Vec<&RawValue>>(text).map_or(1, |items| items.len() as u64)
}

/// The batch's sub-chunk concurrency: four bodies in flight. The batching's
/// win is the request *count* (a wide window is a handful of bodies, not one
/// per block), and the follow's 900-block window is dominated by the
/// system-tx read (45 twenty-item bodies at the public endpoint's item cap).
/// Sequential sub-batches made that window 35-65 s (measured live 2026-11-10),
/// which is slower than the source's own cadence and is what kept the replay
/// latch closed. Four concurrent bodies answer in the same per-body latency as
/// one (measured against all three configured endpoints: 2, 4 and 8 concurrent
/// bodies each completed in ~0.3-0.9 s), so the window's wall time falls by
/// roughly the concurrency. The pool still owns throttling: a body the endpoint
/// rate-limits cools that endpoint and is retried on another, so a burst cannot
/// silently exceed the measured budget.
const BATCH_CONCURRENCY: usize = 4;

/// Whether a block read carries its transactions' bodies: the RPC's own
/// `full` flag, named (a bare `true` at a call site says nothing).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Txs {
    /// Transaction hashes only.
    Hashes,
    /// Full transaction bodies.
    Full,
}

impl Txs {
    /// The wire flag (`eth_getBlockByNumber`'s second parameter).
    fn full(self) -> bool {
        matches!(self, Txs::Full)
    }
}

/// The target's automine mode: `anvil_setAutomine`'s own flag, named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Automine {
    On,
    Off,
}

/// The local anvil's item contract, measured live: 500 items per body are
/// answered (1000 too — 500 is the conservative bound the write path
/// documents). A node built from a URL in code (the mirror's own anvils)
/// carries it as its `batch_max`; an upstream node's cap is its configured
/// row, and a body is never cut wider than the node set's narrowest cap
/// ([`EndpointPool::batch_cap`]).
pub const ANVIL_BATCH_MAX_ITEMS: usize = 500;

/// The throttle's JSON-RPC code (outside the protocol ranges, like the
/// client's own synthesized codes).
const RATE_LIMIT_CODE: i64 = -32005;
/// The node's internal error: the measured retry matrix in `error` names it
/// the one node code worth retrying (measured live: the system-tx read
/// answers it transiently under load).
const INTERNAL_ERROR_CODE: i64 = -32603;
/// The retryable refusals: the throttle and the node's internal error. A
/// single error object is parsed; a batch array is scanned for the codes
/// (distinctive strings — a full parse of a large answer is not worth it).
///
/// A `-32603` carrying `invalid block height` is not an internal fault: it is
/// the node's answer about a height it does not serve (measured: every public
/// HyperEVM endpoint answers the capability audit's future-block probe this
/// way). Cooling endpoints for it turned one audit into an all-cooling pool
/// and a spurious WARN; the caller's block-unavailable predicate owns the wait.
fn is_retryable(text: &str) -> bool {
    let retryable = |error: &serde_json::Value| {
        let code = error
            .get("code")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);
        let message = error.get("message").and_then(|m| m.as_str()).unwrap_or("");
        code == RATE_LIMIT_CODE
            || (code == INTERNAL_ERROR_CODE
                && !message
                    .to_ascii_lowercase()
                    .contains("invalid block height"))
            // The public HyperEVM RPC's transient server-side execution
            // timeout (`-32000 execution aborted (timeout = 5s)`). It is an
            // endpoint fault: another endpoint may answer, and the composer
            // narrows the range. A deterministic `-32000` (a revert) is not
            // matched.
            || (code == -32000 && message.to_ascii_lowercase().contains("timeout"))
    };
    let trimmed = text.trim_start();
    if trimmed.starts_with('[') {
        // Parse the batch rather than string-searching a compact spelling: a
        // pretty-printed `"code": -32005` is the same refusal.
        return serde_json::from_str::<Vec<serde_json::Value>>(trimmed)
            .map(|items| {
                items
                    .iter()
                    .any(|item| item.get("error").is_some_and(retryable))
            })
            .unwrap_or(false);
    }
    if !trimmed.starts_with('{') {
        return false;
    }
    serde_json::from_str::<serde_json::Value>(trimmed)
        .ok()
        .and_then(|v| v.get("error").map(retryable))
        .unwrap_or(false)
}

/// An endpoint's **capability refusal** — it cannot serve this request, but
/// another provider may.
///
/// Measured live: drpc answers `-32000` / “unsupported block number” for a
/// block its free plan does not retain, while the archive endpoint serves the
/// same request. The error is a method-level JSON-RPC error by shape, so the
/// old classifier returned it as the node's answer and never tried the next
/// endpoint. These messages are provider capability, not a deterministic
/// revert: a revert (`execution reverted`) stays the node's answer and is
/// never failed over.
/// The measured `-32000` spellings of "this endpoint cannot serve that
/// block": each needle was answered for a request another pool member served,
/// never guessed from docs.
const CAPABILITY_REFUSALS: [&str; 9] = [
    "unsupported block number",
    "pruned history unavailable",
    "missing trie node",
    "header not found",
    "block not found",
    "requested block is not available",
    "historical state",
    "archive",
    "state is not available",
];

fn endpoint_capability_refusal(text: &str) -> bool {
    fn refusal(code: i64, message: &str) -> bool {
        let message = message.to_ascii_lowercase();
        let needle = |n: &str| message.contains(n);
        code == -32000 && CAPABILITY_REFUSALS.iter().any(|n| needle(n))
    }

    let trimmed = text.trim_start();
    if trimmed.starts_with('[') {
        // A batch: any item carrying a capability refusal means this endpoint
        // cannot serve the body; another endpoint can.
        return serde_json::from_str::<Vec<serde_json::Value>>(trimmed)
            .map(|items| {
                items.iter().any(|item| {
                    let Some(error) = item.get("error") else {
                        return false;
                    };
                    let code = error
                        .get("code")
                        .and_then(serde_json::Value::as_i64)
                        .unwrap_or(0);
                    let message = error.get("message").and_then(|m| m.as_str()).unwrap_or("");
                    refusal(code, message)
                })
            })
            .unwrap_or(false);
    }
    if !trimmed.starts_with('{') {
        return false;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return false;
    };
    let Some(error) = value.get("error") else {
        return false;
    };
    let code = error
        .get("code")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    let message = error.get("message").and_then(|m| m.as_str()).unwrap_or("");
    refusal(code, message)
}

/// Whether an HTTP answer is an endpoint fault rather than the node's own
/// answer: the retryable JSON-RPC refusals, an endpoint plan or capability
/// refusal (a provider that cannot retain/serve the requested block), HTTP
/// 429, or a 5xx body that is not a JSON-RPC answer (a gateway page). A
/// method-level JSON-RPC error on any status — a revert, an unknown method —
/// is the node's answer and is never failed over.
fn endpoint_fault(status: reqwest::StatusCode, text: &str) -> bool {
    // An auth wall, a wrong path, a body-size refusal or a timeout is the
    // endpoint's refusal, not the method's answer: another endpoint may serve
    // the same request. A JSON-RPC error on any status stays the node's
    // answer (the measured drpc `-32601`/HTTP 400 case).
    let endpoint_status = matches!(
        status,
        reqwest::StatusCode::UNAUTHORIZED
            | reqwest::StatusCode::FORBIDDEN
            | reqwest::StatusCode::NOT_FOUND
            | reqwest::StatusCode::REQUEST_TIMEOUT
            | reqwest::StatusCode::PAYLOAD_TOO_LARGE
            | reqwest::StatusCode::TOO_MANY_REQUESTS
    );
    // A 2xx body that is not JSON is a gateway page, not a JSON-RPC answer.
    // (A valid JSON-RPC body is always an object or an array.)
    let not_json = status.is_success() && serde_json::from_str::<serde_json::Value>(text).is_err();
    is_retryable(text)
        || endpoint_capability_refusal(text)
        || endpoint_status
        || not_json
        || (status.is_server_error() && serde_json::from_str::<serde_json::Value>(text).is_err())
}

/// What an endpoint fault's detail says of the answer: a batch's refused
/// items, each by its id and error, and how many items it answered; any other
/// body, its head. The head of a batch is its first items, so a refusal
/// behind answered ones was cut away, from the log and from every reader of
/// the detail (`Error::is_history_unavailable`). Measured 2026-12-22
/// 02:35:49Z: anvil-t answered a diff batch's warm reads and refused its
/// cold ones with `-32603` (its fork source was rolling), and the engine's
/// ERROR showed only results.
fn fault_detail(status: reqwest::StatusCode, text: &str) -> String {
    const SHOWN: usize = 3;
    let status = status.as_u16();
    let trimmed = text.trim_start();
    let items = trimmed
        .starts_with('[')
        .then(|| serde_json::from_str::<Vec<serde_json::Value>>(trimmed).ok())
        .flatten();
    let refused: Vec<String> = items
        .iter()
        .flatten()
        .filter_map(|item| {
            let error = item.get("error")?;
            let id = item
                .get("id")
                .map_or_else(|| "none".to_owned(), ToString::to_string);
            Some(format!("id {id}: {}", truncate(&error.to_string(), 300)))
        })
        .collect();
    let Some(items) = items.filter(|_| !refused.is_empty()) else {
        return format!("HTTP {status}: {}", truncate(text, 300));
    };
    let shown = refused.iter().take(SHOWN).cloned().collect::<Vec<_>>().join("; ");
    let more = match refused.len().saturating_sub(SHOWN) {
        0 => String::new(),
        more => format!("; and {more} more"),
    };
    format!(
        "HTTP {status}: {} of {} items refused: {shown}{more}",
        refused.len(),
        items.len()
    )
}

/// One HTTP client and a **read pool** of endpoints, cloned cheaply
/// (reqwest's client and the pool are `Arc`-backed).
///
/// A single-endpoint client (`new`) is the write client: its methods are the
/// same and every request goes to that one node. A pooled client
/// (`with_urls`) is the engine's **source** read client: each request starts
/// at a random healthy endpoint and, on a transport fault, a throttled
/// answer, or an endpoint-level HTTP failure, moves to the next endpoint in
/// the rotated order. A failed endpoint is cooled down by the shared
/// [`EndpointPool`] and retried in a later round. The first success wins.
///
/// Writes must use a single-endpoint client — the spine's `build_clients`
/// enforces that by construction (source pooled, target single). A pooled
/// client is not a write surface: a post-send timeout would duplicate a
/// non-idempotent write on the next endpoint.
pub struct Rpc {
    http: reqwest::Client,
    pool: Arc<EndpointPool>,
    next_id: AtomicU64,
    /// Whether this client may submit writes. A multi-endpoint read pool is
    /// not a write surface: a post-send timeout would be ambiguous and a
    /// failover would duplicate the write.
    write: bool,
    /// One turn per sender: a confirmed write holds its sender's turn from
    /// its nonce to its receipt, so one sender has one write in flight and
    /// its nonces stay in order (shared by every clone of this client).
    senders: Arc<std::sync::Mutex<std::collections::HashMap<Address, Arc<tokio::sync::Mutex<()>>>>>,
    /// How long a confirmed write waits for one attempt to mine before it is
    /// replaced ([`Rpc::write_confirmed`]; [`WRITE_WAIT`] unless a test sets
    /// it shorter).
    write_wait: Duration,
}

impl Clone for Rpc {
    fn clone(&self) -> Self {
        Self {
            http: self.http.clone(),
            pool: Arc::clone(&self.pool),
            next_id: AtomicU64::new(1),
            write: self.write,
            senders: Arc::clone(&self.senders),
            write_wait: self.write_wait,
        }
    }
}

/// How long one attempt of a confirmed write waits to mine before it is
/// replaced: above the mirror's block cadence (12 s, one block per source
/// slot), so two blocks pass, and inside the feed bridge's 120 s confirm
/// window with every replacement ([`REPLACEMENTS`]) counted.
pub const WRITE_WAIT: Duration = Duration::from_secs(30);

/// Who signs a confirmed write ([`Rpc::write_confirmed`]): the two ways a
/// writer of the mirror's chains holds its sender.
pub enum Signer<'a> {
    /// The node signs (`eth_sendTransaction`): an impersonated or unlocked
    /// sender (the pool keeper, the Hyperliquid bridge's system address).
    Node,
    /// The writer's own key signs: the complete request (chain id, nonce,
    /// gas, fees) to its raw EIP-2718 bytes, sent with
    /// `eth_sendRawTransaction` (the CCTP relayer).
    Key(&'a (dyn Fn(&TransactionRequest) -> Result<Bytes> + Send + Sync)),
}

/// The method the three block helpers share.
const BLOCK_BY_NUMBER: &str = "eth_getBlockByNumber";

/// The one method name the three call helpers share.
const ETH_CALL: &str = "eth_call";

/// A chain's fork source and block: the pin a forked node started at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkConfig {
    pub url: String,
    pub block: u64,
}

/// The pool drain's outcome: the depth the mined block carried, or an empty
/// pool (V's producer rule: an idle chain stays static; T's prepend runs the
/// same check with its timestamp step around it).
pub enum Mined {
    Block { pending: u64 },
    Empty,
}

impl Rpc {
    /// Build a **single-endpoint** client for `url`. This is the write client
    /// (the target anvil) and a one-endpoint source. It makes exactly one
    /// attempt per call: a single endpoint has no failover, and a write must
    /// never be silently retried.
    pub fn new(url: &str, timeout: Duration) -> Result<Self> {
        let pool = EndpointPool::new(
            &[url.to_string()],
            Scheme::Http,
            PoolPolicy {
                rounds: 1,
                ..PoolPolicy::default()
            },
        )?;
        Self::with_pool_inner(pool, timeout, true)
    }

    /// A write client of one endpoint whose `eth_getLogs` cap is
    /// `max_log_range` blocks (a chain's `[chains]` row's range): its range
    /// reads split under it ([`Self::logs_range`]).
    pub fn new_capped(url: &str, timeout: Duration, max_log_range: u64) -> Result<Self> {
        let mut spec = crate::pool::EndpointSpec::url(url);
        spec.max_log_range = max_log_range;
        let policy = PoolPolicy {
            rounds: 1,
            ..PoolPolicy::default()
        };
        Self::with_pool_inner(EndpointPool::from_specs([spec], Scheme::Http, policy)?, timeout, true)
    }

    /// Build a **read pool** over `urls`. Each request starts at a random
    /// healthy endpoint and fails over to the next one; the first success
    /// wins, and a failed endpoint is cooled down by the shared pool. Used by
    /// the spine for the source client only.
    pub fn with_urls(urls: &[String], timeout: Duration) -> Result<Self> {
        let pool = EndpointPool::new(urls, Scheme::Http, PoolPolicy::default())?;
        Self::with_pool_inner(pool, timeout, false)
    }

    /// Build a read client over a URL list under the deployment's shared pool
    /// policy. The configured path (CCTP chains, the beacon lane) uses this so
    /// a per-deployment round/cooldown budget is not silently replaced by the
    /// crate default.
    pub fn with_urls_and_policy(
        urls: &[String],
        timeout: Duration,
        policy: PoolPolicy,
    ) -> Result<Self> {
        let pool = EndpointPool::new(urls, Scheme::Http, policy)?;
        Self::with_pool_inner(pool, timeout, false)
    }

    /// Build a read client over an already-constructed pool. The REST and WS
    /// lanes use the same pool type; this constructor is the JSON-RPC seam.
    pub fn with_pool(pool: EndpointPool, timeout: Duration) -> Result<Self> {
        Self::with_pool_inner(pool, timeout, false)
    }

    fn with_pool_inner(pool: EndpointPool, timeout: Duration, write: bool) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|source| Error::ClientBuild { source })?;
        Ok(Self {
            http,
            pool: Arc::new(pool),
            next_id: AtomicU64::new(1),
            write,
            senders: Arc::default(),
            write_wait: WRITE_WAIT,
        })
    }

    /// This client with a confirmed write's wait per attempt set to `wait`
    /// (tests; every deployment keeps [`WRITE_WAIT`]).
    #[must_use]
    pub fn with_write_wait(mut self, wait: Duration) -> Self {
        self.write_wait = wait;
        self
    }

    /// Refuse a write on a multi-endpoint read pool.
    fn ensure_write(&self) -> Result<()> {
        if self.write {
            Ok(())
        } else {
            Err(Error::PooledWrite)
        }
    }

    /// The primary endpoint (the first declared). `/admin/epoch` and the
    /// status document read this one; the read pool may use any of them.
    pub fn url(&self) -> &str {
        self.pool.primary()
    }

    /// Every endpoint, in declaration order.
    pub fn urls(&self) -> Vec<String> {
        self.pool.urls().into_iter().map(str::to_string).collect()
    }

    /// The shared health/rotation pool (for status and diagnostics).
    pub fn pool(&self) -> &EndpointPool {
        &self.pool
    }

    fn id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    // ---- typed error constructors (one site per variant) ----------------

    fn transport(endpoint: &str, method: &str, source: reqwest::Error) -> Error {
        Error::Transport {
            endpoint: endpoint.into(),
            method: method.to_string(),
            // reqwest prints the request URL in its own message; the endpoint
            // is already named by its label.
            source: source.without_url(),
        }
    }

    fn status(endpoint: &str, method: &str, status: u16, body: &str) -> Error {
        Error::Status {
            endpoint: endpoint.into(),
            method: method.to_string(),
            status,
            body: truncate(body, 300).to_string(),
        }
    }

    fn rpc(endpoint: &str, method: &str, payload: RpcError) -> Error {
        Error::Rpc {
            endpoint: endpoint.into(),
            method: method.to_string(),
            payload,
        }
    }

    fn decode(endpoint: &str, method: &str, source: serde_json::Error) -> Error {
        Error::Decode {
            endpoint: endpoint.into(),
            method: method.to_string(),
            source,
        }
    }

    fn encode(endpoint: &str, method: &str, source: serde_json::Error) -> Error {
        Error::Encode {
            method: format!("{method} ({})", crate::endpoint_label(endpoint)),
            source,
        }
    }

    // ---- transport ------------------------------------------------------

    fn request(
        &self,
        endpoint: &str,
        method: &str,
        params: impl Serialize,
    ) -> Result<SerializedRequest> {
        // Params are method-specific; erasing them to the official `RawValue`
        // is exactly what a request serializes to anyway.
        let params = serde_json::value::to_raw_value(&params)
            .map_err(|source| Self::encode(endpoint, method, source))?;
        Request::new(method.to_string(), Id::Number(self.id()), params)
            .serialize()
            .map_err(|source| Self::encode(endpoint, method, source))
    }

    /// One HTTP round trip to **one** endpoint: the raw status and body, and
    /// the provider's rate refusal (HTTP 429/503 with its `Retry-After`) if it
    /// refused. The boundary decision belongs to [`Self::answer`] (single) /
    /// [`Self::classify`] (batch).
    async fn post_raw_at(
        &self,
        endpoint: &str,
        method: &str,
        body: &RawValue,
    ) -> Result<(reqwest::StatusCode, String, Option<crate::pool::Throttle>)> {
        let resp = self
            .http
            .post(endpoint)
            .header(reqwest::header::CONTENT_TYPE, crate::JSON_CONTENT_TYPE)
            .body(body.get().to_string())
            .send()
            .await
            .map_err(|source| Self::transport(endpoint, method, source))?;
        let status = resp.status();
        let throttle = crate::pool::is_rate_refusal(status.as_u16()).then(|| crate::pool::Throttle {
            retry_after_ms: crate::pool::retry_after_ms(
                resp.headers().get(reqwest::header::RETRY_AFTER).and_then(|value| value.to_str().ok()),
            ),
        });
        let text = resp
            .text()
            .await
            .map_err(|source| Self::transport(endpoint, method, source))?;
        Ok((status, text, throttle))
    }

    /// The read path's one send: the shared [`EndpointPool::execute`] owns
    /// admission, failover, cooldown and the per-call budget. A
    /// single-endpoint client (the target) sees exactly one attempt.
    ///
    /// A fault is a transport error, a retryable JSON-RPC refusal (`-32005`
    /// throttle / `-32603` internal), an endpoint-level HTTP refusal (auth,
    /// The capabilities a JSON-RPC method requires from the endpoint that
    /// serves it — the client's half of the capability map. A method not
    /// listed is unqualified (any endpoint serves it); `system_txs` is the
    /// one gated method today (the follow pool's measured gate: only some
    /// public endpoints answer `eth_getSystemTxsByBlockNumber`).
    fn required_capabilities(method: &str) -> &'static [&'static str] {
        match method {
            "eth_getSystemTxsByBlockNumber" => &["system_txs"],
            _ => &[],
        }
    }

    /// The admission requirement of a **batch**: the union of its items'
    /// method requirements. Whether a node takes a batch at all, and how
    /// wide, is its typed `batch_max` (a body is cut to the eligible nodes'
    /// narrowest cap before it is sent, [`EndpointPool::batch_cap`]).
    ///
    /// The union is the part that was missing: one body carries many methods,
    /// and an endpoint that serves batch transport but not one of the methods
    /// answers the whole body with a refusal for that item. Measured live
    /// 2026-11-12: the venue follow's four-item `eth_getSystemTxsByBlockNumber`
    /// batch rotated onto a pool member that claimed `batch` but not
    /// `system_txs`, and every such pass failed.
    /// The state a set of calls reads, the most demanding of theirs. Pure.
    fn calls_state_read(calls: &[Call]) -> StateRead {
        calls
            .iter()
            .map(|call| {
                let params = serde_json::from_str::<serde_json::Value>(call.params.get()).ok();
                call_state_read(call.meta.method.as_ref(), params.as_ref())
            })
            .fold(StateRead::None, StateRead::and)
    }

    fn batch_capabilities(calls: &[Call]) -> Vec<&'static str> {
        let mut required: Vec<&'static str> = Vec::new();
        for call in calls {
            for cap in Self::required_capabilities(call.meta.method.as_ref()) {
                if !required.contains(cap) {
                    required.push(*cap);
                }
            }
        }
        required
    }

    /// wrong path, 413, 429, 5xx), or a 2xx body that is not JSON-RPC (a
    /// gateway page). A valid JSON-RPC error on any status is the node's
    /// answer and is **not** failed over: it is the same answer every
    /// endpoint would give (a bad method, a revert).
    ///
    /// When every round is exhausted the call returns
    /// [`Error::EndpointsExhausted`] or [`Error::PoolCooling`] — never a
    /// throttled/plan-refusal body as a successful answer.
    async fn post_raw_throttled(
        &self,
        method: &str,
        body: &RawValue,
        required: &[&'static str],
        witness: Option<HeadWitness>,
    ) -> Result<(String, ResponsePacket)> {
        // A single endpoint has no failover: one attempt, and its body is the
        // node's answer whatever it is (the caller's `answer` classifies a
        // throttle/refusal). This preserves the write client's semantics and
        // avoids turning one node's retryable refusal into a pool outage.
        let read = body_state_read(body);
        if self.pool.len() == 1 {
            return self.post_raw_once(method, body, read, witness).await;
        }
        let attempt = RpcAttempt {
            rpc: self,
            method,
            body,
            witness,
        };
        match self.pool.execute_for(&attempt, required, read).await {
            Ok(served) => Ok((self.pool.url(served.index).to_string(), served.value)),
            Err(error) => {
                let typed = pool_error(error);
                if typed.is_block_unavailable() {
                    tracing::debug!(
                        method,
                        endpoints = self.pool.len(),
                        error = %typed,
                        "every endpoint is behind the requested block; waiting"
                    );
                } else {
                    tracing::warn!(
                        method,
                        endpoints = self.pool.len(),
                        error = %typed,
                        "every endpoint in the pool refused; surfacing a typed exhaustion"
                    );
                }
                Err(typed)
            }
        }
    }

    /// The single-endpoint path: one attempt, and the body is returned even
    /// when it is a retryable refusal (the caller classifies it as the node's
    /// answer). No failover, no retry — the write client's contract.
    async fn post_raw_once(
        &self,
        method: &str,
        body: &RawValue,
        read: StateRead,
        witness: Option<HeadWitness>,
    ) -> Result<(String, ResponsePacket)> {
        let endpoint = self.pool.url(0);
        // The one node's own row still holds: a state read it does not serve
        // is refused here, never sent; a spent rate window is a wait.
        if !self.pool.specs()[0].state.serves(read) {
            return Err(Error::Unserved {
                what: method.to_string(),
                detail: format!("{} serves {:?} state, not {read:?}", crate::endpoint_label(endpoint), self.pool.specs()[0].state),
            });
        }
        let items = body_items(body).max(1);
        let now = now_ms();
        if !self.pool.reserve_attempt(0, items, now) {
            let retry_after_ms = self.pool.spent_for_items(0, now_ms(), items).unwrap_or(1);
            return Err(Error::PoolCooling { retry_after_ms, cause: crate::pool::Wait::RateWindow });
        }
        let classified = self.attempt_admitted(0, method, body, witness).await;
        match &classified {
            Ok(_) => self.pool.record_answer(0, now, now_ms()),
            Err(Error::EndpointFault { throttle: Some(throttle), .. }) => {
                self.pool.record_throttle(0, now, throttle.retry_after_ms, now_ms());
            }
            Err(_) => self.pool.record_failure(0, now_ms()),
        }
        Ok((endpoint.to_string(), classified?))
    }

    /// One endpoint's attempt, admitted: a body that carries a head witness
    /// is this endpoint's answer only when the endpoint has reached the
    /// witness's floor. An endpoint behind it is a fault like any other — the
    /// pool cools it and the next endpoint is asked.
    async fn attempt_admitted(
        &self,
        index: usize,
        method: &str,
        body: &RawValue,
        witness: Option<HeadWitness>,
    ) -> Result<ResponsePacket> {
        let packet = self.attempt_endpoint(index, method, body).await?;
        if let Some(witness) = witness {
            witness.admit(self.pool.url(index), &packet)?;
        }
        Ok(packet)
    }

    /// One endpoint's attempt for the shared executor: the pool records the
    /// health and owns the rotation; this owns one try and its classification.
    ///
    /// **The JSON-RPC boundary is inside the attempt.** A body that is not a
    /// JSON-RPC answer is *this endpoint's* fault and must fail over, not a
    /// decode fault on an already-admitted body — measured live 2026-11-12:
    /// one HyperEVM provider answers an unsupported method with **both**
    /// `result` and `error`, which no client can parse, and the venue's log
    /// read failed the whole pass instead of trying the next endpoint.
    async fn attempt_endpoint(
        &self,
        index: usize,
        method: &str,
        body: &RawValue,
    ) -> Result<ResponsePacket> {
        let endpoint = self.pool.url(index);
        let (status, text, throttle) = match self.post_raw_at(endpoint, method, body).await {
            Ok(answer) => answer,
            Err(fault) => {
                // One line per fault is TRACE: the pool writes the
                // endpoint's minute (`endpoint minute`) with its counts.
                tracing::trace!(
                    endpoint = %crate::endpoint_label(endpoint),
                    method,
                    error = %fault,
                    "endpoint transport fault; cooling it down and trying the next endpoint"
                );
                return Err(fault);
            }
        };
        if endpoint_fault(status, &text) {
            tracing::trace!(
                endpoint = %crate::endpoint_label(endpoint),
                method,
                status = status.as_u16(),
                "endpoint fault; cooling it down and trying the next endpoint"
            );
            return Err(Error::EndpointFault {
                endpoint: endpoint.into(),
                method: method.to_string(),
                detail: fault_detail(status, &text),
                throttle,
            });
        }
        match Self::classify(endpoint, method, status, &text) {
            Ok(packet) => Ok(packet),
            Err(fault) => {
                tracing::trace!(
                    endpoint = %crate::endpoint_label(endpoint),
                    method,
                    error = %fault,
                    "endpoint answered a body that is not JSON-RPC; cooling it down and trying \
                     the next endpoint"
                );
                Err(Error::EndpointFault {
                    endpoint: endpoint.into(),
                    method: method.to_string(),
                    detail: format!("HTTP {}: {fault}", status.as_u16()),
                    throttle,
                })
            }
        }
    }
}

/// The method a head witness asks: the answering node's own head.
const BLOCK_NUMBER: &str = "eth_blockNumber";

/// A body's head witness: the two `eth_blockNumber` items that bracket its
/// reads, and the block the answering endpoint must have reached.
///
/// A pool's members do not share a head, and a state read names no block the
/// caller can trust: measured 2026-11-25 on the public HyperEVM pool, two of
/// six members ignore the block parameter and answer from their own latest
/// state, one of them 363 blocks (six minutes) behind the others, and it
/// answers a block it does not have with that state instead of an error. The
/// only statement about a read's block that every member makes truthfully is
/// its own head, so the body asks for it on both sides of the reads: every
/// read in the body was answered between the two.
#[derive(Debug, Clone, Copy)]
struct HeadWitness {
    first: u64,
    last: u64,
    floor: u64,
}

impl HeadWitness {
    /// Admit the body only from an endpoint whose head has reached the floor.
    /// A witness the endpoint did not answer proves nothing, so it is refused
    /// the same way.
    fn admit(&self, endpoint: &str, packet: &ResponsePacket) -> Result<()> {
        // A single answer to a batch is the endpoint's refusal of the whole
        // body; `post_batch` names it.
        let ResponsePacket::Batch(responses) = packet else {
            return Ok(());
        };
        for id in [self.first, self.last] {
            let head = responses
                .iter()
                .find(|response| response.id == Id::Number(id))
                .and_then(|response| match &response.payload {
                    ResponsePayload::Success(raw) => serde_json::from_str::<U64>(raw.get()).ok(),
                    ResponsePayload::Failure(_) => None,
                });
            if head.is_none_or(|head| head.to::<u64>() < self.floor) {
                return Err(Error::BlockMissing {
                    endpoint: endpoint.into(),
                    n: self.floor,
                });
            }
        }
        Ok(())
    }
}

/// A read plan's answer from the pool's heads: the values, and the highest
/// head any of them was read at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadRead {
    pub values: Vec<Value>,
    /// No value was read at a block above this one. A later read whose floor
    /// is this block cannot be older than any value here.
    pub head: u64,
}

/// One JSON-RPC request against one endpoint, for the shared pool executor.
struct RpcAttempt<'a> {
    rpc: &'a Rpc,
    method: &'a str,
    body: &'a RawValue,
    witness: Option<HeadWitness>,
}

impl Attempt for RpcAttempt<'_> {
    type Output = ResponsePacket;
    type Fault = Error;

    fn calls(&self) -> u64 {
        body_items(self.body).max(1)
    }

    async fn attempt(&self, index: usize) -> AttemptOutcome<Self::Output, Self::Fault> {
        match self
            .rpc
            .attempt_admitted(index, self.method, self.body, self.witness)
            .await
        {
            Ok(answer) => AttemptOutcome::Served(answer),
            Err(fault) => AttemptOutcome::Fault(fault),
        }
    }

    fn throttle(&self, fault: &Error) -> Option<crate::pool::Throttle> {
        match fault {
            Error::EndpointFault { throttle, .. } => *throttle,
            _ => None,
        }
    }
}

/// The pool's typed exhaustion in the client's error taxonomy. A cooling
/// pool is not an endpoint answer: it is a retry-later signal, kept distinct
/// so a caller can honour `Retry-After` instead of treating it as a refusal.
fn pool_error(error: PoolError<Error>) -> Error {
    match error {
        PoolError::Exhausted { attempts, last } => Error::EndpointsExhausted {
            attempts,
            // No attempt and no node to wait for: no node of the set
            // declares the request's need. Nothing was sent.
            last: Box::new(last.unwrap_or(Error::Unserved {
                what: "the request".to_string(),
                detail: "no node of the set declares what it needs; nothing was sent".to_string(),
            })),
        },
        PoolError::Cooling { retry_after_ms, cause } => Error::PoolCooling { retry_after_ms, cause },
    }
}

impl Rpc {
    /// The JSON-RPC-over-HTTP boundary rule: the body is the node's answer
    /// whenever it parses as one, whatever the HTTP status; the status only
    /// classifies bodies that are not answers (gateway pages, auth walls,
    /// empty bodies). A JSON-RPC error on a non-2xx status is the node's
    /// typed refusal, not a transport fault.
    fn classify(
        endpoint: &str,
        method: &str,
        status: reqwest::StatusCode,
        text: &str,
    ) -> Result<ResponsePacket> {
        match serde_json::from_str::<ResponsePacket>(text) {
            Ok(packet) => Ok(packet),
            Err(_) if !status.is_success() => {
                Err(Self::status(endpoint, method, status.as_u16(), text))
            }
            Err(source) => Err(Self::decode(endpoint, method, source)),
        }
    }

    /// The node's answer as a result or the node's own refusal.
    fn response_result(response: Response) -> std::result::Result<Box<RawValue>, RpcError> {
        match response.payload {
            ResponsePayload::Success(result) => Ok(result),
            ResponsePayload::Failure(error) => Err(error),
        }
    }

    /// One call's answer, from a body: its classification plus
    /// [`Self::answer_packet`] (the single-endpoint and test path).
    fn answer(
        endpoint: &str,
        method: &str,
        status: reqwest::StatusCode,
        text: &str,
    ) -> Result<Box<RawValue>> {
        Self::answer_packet(
            endpoint,
            method,
            Self::classify(endpoint, method, status, text)?,
        )
    }

    /// One call's answer, from an already-classified packet: exactly one
    /// `Response` (a batch body here is corrupt).
    fn answer_packet(
        endpoint: &str,
        method: &str,
        packet: ResponsePacket,
    ) -> Result<Box<RawValue>> {
        match packet {
            ResponsePacket::Single(response) => Self::response_result(response)
                .map_err(|payload| Self::rpc(endpoint, method, payload)),
            ResponsePacket::Batch(_) => Err(Self::decode(
                endpoint,
                method,
                serde_json::Error::custom("a batch answer to a single call"),
            )),
        }
    }

    /// Single call, raw result. On a pooled client the call starts at a
    /// random endpoint and fails over; the answer's own endpoint names any
    /// JSON-RPC refusal.
    pub async fn call_raw(&self, method: &str, params: impl Serialize) -> Result<Box<RawValue>> {
        self.call_raw_requiring(method, params, Self::required_capabilities(method)).await
    }

    /// [`Self::call`] sent only to a node that declares `required` (a read
    /// whose answer a capability defines, not its method: a full block read
    /// for the system transactions it lists).
    pub async fn call_requiring<T: DeserializeOwned>(
        &self,
        method: &str,
        params: impl Serialize,
        required: &'static [&'static str],
    ) -> Result<T> {
        let value = self.call_raw_requiring(method, params, required).await?;
        serde_json::from_str(value.get()).map_err(|source| Self::decode(self.url(), method, source))
    }

    async fn call_raw_requiring(
        &self,
        method: &str,
        params: impl Serialize,
        required: &'static [&'static str],
    ) -> Result<Box<RawValue>> {
        let value = serde_json::to_value(&params).map_err(|source| Error::Encode {
            method: method.to_string(),
            source,
        })?;
        self.check_log_range(method, &value)?;
        let request = self.request(self.url(), method, params)?;
        let (endpoint, packet) = self
            .post_raw_throttled(method, &request.take_request(), required, None)
            .await?;
        let answer = Self::answer_packet(&endpoint, method, packet);
        match &answer {
            Err(error) if error.is_method_not_found() && !required.is_empty() => {
                self.retire_capabilities(&endpoint, required);
            }
            _ => {}
        }
        answer
    }

    /// Retire the capability claims an endpoint has just disproved. A
    /// method-gated call that answers `-32601` did not merely fail: the
    /// endpoint's declared claim is false under load, and every later pass
    /// that rotates the gated method onto it would fail the same way.
    /// Retiring the claim moves the method to a member that answers it;
    /// unqualified calls still use this endpoint.
    /// `true` when a claim was retired (the method has another claimant).
    fn retire_capabilities(&self, endpoint: &str, roles: &[&str]) -> bool {
        let retired = self.pool.retire_capabilities(endpoint, roles);
        for role in &retired {
            tracing::warn!(
                endpoint = %crate::endpoint_label(endpoint),
                capability = %role,
                "endpoint refused a capability-gated method (-32601); its claim is retired for \
                 this process and the gated method goes to its other claimants"
            );
        }
        !retired.is_empty()
    }

    /// Retire one declared role of one endpoint (the capability audit's
    /// verdict, and the pooled path's `-32601` verdict share this seam).
    /// `true` means this call made the transition; a repeat is silent.
    pub fn retire_capability(&self, url: &str, role: &str) -> bool {
        let retired = self.pool.retire_capability(url, role);
        if retired {
            tracing::warn!(
                endpoint = %crate::endpoint_label(url),
                capability = role,
                "endpoint refused a capability-gated method (-32601); its claim is retired for \
                 this process and the pool stops admitting it for that capability"
            );
        }
        retired
    }

    /// Refuse an over-cap `eth_getLogs` before it reaches an endpoint. A
    /// wide range is the measured outage shape (a 57,100-block request stalled
    /// the public HyperEVM RPC ~30 s and cascaded through the indexer, the
    /// engine and the CCTP bridge); wide callers use [`Self::logs_range`],
    /// which splits into these bounded chunks.
    fn check_log_range(&self, method: &str, params: &serde_json::Value) -> Result<()> {
        if method != "eth_getLogs" {
            return Ok(());
        }
        let Some((from, to)) = log_range_of(params) else {
            return Ok(());
        };
        if to < from {
            return Ok(());
        }
        let cap = self.log_range_cap();
        let blocks = to.saturating_sub(from).saturating_add(1);
        if blocks > cap {
            return Err(Error::LogRangeTooWide {
                method: method.to_string(),
                from,
                to,
                blocks,
                cap,
            });
        }
        Ok(())
    }

    /// A batch is another door to `eth_getLogs`; guard each item so an
    /// over-cap range cannot ride a batch past the single-call check.
    fn check_batch_log_ranges(&self, calls: &[Call]) -> Result<()> {
        for call in calls {
            let params: serde_json::Value =
                serde_json::from_str(call.params.get()).map_err(|source| Error::Encode {
                    method: call.meta.method.to_string(),
                    source,
                })?;
            self.check_log_range(&call.meta.method, &params)?;
        }
        Ok(())
    }

    /// The narrowest declared `eth_getLogs` cap in this client's pool: a
    /// pooled call may land on any endpoint, so a chunk is safe only under the
    /// minimum.
    pub fn log_range_cap(&self) -> u64 {
        self.pool.log_range_cap()
    }

    /// `eth_getLogs` over an inclusive block range, split into chunks no wider
    /// than the pool's narrowest declared cap. The filter's own block bounds
    /// are replaced per chunk; every other predicate (addresses, topics) is
    /// preserved. Logs are concatenated in range order.
    pub async fn logs_range(&self, filter: &Filter, from: u64, to: u64) -> Result<Vec<Log>> {
        let mut logs = Vec::new();
        for (start, end) in log_chunks(from, to, self.log_range_cap()) {
            let filter = filter
                .clone()
                .from_block(BlockNumberOrTag::Number(start))
                .to_block(BlockNumberOrTag::Number(end));
            logs.extend(self.call::<Vec<Log>>("eth_getLogs", (filter,)).await?);
        }
        Ok(logs)
    }

    pub async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        params: impl Serialize,
    ) -> Result<T> {
        let value = self.call_raw(method, params).await?;
        serde_json::from_str(value.get()).map_err(|source| Self::decode(self.url(), method, source))
    }

    /// Result may legitimately be null (e.g. `eth_getBlockByNumber` of a
    /// pruned/future block, `eth_getBlockAccessList` before activation):
    /// `null` is the `None` arm, a value is `Some`, corruption still dies here.
    pub async fn call_opt<T: DeserializeOwned>(
        &self,
        method: &str,
        params: impl Serialize,
    ) -> Result<Option<T>> {
        self.call(method, params).await
    }

    /// Batched call. Returns per-item results in request order.
    ///
    /// The batch is split so that no single HTTP body exceeds `max_bytes`
    /// (anvil rejects bodies >= 2 MB with `-32600 Invalid request`; public
    /// endpoints answer 413) and no sub-batch exceeds `max_items`.
    pub async fn batch(&self, calls: &[Call]) -> Result<ChunkAnswers> {
        self.batch_limited(calls, usize::MAX, 1 << 20).await
    }

    pub async fn batch_limited(
        &self,
        calls: &[Call],
        max_items: usize,
        max_bytes: usize,
    ) -> Result<ChunkAnswers> {
        self.batch_limited_requiring(calls, max_items, max_bytes, &[]).await
    }

    /// [`Self::batch_limited`] with extra capability roles the answering
    /// endpoint must declare (a role defined by the caller, not by the
    /// method name: `eth_getBlockByNumber` carrying system transactions).
    async fn batch_limited_requiring(
        &self,
        calls: &[Call],
        max_items: usize,
        max_bytes: usize,
        extra_required: &[&'static str],
    ) -> Result<ChunkAnswers> {
        if calls.is_empty() {
            return Ok(Vec::new());
        }
        self.check_batch_log_ranges(calls)?;
        // No body wider than the narrowest node that may answer it.
        let max_items = max_items.min(self.pool.batch_cap(&Self::batch_capabilities(calls), Self::calls_state_read(calls)));
        // The chunks ride concurrently (bounded): each is an independent HTTP
        // body, and the join keeps the calls' order (chunk order, item
        // order). The sequential form made one wide window cost the sum of
        // every round-trip (measured live: ~450 s for a 300-block window
        // against the public source — the follow could never keep up).
        let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
        let mut start = 0usize;
        while start < calls.len() {
            let end = chunk_end(calls, start, max_items, max_bytes);
            ranges.push(start..end);
            start = end;
        }
        let chunks: Vec<Vec<Call>> = ranges
            .into_iter()
            .map(|range| calls[range].to_vec())
            .collect();
        let extra: Vec<&'static str> = extra_required.to_vec();
        let answers = self
            .in_flight(chunks, move |me, chunk| {
                let extra = extra.clone();
                async move { me.batch_once(&chunk, None, &extra).await }
            })
            .await?;
        Ok(answers.into_iter().flatten().collect())
    }

    /// Run one request per body with [`BATCH_CONCURRENCY`] in flight; the
    /// answers keep the bodies' order, and the first failed body (in that
    /// order) is the call's error.
    async fn in_flight<B, T, F, Fut>(&self, bodies: Vec<B>, send: F) -> Result<Vec<T>>
    where
        T: Send + 'static,
        F: Fn(Self, B) -> Fut,
        Fut: std::future::Future<Output = Result<T>> + Send + 'static,
    {
        let mut results: Vec<Option<Result<T>>> = bodies.iter().map(|_| None).collect();
        let mut bodies = bodies.into_iter().enumerate();
        let mut set = tokio::task::JoinSet::new();
        loop {
            while set.len() < BATCH_CONCURRENCY {
                let Some((idx, body)) = bodies.next() else {
                    break;
                };
                let task = send(self.clone(), body);
                set.spawn(async move { (idx, task.await) });
            }
            match set.join_next().await {
                Some(Ok((idx, r))) => results[idx] = Some(r),
                Some(Err(join)) => return Err(self.batch_task_error(&join)),
                None => break,
            }
        }
        results
            .into_iter()
            .enumerate()
            .map(|(idx, r)| {
                r.unwrap_or_else(|| {
                    Err(self.batch_task_error_text(format!("batch chunk {idx} never completed")))
                })
            })
            .collect()
    }

    /// A spawned chunk task's failure as the crate's typed error (the code
    /// stays outside the JSON-RPC ranges, like [`missing_from_batch`]'s).
    fn batch_task_error(&self, join: &tokio::task::JoinError) -> Error {
        self.batch_task_error_text(format!("batch task failed: {join}"))
    }

    fn batch_task_error_text(&self, message: String) -> Error {
        Error::Rpc {
            endpoint: self.url().into(),
            method: "batch".to_string(),
            payload: RpcError {
                code: -1,
                message: message.into(),
                data: None,
            },
        }
    }

    /// One body. With a `floor`, the body's first and last calls are its head
    /// witnesses ([`Self::head_body`] stages them) and only an endpoint whose
    /// head has reached the floor answers it. A gated item refused by an
    /// endpoint whose claim that refusal retires sends the body to the next
    /// claimant (measured 2026-12-06: one of the venue follow's system-tx
    /// batches refused by a claimant failed the whole pass); the last
    /// claimant's refusal is the answer.
    async fn batch_once(
        &self,
        calls: &[Call],
        floor: Option<u64>,
        extra_required: &[&'static str],
    ) -> Result<Vec<std::result::Result<Box<RawValue>, RpcError>>> {
        let mut left = self.pool.len();
        loop {
            let (answers, retired) = self.batch_attempt(calls, floor, extra_required).await?;
            left = left.saturating_sub(1);
            if !retired || left == 0 {
                return Ok(answers);
            }
        }
    }

    /// One body on one endpoint: its answers, and whether a refused gated
    /// item retired that endpoint's claim.
    async fn batch_attempt(
        &self,
        calls: &[Call],
        floor: Option<u64>,
        extra_required: &[&'static str],
    ) -> Result<(Vec<std::result::Result<Box<RawValue>, RpcError>>, bool)> {
        let mut required = Self::batch_capabilities(calls);
        for role in extra_required {
            if !required.contains(role) {
                required.push(*role);
            }
        }
        // A node set that does not batch takes each call as its own request:
        // never a one-item array (a batch body by its shape).
        if let [one] = calls {
            if floor.is_none() && self.pool.batch_cap(&required, Self::calls_state_read(calls)) == 1 {
                return Ok((vec![self.lone_call(one, &required).await?], false));
            }
        }
        let (ids, body) = self.batch_request(calls)?;
        let witness = floor.and_then(|floor| {
            Some(HeadWitness {
                first: *ids.first()?,
                last: *ids.last()?,
                floor,
            })
        });
        // Admission is the union of the items' requirements: the whole body
        // lands on one endpoint, so it must serve every method in it.
        let (endpoint, responses) = self.post_batch(&body, &required, witness).await?;
        let mut by_id = Self::index_by_id(responses);
        let mut out = Vec::with_capacity(calls.len());
        let mut retired = false;
        for (id, call) in ids.iter().zip(calls) {
            match by_id.remove(id) {
                Some(response) => {
                    let answer = Self::response_result(response);
                    // A method-gated item refused with `-32601` is a retired
                    // claim, exactly as on the single-call path: the whole
                    // batch landed on this endpoint, so the endpoint is the
                    // one that lied.
                    if let Err(payload) = &answer {
                        let caps = Self::required_capabilities(call.meta.method.as_ref());
                        if payload.code == METHOD_NOT_FOUND && !caps.is_empty() {
                            retired |= self.retire_capabilities(&endpoint, caps);
                        }
                    }
                    out.push(answer);
                }
                None => out.push(Err(missing_from_batch(*id))),
            }
        }
        Ok((out, retired))
    }

    /// The typed form of [`Self::batch`]: one method over many params, each
    /// answer decoded to `Option<T>` (a null result is `None`; corruption
    /// still dies here). An item's RPC error becomes the crate's typed error,
    /// so the per-item error type never leaves the crate. The per-block reads
    /// of a wide window ride one body — the sequential form cost three
    /// round-trips per block against the public source, slower than its own
    /// block cadence (measured live).
    pub async fn batch_typed<T: DeserializeOwned, P: Serialize>(
        &self,
        method: &'static str,
        params: &[P],
    ) -> Result<Vec<Option<T>>> {
        self.batch_typed_limited(method, params, usize::MAX)
            .await
    }

    /// [`Self::batch_typed`] for a method whose answer only a node declaring
    /// an extra capability role serves (`system_txs_in_blocks` on a full
    /// block read): the whole body is admitted only to such a node.
    pub async fn batch_typed_requiring<T: DeserializeOwned, P: Serialize>(
        &self,
        method: &'static str,
        params: &[P],
        extra_required: &[&'static str],
    ) -> Result<Vec<Option<T>>> {
        let calls: Vec<Call> = params
            .iter()
            .map(|p| call(method, p))
            .collect::<Result<Vec<_>>>()?;
        let items = self
            .batch_limited_requiring(&calls, usize::MAX, 1 << 20, extra_required)
            .await?;
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            out.push(self.decode_batch_item::<T>(method, item)?);
        }
        Ok(out)
    }

    /// [`Self::batch_typed`] with an explicit sub-batch item cap: receipt-
    /// heavy methods answer multi-megabyte bodies, so their cap sits far
    /// below the default (measured live: one 300-block receipts batch made
    /// the public endpoint throttle — the bodies, not the call count, are
    /// the budget).
    pub async fn batch_typed_limited<T: DeserializeOwned, P: Serialize>(
        &self,
        method: &'static str,
        params: &[P],
        max_items: usize,
    ) -> Result<Vec<Option<T>>> {
        let calls: Vec<Call> = params
            .iter()
            .map(|p| call(method, p))
            .collect::<Result<Vec<_>>>()?;
        let items = self.batch_limited(&calls, max_items, 1 << 20).await?;
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            out.push(self.decode_batch_item::<T>(method, item)?);
        }
        Ok(out)
    }

    /// A mixed batch: each item as its raw value (`None` for a null result);
    /// an item's RPC error becomes the crate's typed error. The caller owns
    /// each item's decode — the batch may mix methods (the read plan's four
    /// key kinds ride one body).
    pub async fn batch_raw(&self, calls: &[Call]) -> Result<Vec<Option<Box<RawValue>>>> {
        self.batch_raw_limited(calls, usize::MAX).await
    }

    /// [`Self::batch_raw`] with the caller's own item cap: a local anvil
    /// answers 500 items per body, so a write-side or journal reader rides
    /// one body where the public cap (20) would take dozens. The byte cap
    /// (1 MiB) is unchanged.
    pub async fn batch_raw_limited(
        &self,
        calls: &[Call],
        max_items: usize,
    ) -> Result<Vec<Option<Box<RawValue>>>> {
        let items = self.batch_limited(calls, max_items, 1 << 20).await?;
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            match item {
                Ok(raw) => out.push(
                    serde_json::from_str::<Option<Box<RawValue>>>(raw.get())
                        .map_err(|source| Self::decode(self.url(), "batch", source))?,
                ),
                Err(payload) => {
                    return Err(Error::Rpc {
                        endpoint: self.url().into(),
                        method: "batch".to_string(),
                        payload,
                    })
                }
            }
        }
        Ok(out)
    }

    /// One batch item decoded: `Ok(raw)` parses (null → `None`), an item's
    /// RPC error maps to [`Error::Rpc`].
    fn decode_batch_item<T: DeserializeOwned>(
        &self,
        method: &str,
        item: std::result::Result<Box<RawValue>, RpcError>,
    ) -> Result<Option<T>> {
        match item {
            Ok(raw) => serde_json::from_str::<Option<T>>(raw.get())
                .map_err(|source| Self::decode(self.url(), method, source)),
            Err(payload) => Err(Error::Rpc {
                endpoint: self.url().into(),
                method: method.to_string(),
                payload,
            }),
        }
    }

    /// One call sent as its own request (a node set that does not batch):
    /// its result, or its JSON-RPC error as a batch item carries it.
    async fn lone_call(
        &self,
        call: &Call,
        required: &[&'static str],
    ) -> Result<std::result::Result<Box<RawValue>, RpcError>> {
        let mut call = call.clone();
        call.meta.id = Id::Number(self.id());
        let method = call.meta.method.to_string();
        let body = RequestPacket::Single(call.serialize().map_err(|source| Self::encode(self.url(), "call", source))?)
            .serialize()
            .map_err(|source| Self::encode(self.url(), "call", source))?;
        let (endpoint, packet) = self.post_raw_throttled(&method, &body, required, None).await?;
        match packet {
            ResponsePacket::Single(response) => Ok(Self::response_result(response)),
            ResponsePacket::Batch(_) => Err(Error::BatchDecode {
                endpoint: endpoint.into(),
                request: truncate(body.get(), 600).to_string(),
                source: serde_json::Error::custom("a batch answer to a single call"),
            }),
        }
    }

    /// The batch request's ids and its serialized body (alloy's request
    /// packet types; the params are already `RawValue`).
    fn batch_request(&self, calls: &[Call]) -> Result<(Vec<u64>, Box<RawValue>)> {
        let ids: Vec<u64> = calls.iter().map(|_| self.id()).collect();
        let requests = calls
            .iter()
            .zip(&ids)
            .map(|(call, id)| {
                let mut call = call.clone();
                call.meta.id = Id::Number(*id);
                call.serialize()
            })
            .collect::<serde_json::Result<Vec<SerializedRequest>>>()
            .map_err(|source| Self::encode(self.url(), "batch", source))?;
        let body = RequestPacket::Batch(requests)
            .serialize()
            .map_err(|source| Self::encode(self.url(), "batch", source))?;
        Ok((ids, body))
    }

    /// Post one batch body and classify the answer — the same boundary rule as
    /// `answer` (a body that parses as answers *is* the answers, whatever the
    /// HTTP status); a body that does not is a `BatchDecode` naming the
    /// request text, and a single answer to a batch call is corrupt.
    async fn post_batch(
        &self,
        body: &RawValue,
        required: &[&'static str],
        witness: Option<HeadWitness>,
    ) -> Result<(String, Vec<Response>)> {
        let (endpoint, packet) = self
            .post_raw_throttled("batch", body, required, witness)
            .await?;
        match packet {
            ResponsePacket::Batch(responses) => Ok((endpoint, responses)),
            // A single answer to a batch: an *error* is the node's refusal
            // (a throttled batch is answered with one error object) —
            // surfaced as such, never as a decode fault; a single *success*
            // is a server that mishandled the batch.
            ResponsePacket::Single(response) => match Self::response_result(response) {
                Err(payload) => Err(Self::rpc(&endpoint, "batch", payload)),
                Ok(_) => Err(Error::BatchDecode {
                    endpoint: endpoint.into(),
                    request: truncate(body.get(), 600).to_string(),
                    source: serde_json::Error::custom("a single success answer to a batch call"),
                }),
            },
        }
    }

    /// Index a batch's answers by id. Items without a numeric id are not ours
    /// (subscription pushes, a different client's response); our ids that the
    /// node did not answer surface as `missing_from_batch`, never as a silent
    /// skip.
    fn index_by_id(responses: Vec<Response>) -> std::collections::HashMap<u64, Response> {
        responses
            .into_iter()
            .filter_map(|response| match response.id {
                Id::Number(id) => Some((id, response)),
                Id::String(_) | Id::None => None,
            })
            .collect()
    }

    // ---- eth namespace -------------------------------------------------

    pub async fn block_number(&self) -> Result<u64> {
        let quantity: U64 = self.call(BLOCK_NUMBER, NO_PARAMS).await?;
        Ok(quantity.to::<u64>())
    }

    /// Wait (bounded) until the server answers `eth_blockNumber`, so a
    /// coordinated restart — the anvil re-forking, the node unwinding — does
    /// not turn the caller into CrashLoopBackOff. Warns every 30 s while
    /// waiting; on the deadline the last fault is returned, named by `what`.
    ///
    /// The one boot-wait every service uses (the mainnet engine's anvil, the
    /// venue's V, the CCTP bridge's two chains): one implementation, one
    /// failure shape.
    pub async fn wait_until_up(&self, what: &'static str, timeout: Duration) -> Result<()> {
        let deadline = std::time::Instant::now() + timeout;
        let mut last_log = std::time::Instant::now();
        loop {
            match self.block_number().await {
                Ok(head) => {
                    tracing::info!(server = what, head, "rpc server is up");
                    return Ok(());
                }
                Err(e) => {
                    if std::time::Instant::now() >= deadline {
                        return Err(Error::NotReady {
                            what,
                            timeout_secs: timeout.as_secs(),
                            source: Box::new(e),
                        });
                    }
                    if last_log.elapsed() > Duration::from_secs(30) {
                        tracing::warn!(server = what, error = %e, "waiting for the rpc server to come up");
                        last_log = std::time::Instant::now();
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }

    /// The chain's id (`eth_chainId`): the venue's boot assert reads it.
    pub async fn chain_id(&self) -> Result<u64> {
        let quantity: U64 = self.call("eth_chainId", NO_PARAMS).await?;
        Ok(quantity.to::<u64>())
    }

    /// One endpoint's answer to one method, **outside** the pool's rotation.
    ///
    /// The per-endpoint primitive behind the boot asserts: an identity check
    /// must name the provider that answered wrong, and a capability claim is a
    /// per-provider fact — a pooled probe would attribute one provider's answer
    /// to another. The pool's bookkeeping still applies, so a fault here cools
    /// that endpoint for the process.
    pub async fn call_endpoint<T: DeserializeOwned>(
        &self,
        index: usize,
        method: &'static str,
        params: impl Serialize,
    ) -> Result<T> {
        let endpoint = self.pool.url(index);
        let request = self.request(endpoint, method, params)?;
        let now = now_ms();
        if !self.pool.reserve_attempt(index, 1, now) {
            let retry_after_ms = self.pool.spent_for_items(index, now_ms(), 1).unwrap_or(1);
            return Err(Error::PoolCooling { retry_after_ms, cause: crate::pool::Wait::RateWindow });
        }
        let (status, text, throttle) = match self
            .post_raw_at(endpoint, method, &request.take_request())
            .await
        {
            Ok(answer) => answer,
            Err(fault) => {
                // A transport failure is this endpoint's fault: cool it so the
                // boot assert does not keep selecting it on every later read.
                self.pool.record_failure(index, now_ms());
                return Err(fault);
            }
        };
        match Self::answer(endpoint, method, status, &text) {
            Ok(value) => {
                let decoded = serde_json::from_str(value.get())
                    .map_err(|source| Self::decode(endpoint, method, source))?;
                self.pool.record_answer(index, now, now_ms());
                Ok(decoded)
            }
            Err(fault) => {
                match throttle {
                    Some(throttle) => self.pool.record_throttle(index, now, throttle.retry_after_ms, now_ms()),
                    None => self.pool.record_failure(index, now_ms()),
                }
                let caps = Self::required_capabilities(method);
                if fault.is_method_not_found() && !caps.is_empty() {
                    self.retire_capabilities(endpoint, caps);
                }
                Err(fault)
            }
        }
    }

    /// `eth_chainId` against **one** endpoint, outside the pool's rotation:
    /// the boot identity assert must name the provider that answered wrong,
    /// not whichever endpoint the rotation picked.
    pub async fn chain_id_at(&self, index: usize) -> Result<u64> {
        let quantity: U64 = self.call_endpoint(index, "eth_chainId", NO_PARAMS).await?;
        Ok(quantity.to::<u64>())
    }

    /// Assert the pool's reachable endpoints are `expected`. A wrong-chain
    /// provider must fail the boot, never poison a read. An unreachable
    /// endpoint is a *fault*, not a wrong chain: it is cooled by
    /// [`Self::chain_id_at`] and the pool boots on the remaining endpoints
    /// (failover is the point), but a pool with no reachable endpoint is a
    /// boot refusal.
    pub async fn verify_chain(&self, expected: u64) -> Result<()> {
        // The cheap half first: a declared chain id that disagrees is a config
        // fault attributable to one URL, before any request.
        self.pool.verify_declared_chain(expected)?;
        let mut verified = 0u32;
        let mut last: Option<Error> = None;
        for index in 0..self.pool.len() {
            match self.chain_id_at(index).await {
                Ok(got) if got == expected => verified += 1,
                Ok(got) => {
                    return Err(Error::WrongChain {
                        endpoint: self.pool.url(index).into(),
                        got,
                        want: expected,
                    });
                }
                Err(fault) => last = Some(fault),
            }
        }
        if verified == 0 {
            return Err(last.unwrap_or(Error::Unserved { what: "the client".to_string(), detail: "it names no RPC endpoint".to_string() }));
        }
        Ok(())
    }

    pub async fn block_by_number(&self, n: u64, txs: Txs) -> Result<Block> {
        self.call_opt(BLOCK_BY_NUMBER, (U64::from(n), txs.full()))
            .await?
            .ok_or_else(|| Error::BlockMissing {
                endpoint: self.url().into(),
                n,
            })
    }

    pub async fn block_by_number_opt(&self, n: u64, txs: Txs) -> Result<Option<Block>> {
        self.call_opt(BLOCK_BY_NUMBER, (U64::from(n), txs.full()))
            .await
    }

    /// The head plus one block in a single body: two reads a follow needs
    /// together (its binding constraint is the endpoint's request budget) —
    /// the same decodes and the same missing-block fault as the single-call
    /// forms.
    pub async fn head_and_block(&self, n: u64) -> Result<(u64, Block)> {
        let calls = [
            call(BLOCK_NUMBER, NO_PARAMS)?,
            call(BLOCK_BY_NUMBER, (U64::from(n), false))?,
        ];
        let mut answers = self.batch_raw(&calls).await?.into_iter();
        let head: U64 = self.decode_item("head_and_block", answers.next().flatten())?;
        let block: Block = answers
            .next()
            .flatten()
            .ok_or_else(|| Error::BlockMissing {
                endpoint: self.url().into(),
                n,
            })
            .and_then(|raw| self.decode_item("head_and_block", Some(raw)))?;
        Ok((head.to::<u64>(), block))
    }

    /// One batch item decoded, a missing item named as a fault (the strict
    /// shape the single-call helpers give).
    fn decode_item<T: DeserializeOwned>(
        &self,
        method: &str,
        raw: Option<Box<RawValue>>,
    ) -> Result<T> {
        let raw = raw.ok_or_else(|| {
            Self::decode(
                self.url(),
                method,
                serde_json::Error::custom("a null answer"),
            )
        })?;
        serde_json::from_str(raw.get()).map_err(|source| Self::decode(self.url(), method, source))
    }

    /// `tag` is the protocol's own block-parameter string: `latest`,
    /// `finalized`, `safe`, `pending`, `earliest`, or a hex height.
    pub async fn block_by_tag(&self, tag: &str, txs: Txs) -> Result<Option<Block>> {
        self.call_opt(BLOCK_BY_NUMBER, (tag, txs.full())).await
    }

    pub async fn block_access_list(&self, n: u64) -> Result<Option<BlockAccessList>> {
        match self
            .call_opt::<BlockAccessList>("eth_getBlockAccessList", (U64::from(n),))
            .await
        {
            Ok(v) => Ok(v),
            // Older builds / non-reth endpoints may not know the method: a
            // typed predicate, never a message-text match.
            Err(e) if e.is_method_not_found() => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub async fn receipts(&self, n: u64) -> Result<Vec<TransactionReceipt>> {
        self.call("eth_getBlockReceipts", (U64::from(n),)).await
    }

    /// `eth_getSystemTxsByBlockNumber` (HyperEVM): the protocol's Core→EVM
    /// pseudo-transactions (they carry a fabricated signature, `gasPrice 0x0`
    /// and a real `from`; measured 2026-10-24). The public RPC strips them
    /// from block-shaped responses but serves them here; a chain without the
    /// method answers an empty list, so callers need no capability check to
    /// be safe.
    pub async fn system_txs(&self, n: u64) -> Result<Vec<Transaction>> {
        match self
            .call_opt::<Vec<Transaction>>("eth_getSystemTxsByBlockNumber", (U64::from(n),))
            .await
        {
            Ok(Some(v)) => Ok(v),
            // A method that exists answers a list; `null` is not an empty
            // list. Reading it as empty would silently drop a block's
            // system transactions.
            Ok(None) => Err(Error::Corrupt {
                what: "eth_getSystemTxsByBlockNumber",
                detail: format!("block {n} answered null, not a list"),
            }),
            // No silent-empty on method-not-found: the capability gate routed
            // this call to an endpoint that *claimed* `system_txs`, so a
            // `-32601` is a claim/endpoint disagreement (or the measured
            // system-tx index lag) and must surface as an error, never as
            // "this block had no system transactions".
            Err(e) => Err(e),
        }
    }

    pub async fn logs(&self, n: u64) -> Result<Vec<Log>> {
        let block = BlockNumberOrTag::Number(n);
        let filter = Filter::new().from_block(block).to_block(block);
        self.call("eth_getLogs", (filter,)).await
    }

    fn call_tx(to: Address, data: &Bytes) -> TransactionRequest {
        TransactionRequest {
            to: Some(TxKind::Call(to)),
            input: data.clone().into(),
            ..Default::default()
        }
    }

    pub async fn call_at(&self, to: Address, data: &Bytes, block: u64) -> Result<Bytes> {
        let params = (Self::call_tx(to, data), BlockNumberOrTag::Number(block));
        self.call(ETH_CALL, params).await
    }

    /// eth_call against the current state, including unmined cheatcode writes
    /// (the latest-state read: the probes and the composed-BAL parity compare
    /// the devnet chain against the parent).
    pub async fn call_latest(&self, to: Address, data: &Bytes) -> Result<Bytes> {
        self.call(
            ETH_CALL,
            (Self::call_tx(to, data), BlockNumberOrTag::Latest),
        )
        .await
    }

    /// Encode a typed call, run it against the current state, and decode the
    /// return with the interface's own generated decoder — the one shape
    /// every typed read shares (the `SolCall` comes from the contract
    /// bindings; a decode fault is [`Error::Abi`], never a node fault).
    pub async fn call_decode<C: alloy_sol_types::SolCall>(
        &self,
        to: Address,
        call: &C,
    ) -> Result<C::Return> {
        let data = Bytes::from(call.abi_encode());
        let out = self.call_latest(to, &data).await?;
        C::abi_decode_returns(&out).map_err(|source| Error::Abi {
            what: C::SIGNATURE,
            source,
        })
    }

    /// eth_call with a state override, returned as raw bytes. Used to discover
    /// ERC20 balance slots without mining anything (anvil's own dealERC20 probe
    /// needs mined writes and fails on a no-mining fork).
    ///
    /// A transport/RPC fault is a typed error, never collapsed into `None`: a
    /// probe that could not run must not masquerade as "this slot is not the
    /// balance slot" (boundary-discipline: a fault is not an empty answer).
    pub async fn call_with_override(
        &self,
        to: Address,
        data: &Bytes,
        overrides: &StateOverride,
    ) -> Result<Bytes> {
        let params = (Self::call_tx(to, data), BlockNumberOrTag::Latest, overrides);
        self.call(ETH_CALL, params).await
    }

    pub async fn balance_at(&self, addr: Address, block: u64) -> Result<U256> {
        self.call(crate::ETH_GET_BALANCE, (addr, U64::from(block)))
            .await
    }

    /// The native balance at the node's latest state. The block parameter `0`
    /// names the fork's genesis-era block, not "latest" (the same measured
    /// rule as [`Self::storage_at_latest`]): a funding check read at `0` saw
    /// the source's empty genesis balance and clobbered the writer's balance
    /// on every pass.
    pub async fn balance_latest(&self, addr: Address) -> Result<U256> {
        self.call(crate::ETH_GET_BALANCE, (addr, BlockNumberOrTag::Latest))
            .await
    }

    pub async fn storage_at(&self, addr: Address, slot: U256, block: u64) -> Result<B256> {
        self.call("eth_getStorageAt", (addr, slot, U64::from(block)))
            .await
    }

    /// Read a storage word at the node's latest state: the block parameter
    /// `0` names a real block on a fork (the source's genesis-era state, i.e.
    /// empty), so "latest" must be spelled out — measured with the canary.
    pub async fn storage_at_latest(&self, addr: Address, slot: U256) -> Result<B256> {
        self.call("eth_getStorageAt", (addr, slot, BlockNumberOrTag::Latest))
            .await
    }

    pub async fn code_at(&self, addr: Address, block: u64) -> Result<Bytes> {
        self.call("eth_getCode", (addr, U64::from(block))).await
    }

    pub async fn nonce_at(&self, addr: Address, block: u64) -> Result<u64> {
        let quantity: U64 = self
            .call("eth_getTransactionCount", (addr, U64::from(block)))
            .await?;
        Ok(quantity.to::<u64>())
    }

    /// The read plan's batched form: the four key kinds map to their RPC
    /// methods in one mixed body, decoded to the write vocabulary. A wide
    /// window's plan reaches thousands of keys (every transfer's holder), and
    /// the per-key form cost a round-trip per key against the public source
    /// (measured live: a 300-block catch-up window ground for minutes). A
    /// null answer for a key is a fault, never a silent zero.
    pub async fn read_keys(&self, keys: &[Key], block: u64) -> Result<Vec<Value>> {
        self.read_keys_limited(keys, block, usize::MAX).await
    }

    /// [`Self::read_keys`] with the caller's own item cap (the anvil
    /// contract where the target is the local devnet chain).
    pub async fn read_keys_limited(
        &self,
        keys: &[Key],
        block: u64,
        max_items: usize,
    ) -> Result<Vec<Value>> {
        let calls = Self::key_calls(keys, block)?;
        let raws = self.batch_raw_limited(&calls, max_items).await?;
        let mut out = Vec::with_capacity(keys.len());
        for (key, raw) in keys.iter().zip(raws) {
            let raw = raw.ok_or_else(|| self.null_key_read())?;
            out.push(self.decode_key(key, &raw)?);
        }
        Ok(out)
    }

    /// The read plan against a pool that serves only its members' latest
    /// state: every body is read at `latest` between two head witnesses, and
    /// only a member whose head has reached `floor` answers it (a member
    /// behind it is cooled and the next one is asked; when every member is
    /// behind, the call is the pool's block-unavailable wait). The answer
    /// names the highest head a value was read at — the floor the caller's
    /// next read must carry so that no key is ever read at an older block
    /// than it was read at before.
    ///
    /// One body is one endpoint's answer: the witnesses bound the reads only
    /// when one node answers the whole body, which is what a JSON-RPC batch
    /// is on every node. A gateway that splits a batch across its own nodes
    /// cannot be told apart from here and does not belong in such a pool.
    ///
    /// A node set that cannot carry the two witnesses and a key in one body
    /// (its narrowest `batch_max` under three: a provider that publishes no
    /// batch cap) is read the archive way instead: the head `h` is read
    /// first and must have reached `floor`, then every key at block `h` —
    /// state at a named block, which the multiplexer sends only to a node
    /// that serves it at that depth. The values are the state at a block at
    /// or above the floor, the same contract.
    pub async fn read_keys_at_head(&self, keys: &[Key], floor: u64) -> Result<HeadRead> {
        let cap = self.pool.batch_cap(&[], StateRead::Latest);
        if cap < 3 {
            let head = self.block_number().await?;
            if head < floor {
                return Err(Error::BlockMissing {
                    endpoint: self.url().into(),
                    n: floor,
                });
            }
            let values = self.read_keys(keys, head).await?;
            return Ok(HeadRead { values, head });
        }
        let bodies: Vec<Vec<Key>> = keys
            .chunks(cap - 2)
            .map(<[Key]>::to_vec)
            .collect();
        let answers = self
            .in_flight(bodies, move |me, keys| async move {
                me.head_body(&keys, floor).await
            })
            .await?;
        let mut read = HeadRead {
            values: Vec::with_capacity(keys.len()),
            head: floor,
        };
        for (values, head) in answers {
            read.values.extend(values);
            read.head = read.head.max(head);
        }
        Ok(read)
    }

    /// One body of [`Self::read_keys_at_head`]: the keys at `latest` between
    /// the two witnesses; the values and the higher of the two heads.
    async fn head_body(&self, keys: &[Key], floor: u64) -> Result<(Vec<Value>, u64)> {
        let mut calls = vec![call(BLOCK_NUMBER, NO_PARAMS)?];
        calls.extend(Self::key_calls_at(keys, BlockNumberOrTag::Latest)?);
        calls.push(call(BLOCK_NUMBER, NO_PARAMS)?);
        let mut answers = self.batch_once(&calls, Some(floor), &[]).await?.into_iter();
        let mut head = floor;
        for witness in [answers.next(), answers.next_back()].into_iter().flatten() {
            let quantity: Option<U64> = self.decode_batch_item(BLOCK_NUMBER, witness)?;
            head = head.max(quantity.ok_or_else(|| self.null_key_read())?.to::<u64>());
        }
        let mut values = Vec::with_capacity(keys.len());
        for (key, answer) in keys.iter().zip(answers) {
            let raw: Option<Box<RawValue>> = self.decode_batch_item("batch", answer)?;
            values.push(self.decode_key(key, &raw.ok_or_else(|| self.null_key_read())?)?);
        }
        Ok((values, head))
    }

    /// The wire calls for a set of key reads — the mapping [`Self::read_keys`]
    /// rides, public so a caller that needs per-item tolerance composes its
    /// own [`Self::batch`] instead of duplicating it.
    pub fn key_calls(keys: &[Key], block: u64) -> Result<Vec<Call>> {
        Self::key_calls_at(keys, BlockNumberOrTag::Number(block))
    }

    /// The key reads at one block parameter (a height or `latest`).
    fn key_calls_at(keys: &[Key], at: BlockNumberOrTag) -> Result<Vec<Call>> {
        keys.iter()
            .map(|key| match key {
                Key::Storage { address, slot } => call("eth_getStorageAt", (*address, *slot, at)),
                Key::Balance(address) => call(crate::ETH_GET_BALANCE, (*address, at)),
                Key::Nonce(address) => call("eth_getTransactionCount", (*address, at)),
                Key::Code(address) => call("eth_getCode", (*address, at)),
            })
            .collect()
    }

    /// The wire calls for a set of `eth_call`s at one block tag — the same
    /// encoding [`Self::call_at`] and [`Self::call_latest`] send.
    pub fn call_calls(calls: &[(Address, Bytes)], at: BlockNumberOrTag) -> Result<Vec<Call>> {
        calls
            .iter()
            .map(|(to, data)| call(ETH_CALL, (Self::call_tx(*to, data), at)))
            .collect()
    }

    /// One key's answer, decoded to its value kind.
    fn decode_key(&self, key: &Key, raw: &RawValue) -> Result<Value> {
        let method = "batch";
        Ok(match key {
            Key::Storage { .. } => {
                let word: B256 = serde_json::from_str(raw.get())
                    .map_err(|source| Self::decode(self.url(), method, source))?;
                Value::Storage(U256::from_be_bytes(word.0))
            }
            Key::Balance(_) => Value::Balance(
                serde_json::from_str(raw.get())
                    .map_err(|source| Self::decode(self.url(), method, source))?,
            ),
            Key::Nonce(_) => {
                let quantity: U64 = serde_json::from_str(raw.get())
                    .map_err(|source| Self::decode(self.url(), method, source))?;
                Value::Nonce(quantity.to::<u64>())
            }
            Key::Code(_) => Value::Code(
                serde_json::from_str(raw.get())
                    .map_err(|source| Self::decode(self.url(), method, source))?,
            ),
        })
    }

    /// A null answer to a key read: the same refusal the single-key path's
    /// decode raises.
    fn null_key_read(&self) -> Error {
        Self::decode(
            self.url(),
            "batch",
            serde_json::Error::custom("a null answer to a key read"),
        )
    }

    /// `debug_traceBlockByNumber` with prestateTracer diffMode (BAL fallback
    /// and write-tracking): one alloy `TraceResult` per transaction.
    pub async fn trace_block_prestate(&self, n: u64) -> Result<Vec<TraceResult>> {
        self.call(
            crate::TRACE_BLOCK_METHOD,
            (U64::from(n), prestate_diff_options()),
        )
        .await
    }

    pub async fn trace_tx_prestate(&self, hash: B256) -> Result<GethTrace> {
        self.call("debug_traceTransaction", (hash, prestate_diff_options()))
            .await
    }

    /// `debug_traceBlockByNumber` with the callTracer: one call-frame tree per
    /// transaction. The venue bridge needs the *internal* calls (a contract
    /// calling CoreWriter attributes the action to itself, not to the tx
    /// sender).
    pub async fn trace_block_calls(&self, n: u64) -> Result<Vec<TraceResult>> {
        let options = GethDebugTracingOptions::call_tracer(Default::default());
        self.call(crate::TRACE_BLOCK_METHOD, (U64::from(n), options))
            .await
    }

    // ---- anvil namespace -----------------------------------------------

    pub async fn anvil_set_automine(&self, mode: Automine) -> Result<()> {
        self.ensure_write()?;

        self.call_raw("anvil_setAutomine", (matches!(mode, Automine::On),))
            .await?;
        Ok(())
    }

    pub async fn anvil_mine(&self, blocks: u64) -> Result<()> {
        self.ensure_write()?;

        self.call_raw("anvil_mine", (U64::from(blocks),)).await?;
        Ok(())
    }

    /// Mine one block iff the pool is non-empty; `Some(pending)` is the
    /// pool's depth when a block was mined, `None` when it was empty (V's
    /// producer rule: an idle chain stays static; T's prepend runs the same
    /// check with its timestamp step around it).
    pub async fn mine_pending(&self) -> Result<Mined> {
        let status = self.txpool_status().await?;
        let pending = status.pending;
        if pending == 0 {
            return Ok(Mined::Empty);
        }
        self.anvil_mine(1).await?;
        Ok(Mined::Block { pending })
    }

    /// Set the next block's base fee alone (V's blocks follow the source's
    /// base fee; anvil keeps it for that one block).
    pub async fn anvil_set_next_block_base_fee(&self, base_fee: u64) -> Result<()> {
        self.ensure_write()?;
        self.call_raw("anvil_setNextBlockBaseFeePerGas", (U256::from(base_fee),))
            .await?;
        Ok(())
    }

    /// Set the next block's timestamp alone.
    pub async fn anvil_set_next_block_timestamp(&self, timestamp: u64) -> Result<()> {
        self.ensure_write()?;

        self.call_raw("anvil_setNextBlockTimestamp", (U64::from(timestamp),))
            .await?;
        Ok(())
    }

    /// Align the next block's context fields T owns (timestamp/coinbase/
    /// prevRandao/baseFee) and the block gas limit, the parent's: a batch
    /// that cannot fit the real chain's block must not fit T's (the fork's
    /// own 300M let it, against Ethereum's 60M, measured 2026-12-09).
    pub async fn set_next_block_context(&self, timestamp: u64, header: &Header) -> Result<()> {
        self.apply_env_calls(Self::context_calls(timestamp, header)?)
            .await
    }

    /// The context fields shared by both chains (the parent header verbatim).
    fn context_calls(timestamp: u64, header: &Header) -> Result<Vec<Call>> {
        let mut calls = vec![
            call("anvil_setNextBlockTimestamp", (U64::from(timestamp),))?,
            call("anvil_setCoinbase", (header.beneficiary,))?,
            call("anvil_setNextBlockPrevRandao", (header.mix_hash,))?,
            // Anvil keeps it for every later block (anvil 1.8.6:
            // `anvil_setBlockGasLimit`, alias `evm_setBlockGasLimit`).
            call("anvil_setBlockGasLimit", (U256::from(header.gas_limit),))?,
        ];
        if let Some(base_fee) = header.base_fee_per_gas {
            calls.push(call(
                "anvil_setNextBlockBaseFeePerGas",
                (U256::from(base_fee),),
            )?);
        }
        Ok(calls)
    }

    /// Send the alignment batch and surface the first refusal with its method.
    /// Batched because single writes are 9.6-18 ms each (measured).
    async fn apply_env_calls(&self, calls: Vec<Call>) -> Result<()> {
        self.ensure_write()?;

        let results = self.batch(&calls).await?;
        for (call, result) in calls.iter().zip(results) {
            if let Err(payload) = result {
                return Err(Self::rpc(self.url(), &call.meta.method, payload));
            }
        }
        Ok(())
    }

    pub async fn anvil_node_info(&self) -> Result<NodeInfo> {
        self.call("anvil_nodeInfo", NO_PARAMS).await
    }

    /// The chain's fork source + block from `anvil_nodeInfo` (None when the
    /// chain was not forked).
    pub async fn fork_config(&self) -> Result<Option<ForkConfig>> {
        let info = self.anvil_node_info().await?;
        Ok(info
            .fork_config
            .fork_url
            .zip(info.fork_config.fork_block_number)
            .map(|(url, block)| ForkConfig { url, block }))
    }

    /// The fork base block (`anvil_nodeInfo.forkConfig.forkBlockNumber`).
    ///
    /// Three answers, per boundary discipline: `Some(base)` on an anvil fork;
    /// `None` when the method is absent (a real chain — the caller's own
    /// configured start governs) or the chain is not forked; a *fault*
    /// (transport, malformed answer) propagates — a fault must never read as
    /// a fact. Callers scanning below a fork base must know: anvil forwards
    /// such ranges upstream, and pre-pin blocks are the *source's* history.
    pub async fn fork_block(&self) -> Result<Option<u64>> {
        match self.anvil_node_info().await {
            Ok(info) => Ok(info.fork_config.fork_block_number),
            Err(Error::Rpc { payload, .. }) if payload.code == METHOD_NOT_FOUND => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// `anvil_reset` to a fresh fork at the source's *latest* block (the
    /// venue's `/admin/epoch`: the driver's canary detects the reset and runs
    /// the epoch rule — new base = new epoch, same base = restore). Always
    /// explicit: the measured no-params form drops the fork entirely.
    pub async fn anvil_reset_fork_latest(&self, url: &str) -> Result<()> {
        self.ensure_write()?;

        let forking = Forking {
            json_rpc_url: Some(url.to_string()),
            block_number: None,
        };
        self.call_raw("anvil_reset", (ResetParams { forking },))
            .await?;
        Ok(())
    }

    /// (pending, queued) counts from txpool_status.
    pub async fn txpool_status(&self) -> Result<TxpoolStatus> {
        self.call("txpool_status", NO_PARAMS).await
    }

    /// The full pool content (per sender, per nonce) — used to find what is
    /// still pending before mining.
    /// `anvil_impersonateAccount` — the devnet's substitution path (the
    /// attester manager, the bridge's system-address senders).
    pub async fn anvil_impersonate_account(&self, addr: Address) -> Result<()> {
        self.ensure_write()?;

        self.call_raw("anvil_impersonateAccount", (addr,)).await?;
        Ok(())
    }

    /// `anvil_stopImpersonatingAccount`.
    pub async fn anvil_stop_impersonating_account(&self, addr: Address) -> Result<()> {
        self.ensure_write()?;

        self.call_raw("anvil_stopImpersonatingAccount", (addr,))
            .await?;
        Ok(())
    }

    /// `anvil_setBalance` — the impersonated senders (the bridge's system
    /// addresses) need gas on V.
    pub async fn anvil_set_balance(&self, addr: Address, balance: U256) -> Result<()> {
        self.ensure_write()?;

        self.call_raw("anvil_setBalance", (addr, balance)).await?;
        Ok(())
    }

    /// `eth_sendTransaction` from an arbitrary sender (V runs
    /// auto-impersonate): the bridge's system-address completion path. A
    /// request that names no fee is priced as a wallet prices it
    /// ([`with_fees`]), never left to the node's suggestion.
    pub async fn send_transaction(&self, tx: TransactionRequest) -> Result<B256> {
        self.ensure_write()?;
        let tx = self.priced(tx).await?;
        self.call("eth_sendTransaction", (tx,)).await
    }

    /// `tx` with its fees, when it names none: the latest block's base fee
    /// and the node's own tip suggestion ([`with_fees`]); unchanged on a chain
    /// with no base fee.
    async fn priced(&self, tx: TransactionRequest) -> Result<TransactionRequest> {
        if tx.gas_price.is_some() || tx.max_fee_per_gas.is_some() {
            return Ok(tx);
        }
        let latest = self.block_by_number(self.block_number().await?, Txs::Hashes).await?;
        let Some(base_fee) = latest.header.base_fee_per_gas else {
            return Ok(tx);
        };
        let tip: U256 = self.call("eth_maxPriorityFeePerGas", NO_PARAMS).await?;
        Ok(with_fees(tx, base_fee, tip.saturating_to()))
    }

    /// Send, then WAIT FOR THE RECEIPT and demand a success status, the node
    /// signing ([`Self::write_confirmed`] with [`Signer::Node`]): the pool
    /// keeper's swaps, the Hyperliquid bridge's completions.
    pub async fn send_transaction_confirmed(&self, tx: TransactionRequest) -> Result<TransactionReceipt> {
        self.write_confirmed(tx, Signer::Node, &mut |_| {}).await
    }

    /// The one path every writer of the mirror's chains takes: send, then
    /// WAIT FOR THE RECEIPT and demand a success status. `on_sent` hears each
    /// attempt's hash as it is sent (a writer that keeps its attempt in a
    /// store records it before the wait).
    ///
    /// Admission proves nothing: on an interval-mining anvil a tx that
    /// reverts still mines with status `0x0`, so a revert is
    /// [`Error::WriteReverted`], or [`Error::WriteOutOfGas`] when a frame of
    /// it starved.
    ///
    /// **One sender, its nonces in order.** The write holds its sender's turn
    /// (one write in flight per sender, shared by every clone of this
    /// client) and is sent at the sender's nonce on chain; a write of this
    /// sender still in the pool at that nonce (one an earlier process left)
    /// is outbid, not queued behind ([`outbidding`]). A write that does not
    /// mine within the wait is **replaced**: re-sent at the same nonce with
    /// its fees raised ([`replacement`]), at most [`REPLACEMENTS`] times,
    /// every earlier hash still accepted if it mines first, so one nonce
    /// lands once whichever attempt mines. Only then is it
    /// [`Error::WriteUnmined`]: the caller keeps what it asked for and tries
    /// again later; it says nothing about the write's size. Measured
    /// 2026-12-09 on k8s-7: a keeper's swap priced under a rising base fee
    /// sat unmined, and its caller halved the swap on each timeout, 5,000
    /// bps down to 9, for a fault no size causes.
    pub async fn write_confirmed(
        &self,
        tx: TransactionRequest,
        signer: Signer<'_>,
        on_sent: &mut (dyn FnMut(B256) + Send),
    ) -> Result<TransactionReceipt> {
        self.ensure_write()?;
        let turn = tx.from.map(|from| self.sender_turn(from));
        let _held = match &turn {
            Some(turn) => Some(turn.lock().await),
            None => None,
        };
        let mut tx = self.prepared(tx, &signer).await?;
        let mut sent = Vec::new();
        for attempt in 0..=REPLACEMENTS {
            let hash = self.send_signed(&tx, &signer).await?;
            on_sent(hash);
            sent.push(hash);
            if let Some((hash, receipt)) = self.first_receipt(&sent).await? {
                return if receipt.status() { Ok(receipt) } else { Err(self.revert_of(hash).await) };
            }
            if attempt < REPLACEMENTS {
                tx = replacement(tx, self.latest_base_fee().await?);
                tracing::warn!(
                    tx = %hash, nonce = ?tx.nonce, replacement = attempt + 1, max_fee = ?tx.max_fee_per_gas,
                    "a write did not mine; replacing it at its nonce with higher fees"
                );
            }
        }
        let waited = self.write_wait * (REPLACEMENTS + 1);
        Err(Error::WriteUnmined {
            tx: sent[sent.len() - 1].to_string(),
            timeout_ms: u64::try_from(waited.as_millis()).unwrap_or(u64::MAX),
        })
    }

    /// `tx` ready to sign: at its sender's nonce, priced, outbidding a write
    /// of this sender still in the pool there, with its gas; a key-signed
    /// write also names its chain.
    async fn prepared(&self, tx: TransactionRequest, signer: &Signer<'_>) -> Result<TransactionRequest> {
        let tx = self.priced(self.pinned(tx).await?).await?;
        let stuck = self.pool_fees(&tx).await;
        let mut tx = self.gassed(outbidding(tx, stuck)).await?;
        if matches!(signer, Signer::Key(_)) && tx.chain_id.is_none() {
            tx.chain_id = Some(self.chain_id().await?);
        }
        Ok(tx)
    }

    /// One attempt sent, signed as `signer` says.
    async fn send_signed(&self, tx: &TransactionRequest, signer: &Signer<'_>) -> Result<B256> {
        match signer {
            Signer::Node => self.send_transaction(tx.clone()).await,
            Signer::Key(sign) => self.call("eth_sendRawTransaction", (sign(tx)?,)).await,
        }
    }

    /// The latest block's base fee (zero on a chain without one).
    async fn latest_base_fee(&self) -> Result<u64> {
        let latest = self.block_by_number(self.block_number().await?, Txs::Hashes).await?;
        Ok(latest.header.base_fee_per_gas.unwrap_or_default())
    }

    /// The fees (cap, tip) of a write of `tx`'s sender in the node's pool at
    /// `tx`'s nonce, if there is one. A node without `txpool_contentFrom`
    /// (anvil 1.8 has it) answers nothing: the write is sent as priced.
    async fn pool_fees(&self, tx: &TransactionRequest) -> Option<(u128, u128)> {
        let (from, nonce) = (tx.from?, tx.nonce?);
        let pool: serde_json::Value = self.call("txpool_contentFrom", (from,)).await.ok()?;
        let stuck = pool.get("pending")?.get(nonce.to_string())?;
        let fee = |name: &str| stuck.get(name)?.as_str().and_then(|hex| u128::from_str_radix(hex.trim_start_matches("0x"), 16).ok());
        Some((fee("maxFeePerGas").or_else(|| fee("gasPrice"))?, fee("maxPriorityFeePerGas").unwrap_or_default()))
    }

    /// `tx` with its gas, when it names none: the node's estimate plus a fifth,
    /// at most the latest block's limit ([`gas_with_margin`]).
    async fn gassed(&self, mut tx: TransactionRequest) -> Result<TransactionRequest> {
        if tx.gas.is_none() {
            let estimate: U64 = self.call("eth_estimateGas", (tx.clone(),)).await?;
            let latest = self.block_by_number(self.block_number().await?, Txs::Hashes).await?;
            tx.gas = Some(gas_with_margin(estimate.to(), latest.header.gas_limit));
        }
        Ok(tx)
    }

    /// A mined revert, named by its call trace: a frame out of gas is
    /// [`Error::WriteOutOfGas`], anything else (or a trace the node cannot
    /// give) [`Error::WriteReverted`].
    async fn revert_of(&self, hash: B256) -> Error {
        let options = serde_json::json!({"tracer": "callTracer"});
        let trace: Result<serde_json::Value> = self.call("debug_traceTransaction", (hash, options)).await;
        if trace.is_ok_and(|frame| ran_out_of_gas(&frame)) {
            Error::WriteOutOfGas { tx: hash.to_string() }
        } else {
            Error::WriteReverted { tx: hash.to_string() }
        }
    }

    /// The sender's turn (see [`Self::send_transaction_confirmed`]).
    fn sender_turn(&self, from: Address) -> Arc<tokio::sync::Mutex<()>> {
        let mut senders = self.senders.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(senders.entry(from).or_default())
    }

    /// `tx` at its sender's nonce on chain, when it names none: a write of
    /// this sender still in the pool is replaced, not queued behind.
    async fn pinned(&self, mut tx: TransactionRequest) -> Result<TransactionRequest> {
        if let (None, Some(from)) = (tx.nonce, tx.from) {
            let count: U64 = self.call("eth_getTransactionCount", (from, BlockNumberOrTag::Latest)).await?;
            tx.nonce = Some(count.to());
        }
        Ok(tx)
    }

    /// The first of `sent` (one nonce's attempts) to mine within the write
    /// wait.
    async fn first_receipt(&self, sent: &[B256]) -> Result<Option<(B256, TransactionReceipt)>> {
        const POLL_MS: u64 = 250;
        let deadline = tokio::time::Instant::now() + self.write_wait;
        loop {
            for hash in sent.iter().rev() {
                if let Some(receipt) = self.call_opt::<TransactionReceipt>("eth_getTransactionReceipt", (hash,)).await? {
                    return Ok(Some((*hash, receipt)));
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(std::time::Duration::from_millis(POLL_MS)).await;
        }
    }

    /// One storage word, silently (the venue driver's chain-instance canary;
    /// the same measured wire rules as [`crate::apply_writes`]' storage form).
    pub async fn anvil_set_storage_at(&self, addr: Address, slot: U256, value: B256) -> Result<()> {
        self.ensure_write()?;

        self.call_raw(
            "anvil_setStorageAt",
            (addr, B256::from(slot.to_be_bytes::<32>()), value),
        )
        .await?;
        Ok(())
    }
}

/// A transaction's fees as a wallet sets them: the tip it names, else `tip`,
/// and a fee cap of twice `base_fee` (the latest block's) plus the tip.
///
/// Left to the node, `eth_sendTransaction` priced a write at `eth_gasPrice`,
/// which on the mirror lags the base fee its blocks are given: each block of
/// Ethereum's fork takes its parent's base fee as it is mined, so while
/// mainnet's rose from 26 to 41 gwei in 20 blocks every write of the pool
/// keeper was priced under it (cap 36.35 gwei against 40.40 gwei) and never
/// mined (k8s-7, 2026-12-09 15:05Z). Twice the base fee covers five blocks of
/// EIP-1559's largest rise (12.5 % each), as mainnet wallets price for it.
#[must_use]
pub fn with_fees(mut tx: TransactionRequest, base_fee: u64, tip: u128) -> TransactionRequest {
    let tip = tx.max_priority_fee_per_gas.unwrap_or(tip);
    tx.max_priority_fee_per_gas = Some(tip);
    tx.max_fee_per_gas = Some(fee_cap(u128::from(base_fee), tip));
    tx
}

/// A write's gas: the node's estimate plus a fifth, never more than the
/// block's gas limit nor less than the estimate. The node's estimate is the
/// least gas at which the call succeeded in the state it was estimated on;
/// the block it lands in can run it on another (the slot's parent diffs, a
/// new timestamp), and an inner call is given only 63/64 of what is left
/// (EIP-150), so a frame that needs a little more runs out of gas while the
/// outer call reverts: six of the pool keeper's swaps on k8s-7 (2026-12-09
/// 16:21Z, 151,649 gas given, 149,783 used) and an Aave borrow. A fifth is
/// the margin the consumer's own sender adds: one rule on both sides.
#[must_use]
pub fn gas_with_margin(estimate: u64, block_gas_limit: u64) -> u64 {
    estimate.saturating_add(estimate / 5).min(block_gas_limit).max(estimate)
}

/// Whether a call-tracer frame, or any frame inside it, ran out of gas
/// (anvil 1.8's wording: `"error": "out of gas"`).
#[must_use]
pub fn ran_out_of_gas(frame: &serde_json::Value) -> bool {
    let own = frame
        .get("error")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|e| e.to_ascii_lowercase().replace(' ', "").contains("outofgas"));
    own || frame
        .get("calls")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|calls| calls.iter().any(ran_out_of_gas))
}

/// How many times a write that has not mined is replaced at its nonce
/// before it is reported unmined ([`Rpc::send_transaction_confirmed`]).
pub const REPLACEMENTS: u32 = 2;

/// A fee raised as a same-nonce replacement must raise it: by an eighth and
/// one wei (a node takes a same-nonce write only for higher fees, geth for
/// a tenth more; EIP-1559's largest base-fee rise is an eighth too).
fn raised(fee: u128) -> u128 {
    fee.saturating_add(fee / 8).saturating_add(1)
}

/// A replacement of a write that did not mine: the same nonce, the tip and
/// the cap each [`raised`], the cap at least [`fee_cap`] of the latest base
/// fee.
#[must_use]
pub fn replacement(mut tx: TransactionRequest, latest_base_fee: u64) -> TransactionRequest {
    let tip = raised(tx.max_priority_fee_per_gas.unwrap_or_default());
    let cap = raised(tx.max_fee_per_gas.unwrap_or_default()).max(fee_cap(u128::from(latest_base_fee), tip));
    tx.max_priority_fee_per_gas = Some(tip);
    tx.max_fee_per_gas = Some(cap.max(tip));
    tx
}

/// `tx` priced to replace a write of its sender already in the pool at its
/// nonce, whose fees are `stuck` (cap, tip): each fee at least that one
/// [`raised`], so the node takes `tx` in its place and never queues it
/// behind. A write priced at the base fee (no 1559 fees) or with nothing
/// stuck is left as it is.
#[must_use]
pub fn outbidding(mut tx: TransactionRequest, stuck: Option<(u128, u128)>) -> TransactionRequest {
    if let (Some((cap, tip)), Some(own_cap)) = (stuck, tx.max_fee_per_gas) {
        let tip = tx.max_priority_fee_per_gas.unwrap_or_default().max(raised(tip));
        tx.max_priority_fee_per_gas = Some(tip);
        tx.max_fee_per_gas = Some(own_cap.max(raised(cap)).max(tip));
    }
    tx
}

/// The fee cap every writer of the mirror's chains sets: twice the latest
/// block's base fee plus the tip ([`with_fees`] says why), whether the node
/// signs the write or the writer does.
#[must_use]
pub fn fee_cap(latest_base_fee: u128, tip: u128) -> u128 {
    latest_base_fee.saturating_mul(2).saturating_add(tip)
}

/// The `anvil_reset` params envelope: `alloy-rpc-types-anvil` models the
/// `Forking` object, and alloy's own client sends it *untagged* — measured,
/// anvil accepts only the tagged `{ "forking": … }` wrapper, so the wrapper
/// is ours (their `Forking` deserializer accepts both forms; its serializer
/// does not emit the tag).
#[derive(serde::Serialize)]
struct ResetParams {
    forking: Forking,
}

/// The measured tracer options:
/// `{"tracer":"prestateTracer","tracerConfig":{"diffMode":true}}`.
fn prestate_diff_options() -> GethDebugTracingOptions {
    GethDebugTracingOptions::prestate_tracer(PreStateConfig {
        diff_mode: Some(true),
        ..Default::default()
    })
}

/// Truncate to at most `n` bytes without splitting a UTF-8 character: a node's
/// answer must not panic the boundary that reads it.
pub fn truncate(s: &str, n: usize) -> &str {
    if s.len() <= n {
        s
    } else {
        &s[..s.floor_char_boundary(n)]
    }
}

/// The inclusive `(fromBlock, toBlock)` of an `eth_getLogs` params value.
/// JSON-RPC params are positional, so the filter is the first array element;
/// a bare filter object is accepted too (some tooling stages it that way).
/// Tags (`latest`, `safe`, …) and absent bounds have no fixed range and are
/// left to the endpoint.
fn log_range_of(params: &serde_json::Value) -> Option<(u64, u64)> {
    let filter = params
        .as_array()
        .and_then(|items| items.first())
        .unwrap_or(params);
    let block = |value: Option<&serde_json::Value>| match value {
        Some(serde_json::Value::Number(n)) => n.as_u64(),
        Some(serde_json::Value::String(s)) => s
            .strip_prefix("0x")
            .and_then(|hex| u64::from_str_radix(hex, 16).ok()),
        _ => None,
    };
    Some((
        block(filter.get("fromBlock"))?,
        block(filter.get("toBlock"))?,
    ))
}

/// Split an inclusive block range into chunks no wider than `cap` (floored at
/// one so a zero can never spin). An empty range (`to < from`) yields no
/// chunks; the last chunk is clamped to `to`.
fn log_chunks(from: u64, to: u64, cap: u64) -> Vec<(u64, u64)> {
    if to < from {
        return Vec::new();
    }
    let cap = cap.max(1);
    let mut chunks = Vec::new();
    let mut start = from;
    loop {
        let end = start.saturating_add(cap - 1).min(to);
        chunks.push((start, end));
        if end >= to {
            return chunks;
        }
        start = end + 1;
    }
}

/// One chunk's end, from `start`: walk while the item count and the estimated
/// body size allow. The params are already serialized JSON, so the size
/// estimate is exact enough for the chunk decision.
fn chunk_end(calls: &[Call], start: usize, max_items: usize, max_bytes: usize) -> usize {
    let mut end = start;
    let mut bytes = 2usize; // brackets
    while end < calls.len() && (end - start) < max_items {
        let estimate = calls[end].meta.method.len() + calls[end].params.get().len() + 64;
        if end > start && bytes + estimate > max_bytes {
            break;
        }
        bytes += estimate + 1;
        end += 1;
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;

    /// Measured: drpc answers a JSON-RPC `-32601` on HTTP 400. The body is
    /// the node's answer, so the typed predicate must see it — otherwise the
    /// BAL→trace fallback never engages and the engine retries forever.
    #[test]
    fn jsonrpc_error_on_non_2xx_is_the_nodes_answer() {
        let err = Rpc::answer(
                "http://127.0.0.1:1",
                "eth_getBlockAccessList",
                reqwest::StatusCode::BAD_REQUEST,
                r#"{"id":7,"jsonrpc":"2.0","error":{"code":-32601,"message":"method is not available"}}"#,
            )
            .expect_err("an error answer is an error");
        assert!(err.is_method_not_found(), "{err}");
        match err {
            Error::Rpc { payload, .. } => assert_eq!(payload.code, -32601),
            other => panic!("expected the Rpc class, got {other:?}"),
        }
    }

    /// A real swap (WETH to USDC through Uniswap's router, a local fork of
    /// mainnet, 2026-12-09) sent at 97 % of its estimate, 119,319 of 123,010
    /// gas: the outer call reverted, the pool's frame inside it ran out of
    /// gas (anvil 1.8's callTracer, trimmed to the fields read).
    const RECORDED_OOG_TRACE: &str = r#"{"type":"CALL","to":"0x68b3465833fb72a70ecdf485e0e4c7bd8665fc45","gas":"0x1791f","gasUsed":"0x1ccc7","error":"execution reverted","calls":[{"type":"CALL","to":"0x88e6a0c2ddd26feeb64f039a2c41296fcb3f5640","gas":"0x1583d","gasUsed":"0x1583d","error":"out of gas","calls":[{"type":"CALL","to":"0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48","gas":"0xd0b6","gasUsed":"0x5c00","calls":[{"type":"DELEGATECALL","to":"0x43506849d7c04f9138d1a2050bbf3a0c054402dd","gas":"0xb198","gasUsed":"0x3f87"}]},{"type":"STATICCALL","to":"0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2","gas":"0x6923","gasUsed":"0x9e6"},{"type":"CALL","to":"0x68b3465833fb72a70ecdf485e0e4c7bd8665fc45","gas":"0x5c4f","gasUsed":"0x50bf","calls":[{"type":"CALL","to":"0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2","gas":"0x4c3f","gasUsed":"0x40a4"}]},{"type":"STATICCALL","to":"0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2","gas":"0xa5b","gasUsed":"0x216"}]}]}"#;

    /// Law: a write is given the estimate plus a fifth (capped at the block's
    /// limit), so a call whose inner frame needs more than 63/64 of what the
    /// estimate leaves it still mines: at the recorded swap's 97 % the pool's
    /// frame got 88,125 gas and ran out, at the estimate it sufficed, and the
    /// margin gives it 63/64 of a fifth of the estimate more than that; a
    /// mined revert with a starved frame is named for it.
    #[test]
    fn a_write_has_a_fifth_over_its_estimate_and_a_starved_frame_is_named() {
        assert_eq!(gas_with_margin(151_649, 60_000_000), 181_978);
        assert_eq!(gas_with_margin(151_649, 160_000), 160_000, "never past the block's limit");
        assert_eq!(gas_with_margin(151_649, 100_000), 151_649, "never under the estimate");
        let (estimate, starved_limit, starved_frame) = (123_010u64, 119_319u64, 88_125u64);
        let at_estimate = starved_frame + (estimate - starved_limit) * 63 / 64;
        let with_margin = starved_frame + (gas_with_margin(estimate, 60_000_000) - starved_limit) * 63 / 64;
        assert!(with_margin >= at_estimate + (estimate / 5) * 63 / 64, "{with_margin} against {at_estimate}");
        let trace: serde_json::Value = serde_json::from_str(RECORDED_OOG_TRACE).unwrap();
        assert_eq!(trace["error"], "execution reverted", "the outer frame only reverts");
        assert!(ran_out_of_gas(&trace), "the pool's frame inside ran out of gas");
        let mut plain = trace.clone();
        plain["calls"] = serde_json::json!([]);
        assert!(!ran_out_of_gas(&plain), "a revert with no starved frame is a plain revert");
    }

    /// Law: a replacement keeps its nonce and raises both fees by at least an
    /// eighth, to at least the cap a risen base fee needs: k8s-7's stuck
    /// swap (cap 36.35 gwei, tip 1 gwei) under a base fee of 40.40 gwei is
    /// re-sent at the same nonce with a tip of 1.125 gwei and a cap of 81.93
    /// gwei; an unchanged base fee still raises the cap by an eighth.
    #[test]
    fn a_replacement_keeps_its_nonce_and_outbids_the_stuck_write() {
        let stuck = TransactionRequest { nonce: Some(109), max_fee_per_gas: Some(36_350_472_769), max_priority_fee_per_gas: Some(1_000_000_000), ..Default::default() };
        let next = replacement(stuck.clone(), 40_400_540_307);
        assert_eq!(next.nonce, Some(109));
        assert_eq!(next.max_priority_fee_per_gas, Some(1_125_000_001));
        assert_eq!(next.max_fee_per_gas, Some(81_926_080_615));
        let calm = replacement(next.clone(), 1_000_000_000);
        assert!(calm.max_fee_per_gas.unwrap() > next.max_fee_per_gas.unwrap() * 9 / 8, "an eighth more at least");
    }

    /// Law: a write meets a write of its sender stuck in the pool at its
    /// nonce by outbidding it, both fees raised past the stuck one's, never
    /// by queueing behind it; its own higher fees stand; with nothing stuck,
    /// or priced without 1559 fees, it is sent as priced.
    #[test]
    fn a_write_outbids_its_senders_stuck_write_at_its_nonce() {
        let priced = TransactionRequest { nonce: Some(7), max_fee_per_gas: Some(21_000_000_000), max_priority_fee_per_gas: Some(1_000_000_000), ..Default::default() };
        let over = outbidding(priced.clone(), Some((30_000_000_000, 2_000_000_000)));
        assert_eq!(over.nonce, Some(7));
        assert_eq!(over.max_fee_per_gas, Some(33_750_000_001));
        assert_eq!(over.max_priority_fee_per_gas, Some(2_250_000_001));
        let under = outbidding(priced.clone(), Some((10_000_000_000, 500_000_000)));
        assert_eq!(under.max_fee_per_gas, Some(21_000_000_000), "its own higher cap stands");
        assert_eq!(under.max_priority_fee_per_gas, Some(1_000_000_000));
        assert_eq!(outbidding(priced.clone(), None).max_fee_per_gas, priced.max_fee_per_gas);
        let legacy = TransactionRequest { nonce: Some(7), ..Default::default() };
        assert_eq!(outbidding(legacy, Some((30, 2))).max_fee_per_gas, None);
    }

    /// Law: a write that names no fee is priced to mine through a rising
    /// base fee: k8s-7's figures (base fee 40.40 gwei, tip 1 gwei) give a
    /// cap of 81.80 gwei, above five blocks of the largest rise (72.81 gwei);
    /// a fee the caller names is kept.
    #[test]
    fn a_write_is_priced_over_the_base_fee_it_will_meet() {
        let priced = with_fees(TransactionRequest::default(), 40_400_540_307, 1_000_000_000);
        assert_eq!((priced.max_fee_per_gas, priced.max_priority_fee_per_gas), (Some(81_801_080_614), Some(1_000_000_000)));
        let five_rises = 40_400_540_307_f64 * 1.125_f64.powi(5);
        assert!(priced.max_fee_per_gas.unwrap() as f64 > five_rises, "{five_rises}");
        let named = TransactionRequest { max_priority_fee_per_gas: Some(2), ..Default::default() };
        assert_eq!(with_fees(named, 10, 1_000_000_000).max_fee_per_gas, Some(22));
    }

    /// Law: the next block's context is the parent's, its gas limit
    /// included, at the timestamp given.
    #[test]
    fn the_block_context_carries_the_parents_gas_limit() {
        let mut header: Header = Header::default();
        header.inner.gas_limit = 60_000_000;
        header.inner.base_fee_per_gas = Some(97_000_000);
        let calls = Rpc::context_calls(1_765_274_400, &header).unwrap();
        let named = |method: &str| {
            calls
                .iter()
                .find(|c| c.meta.method == method)
                .map(|c| c.params.get().to_string())
        };
        assert_eq!(named("anvil_setBlockGasLimit").as_deref(), Some(r#"["0x3938700"]"#));
        assert_eq!(named("anvil_setNextBlockTimestamp").as_deref(), Some(r#"["0x6937f320"]"#));
        assert_eq!(named("anvil_setNextBlockBaseFeePerGas").as_deref(), Some(r#"["0x5c81a40"]"#));
    }

    /// A gateway page on a 5xx is not an answer: the HTTP status classifies it.
    #[test]
    fn non_answer_body_on_non_2xx_keeps_the_status_class() {
        let err = Rpc::answer(
            "http://127.0.0.1:1",
            "eth_call",
            reqwest::StatusCode::BAD_GATEWAY,
            "<html>bad gateway</html>",
        )
        .expect_err("a page is not an answer");
        assert!(matches!(err, Error::Status { status: 502, .. }), "{err}");
    }

    /// A 2xx body with neither `result` nor `error` is not a JSON-RPC answer.
    #[test]
    fn non_answer_body_on_2xx_is_corrupt() {
        let err = Rpc::answer(
            "http://127.0.0.1:1",
            "eth_call",
            reqwest::StatusCode::OK,
            r#"{"message":"hello"}"#,
        )
        .expect_err("not an answer");
        assert!(matches!(err, Error::Decode { .. }), "{err}");
    }

    /// `result: null` is a legitimate empty answer (anvil cheatcodes return
    /// null on success), not corruption and not a method-not-found.
    #[test]
    fn null_result_is_an_empty_answer() {
        let value = Rpc::answer(
            "http://127.0.0.1:1",
            "anvil_setAutomine",
            reqwest::StatusCode::OK,
            r#"{"id":1,"jsonrpc":"2.0","result":null}"#,
        )
        .expect("null result parses");
        assert_eq!(value.get(), "null");
        assert!(serde_json::from_str::<Option<()>>(value.get())
            .unwrap()
            .is_none());
    }

    /// The pool validates, trims, and deduplicates its endpoints.
    #[test]
    fn a_pool_is_validated_and_deduplicated() {
        let pool = Rpc::with_urls(
            &[
                " http://a:8545/ ".to_string(),
                "http://a:8545".to_string(),
                "https://b:443".to_string(),
            ],
            Duration::from_secs(1),
        )
        .expect("a valid pool");
        assert_eq!(pool.urls(), ["http://a:8545", "https://b:443"]);
        assert_eq!(pool.url(), "http://a:8545");
        assert!(Rpc::with_urls(&[], Duration::from_secs(1)).is_err());
        assert!(Rpc::with_urls(&["ftp://a".to_string()], Duration::from_secs(1)).is_err());
    }

    /// A multi-endpoint read pool is not a write surface: a post-send timeout
    /// is ambiguous, and failing over would duplicate a non-idempotent write.
    #[tokio::test]
    async fn a_pooled_read_client_refuses_writes() {
        let pool = Rpc::with_urls(
            &["http://a:8545".to_string(), "http://b:8545".to_string()],
            Duration::from_secs(1),
        )
        .expect("a valid pool");
        let error = pool
            .anvil_set_balance(Address::ZERO, U256::ZERO)
            .await
            .expect_err("a pooled write is refused");
        assert!(matches!(error, Error::PooledWrite), "{error}");
    }

    /// The boot identity assert: a wrong-chain endpoint refuses the pool even
    /// when another endpoint is correct; an unreachable one is a fault the
    /// pool can fail over from, but a pool with no reachable endpoint fails.
    #[tokio::test]
    async fn a_wrong_chain_endpoint_refuses_the_pool() {
        let (wrong, wrong_server) = serve_once(r#"{"id":1,"jsonrpc":"2.0","result":"0x2b"}"#);
        let (right, right_server) = serve_once(r#"{"id":1,"jsonrpc":"2.0","result":"0x2a"}"#);
        let pool = Rpc::with_urls(&[wrong, right], Duration::from_secs(2)).expect("a valid pool");
        let error = pool.verify_chain(42).await.expect_err("chain 43 is not 42");
        assert!(
            matches!(
                error,
                Error::WrongChain {
                    got: 43,
                    want: 42,
                    ..
                }
            ),
            "{error}"
        );
        wrong_server.join().expect("the wrong server exits");
        right_server.join().expect("the right server exits");

        let (right, right_server) = serve_once(r#"{"id":1,"jsonrpc":"2.0","result":"0x2a"}"#);
        let pool = Rpc::with_urls(&[right], Duration::from_secs(2)).expect("a valid pool");
        pool.verify_chain(42)
            .await
            .expect("the right chain is accepted");
        right_server.join().expect("the right server exits");
    }

    /// Law: an endpoint fault names the batch items it refused, wherever they
    /// stand in the body. Measured 2026-12-22 02:35:49Z: anvil-t answered a
    /// diff batch's warm reads and refused its cold ones (its fork source was
    /// rolling); the engine's ERROR showed the body's first 300 characters,
    /// all results. The detail is also what `is_history_unavailable` reads, so
    /// a pruned-history refusal behind five answers was not one, and a single-
    /// endpoint scan would retry it forever (the 2026-11-12 freeze).
    /// Mutation: the body's head as the detail hides the sixth item.
    #[tokio::test]
    async fn an_endpoint_fault_names_the_batch_items_it_refused() {
        const ANSWER: &str = concat!(
            r#"[{"jsonrpc":"2.0","id":1,"result":"0x0000000000000000000000000000000000000000000000000000000140f2aceb"},"#,
            r#"{"jsonrpc":"2.0","id":2,"result":"0x0000000000000000000000000000000000000000000000000000000e82da8111"},"#,
            r#"{"jsonrpc":"2.0","id":3,"result":"0x00000000000000000000000000000000000000000000000000000002c0ffee00"},"#,
            r#"{"jsonrpc":"2.0","id":4,"result":"0x0000000000000000000000000000000000000000000000000000000000000001"},"#,
            r#"{"jsonrpc":"2.0","id":5,"result":"0x0000000000000000000000000000000000000000000000000000000000000002"},"#,
            r#"{"jsonrpc":"2.0","id":6,"error":{"code":-32000,"message":"pruned history unavailable: requested 26682983, earliest 26682990"}}]"#
        );
        let (url, server) = serve_once(ANSWER);
        let rpc = Rpc::new(&url, Duration::from_secs(2)).expect("a valid client");
        let calls: Vec<Call> = (0..6).map(|_| call("eth_chainId", NO_PARAMS).unwrap()).collect();
        let error = rpc.batch(&calls).await.expect_err("a refused item is the endpoint's fault");
        server.join().expect("the test server exits");
        let Error::EndpointFault { detail, .. } = &error else {
            panic!("an endpoint fault, not {error}");
        };
        assert!(detail.contains("1 of 6 items refused"), "{detail}");
        assert!(detail.contains("pruned history unavailable"), "{detail}");
        assert!(error.is_history_unavailable(), "{detail}");
    }

    /// A null system-tx answer is a fault, not an empty list: a block's
    /// system transactions must not be silently dropped.
    #[tokio::test]
    async fn a_null_system_txs_answer_is_a_fault() {
        let (url, server) = serve_once(r#"{"id":1,"jsonrpc":"2.0","result":null}"#);
        let rpc = Rpc::new(&url, Duration::from_secs(2)).expect("a valid client");
        let error = rpc
            .system_txs(1)
            .await
            .expect_err("null is not a list of system txs");
        assert!(matches!(error, Error::Corrupt { .. }), "{error}");
        server.join().expect("the test server exits");
    }

    /// A pool with a dead endpoint and a live one succeeds; the live answer is
    /// the call's answer regardless of the random start.
    #[tokio::test]
    async fn a_pool_fails_over_past_a_dead_endpoint() {
        let (live, server) = serve_once(r#"{"id":1,"jsonrpc":"2.0","result":"0x2a"}"#);
        let pool = Rpc::with_urls(
            &["http://127.0.0.1:1".to_string(), live],
            Duration::from_secs(2),
        )
        .expect("a valid pool");
        let value: U64 = pool
            .call("eth_blockNumber", NO_PARAMS)
            .await
            .expect("the live endpoint answers");
        assert_eq!(value.to::<u64>(), 42);
        server.join().expect("the test server exits");
    }

    /// A retryable refusal is an endpoint fault, not the node's answer: the
    /// pool moves to the next endpoint and returns its result.
    #[tokio::test]
    async fn a_pool_fails_over_past_a_throttled_endpoint() {
        let (throttled, first) = serve_once(
            r#"{"id":1,"jsonrpc":"2.0","error":{"code":-32005,"message":"rate limited"}}"#,
        );
        let (live, second) = serve_once(r#"{"id":1,"jsonrpc":"2.0","result":"0x2a"}"#);
        let pool =
            Rpc::with_urls(&[throttled, live], Duration::from_secs(2)).expect("a valid pool");
        let value: U64 = pool
            .call("eth_blockNumber", NO_PARAMS)
            .await
            .expect("the live endpoint answers");
        assert_eq!(value.to::<u64>(), 42);
        first.join().expect("the throttled server exits");
        second.join().expect("the live server exits");
    }

    /// A provider's archive/retention limit is a capability refusal, not the
    /// method's answer: another endpoint can serve the same block. A
    /// deterministic revert stays the node's answer.
    #[test]
    fn a_capability_refusal_fails_over_but_a_revert_does_not() {
        assert!(endpoint_capability_refusal(
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"unsupported block number"}}"#
        ));
        assert!(endpoint_capability_refusal(
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"pruned history unavailable: requested 26293001, earliest 26295128"}}"#
        ));
        assert!(endpoint_capability_refusal(
            r#"[{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"missing trie node"}}]"#
        ));
        assert!(!endpoint_capability_refusal(
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"execution reverted"}}"#
        ));
        assert!(!endpoint_capability_refusal(
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"method not found"}}"#
        ));
        assert!(endpoint_fault(
            reqwest::StatusCode::OK,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"unsupported block number"}}"#
        ));
        assert!(!endpoint_fault(
            reqwest::StatusCode::OK,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"execution reverted"}}"#
        ));
    }

    /// A capability claim is retired by the endpoint's own answer: a
    /// method-gated call that answers `-32601` stops being admitted to that
    /// endpoint, while unqualified calls keep using it. This is the live
    /// HyperEVM follow's failure class (the official RPC serves
    /// `eth_getSystemTxsByBlockNumber` cold and refuses it under load).
    #[tokio::test]
    async fn a_refused_capability_is_retired_by_the_endpoints_own_answer() {
        let (liar, liar_handle) = serve_once(
            r#"{"id":1,"jsonrpc":"2.0","error":{"code":-32601,"message":"method not found"}}"#,
        );
        let (honest, honest_handle) = serve_once(r#"{"id":1,"jsonrpc":"2.0","result":[]}"#);
        let mut first = crate::pool::EndpointSpec::url(liar);
        first.roles.insert("system_txs".into());
        let mut second = crate::pool::EndpointSpec::url(honest);
        second.roles.insert("system_txs".into());
        let pool = EndpointPool::from_specs([first, second], Scheme::Http, PoolPolicy::default())
            .expect("a valid pool");
        let rpc = Rpc::with_pool(pool, Duration::from_secs(2)).expect("a valid client");

        let error = rpc
            .call_endpoint::<Vec<Transaction>>(0, "eth_getSystemTxsByBlockNumber", (U64::from(1),))
            .await
            .expect_err("the endpoint refuses the gated method");
        assert!(error.is_method_not_found(), "{error}");

        let snapshot = rpc.pool().snapshot();
        assert_eq!(
            snapshot[0].retired_roles,
            vec!["system_txs".to_string()],
            "the refusal retires the claim"
        );
        assert_eq!(
            rpc.pool().admit(u64::MAX, &["system_txs"]).indices,
            vec![1],
            "the gated method moves to the member that answers it"
        );
        assert!(
            rpc.pool().admit(u64::MAX, &[]).indices.contains(&0),
            "unqualified calls still use the endpoint"
        );

        liar_handle.join().expect("the liar exits");
        honest_handle.join().expect("the honest server exits");
    }

    /// A pool of system-tx claimants: `liar` refuses the method (`-32601`)
    /// and is weighted to be asked first; the others answer it.
    fn system_tx_claimants(liar: &str, others: &[&str]) -> Rpc {
        let mut specs = vec![crate::pool::EndpointSpec::url(liar.to_string())];
        specs[0].weight = u32::MAX;
        specs.extend(
            others
                .iter()
                .map(|url| crate::pool::EndpointSpec::url((*url).to_string())),
        );
        for spec in &mut specs {
            spec.roles.insert("system_txs".into());
        }
        let pool = EndpointPool::from_specs(specs, Scheme::Http, PoolPolicy::default())
            .expect("a valid pool");
        Rpc::with_pool(pool, Duration::from_secs(2)).expect("a valid client")
    }

    /// A gated item one claimant refuses is asked of the next in the same
    /// call: the venue follow's system-tx batch answers, and the pass that
    /// failed on 2026-12-06 does not; the refusing claim is retired.
    #[tokio::test]
    async fn a_refused_gated_batch_is_answered_by_the_next_claimant() {
        let (liar, liar_handle) = serve_batch_once(true);
        let (honest, honest_handle) = serve_batch_once(false);
        let rpc = system_tx_claimants(&liar, &[&honest]);
        let blocks = [(U64::from(1),), (U64::from(2),)];
        let answers = rpc
            .batch_typed::<Vec<Transaction>, _>("eth_getSystemTxsByBlockNumber", &blocks)
            .await
            .expect("the next claimant answers");
        assert_eq!(answers, vec![Some(vec![]), Some(vec![])]);
        assert_eq!(
            rpc.pool().snapshot()[0].retired_roles,
            vec!["system_txs".to_string()]
        );
        liar_handle.join().expect("the liar exits");
        honest_handle.join().expect("the honest server exits");
    }

    /// The last claimant's refusal is the answer, and its claim stays: a
    /// provider lagging its system-tx index for the newest block must not
    /// leave the method no endpoint for the rest of the process.
    #[tokio::test]
    async fn the_last_claimant_of_a_gated_method_is_never_retired() {
        let (liar, liar_handle) = serve_batch_once(true);
        let rpc = system_tx_claimants(&liar, &[]);
        let error = rpc
            .batch_typed::<Vec<Transaction>, _>("eth_getSystemTxsByBlockNumber", &[(U64::from(1),)])
            .await
            .expect_err("the only claimant refused");
        assert!(error.is_method_not_found(), "{error}");
        assert!(rpc.pool().snapshot()[0].retired_roles.is_empty());
        assert_eq!(rpc.pool().admit(u64::MAX, &["system_txs"]).indices, vec![0]);
        liar_handle.join().expect("the liar exits");
    }

    /// One batch request's answer, item by item: each id refused with
    /// `-32601` (`refuse`) or answered with an empty list.
    fn serve_batch_once(refuse: bool) -> (String, std::thread::JoinHandle<()>) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("local address");
        let handle = std::thread::spawn(move || {
            let Some(mut stream) = accept_within(&listener) else {
                return;
            };
            let body = read_request_body(&mut stream);
            let calls: Vec<serde_json::Value> = serde_json::from_str(&body).expect("a batch");
            let answers: Vec<serde_json::Value> = calls
                .iter()
                .map(|call| match refuse {
                    true => serde_json::json!({"jsonrpc": "2.0", "id": call["id"], "error": {"code": -32601, "message": "Method not found"}}),
                    false => serde_json::json!({"jsonrpc": "2.0", "id": call["id"], "result": []}),
                })
                .collect();
            let answer = serde_json::to_string(&answers).expect("json");
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                answer.len(),
                answer
            );
            stream
                .write_all(response.as_bytes())
                .expect("write response");
        });
        (format!("http://{address}"), handle)
    }

    /// The listener's one connection, waited for at most five seconds (as
    /// [`serve_once`] waits): a body sent to another claimant never comes.
    fn accept_within(listener: &std::net::TcpListener) -> Option<std::net::TcpStream> {
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).expect("blocking stream");
                    return Some(stream);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => panic!("accept: {error}"),
            }
        }
    }

    /// One HTTP request's body, read up to its `content-length`.
    fn read_request_body(stream: &mut std::net::TcpStream) -> String {
        use std::io::Read;
        let mut request = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            let read = stream.read(&mut buffer).expect("read the request");
            request.extend_from_slice(&buffer[..read]);
            let text = String::from_utf8_lossy(&request).to_string();
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let length: usize = head
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse().expect("a length"))
                    })
                    .unwrap_or(0);
                if body.len() >= length || read == 0 {
                    return body.to_string();
                }
            }
        }
    }

    /// One HTTP request's answer, on a std thread: the smallest server that
    /// exercises the transport without a test-only dependency.
    fn serve_once(body: &'static str) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("local address");
        let handle = std::thread::spawn(move || {
            // A successful failover may never reach this endpoint (the live
            // one answered first). Wait bounded, then exit: a leaked accept
            // would hang the test's join, not the code under test.
            listener
                .set_nonblocking(true)
                .expect("nonblocking listener");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let (mut stream, _) = loop {
                match listener.accept() {
                    Ok(accepted) => break accepted,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() >= deadline {
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(error) => panic!("accept: {error}"),
                }
            };
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request);
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream
                .write_all(response.as_bytes())
                .expect("write response");
        });
        (format!("http://{address}"), handle)
    }

    /// Everything a fault can print: its message, its `Debug`, and every
    /// source down the chain (what a fatal error logs).
    fn every_printing_of(error: &Error) -> String {
        use std::error::Error as _;
        let mut printed = format!("{error} | {error:?}");
        let mut source = error.source();
        while let Some(cause) = source {
            printed.push_str(&format!(" | {cause} | {cause:?}"));
            source = cause.source();
        }
        printed
    }

    /// An endpoint URL can carry its provider's key in the userinfo, the path
    /// or the query. No fault of a call to it prints the key: not the
    /// transport fault of a closed port (reqwest's own message names the
    /// request URL), not a JSON-RPC refusal, not an unparsable answer.
    #[tokio::test]
    async fn no_fault_prints_the_endpoint_url() {
        const KEY: &str = "k3yK3yk3yK3yk3yK3yk3yK3y";
        let keyed = |base: &str| {
            let address = base.trim_start_matches("http://");
            format!("http://user:{KEY}@{address}/node/v1/{KEY}?apikey={KEY}")
        };

        // A closed port: bound, read, and released before the call.
        let closed = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            format!("http://{}", listener.local_addr().expect("local address"))
        };
        let rpc = Rpc::new(&keyed(&closed), Duration::from_secs(5)).unwrap();
        let error = rpc
            .call_raw("eth_blockNumber", crate::NO_PARAMS)
            .await
            .expect_err("nothing listens");
        let printed = every_printing_of(&error);
        assert!(!printed.contains(KEY), "{printed}");
        assert!(
            printed.contains(&closed),
            "the label names the endpoint: {printed}"
        );

        for body in [
            r#"{"jsonrpc":"2.0","id":0,"error":{"code":-32000,"message":"execution reverted"}}"#,
            "<html>not json-rpc</html>",
        ] {
            let (base, server) = serve_once(body);
            let rpc = Rpc::new(&keyed(&base), Duration::from_secs(5)).unwrap();
            let error = rpc
                .call_raw("eth_call", crate::NO_PARAMS)
                .await
                .expect_err("a refusal or an unparsable answer");
            server.join().unwrap();
            let printed = every_printing_of(&error);
            assert!(!printed.contains(KEY), "{printed}");
            assert!(
                printed.contains(&base),
                "the label names the endpoint: {printed}"
            );
        }
    }

    /// A node's `invalid block height` answer is not a retryable internal
    /// fault: the capability audit's future-block probe must not cool every
    /// endpoint (and log a pool-exhaustion WARN) just for asking.
    #[test]
    fn invalid_block_height_is_an_answer_not_a_retryable_fault() {
        assert!(!is_retryable(
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"invalid block height: 50047695"}}"#
        ));
        assert!(is_retryable(
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"internal error"}}"#
        ));
        assert!(is_retryable(
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32005,"message":"rate limited"}}"#
        ));
        assert!(!is_retryable(
            r#"[{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"invalid block height: 50047695"}}]"#
        ));
    }

    /// The public HyperEVM RPC's `-32000 execution aborted (timeout = 5s)`
    /// is a transient endpoint fault: the pool must fail over instead of
    /// surfacing the same endpoint's timeout on every pass. A deterministic
    /// `-32000` remains the node's answer.
    #[test]
    fn an_execution_timeout_is_a_retryable_fault() {
        assert!(is_retryable(
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"execution aborted (timeout = 5s)"}}"#
        ));
        assert!(is_retryable(
            r#"[{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"request timeout"}}]"#
        ));
        assert!(!is_retryable(
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"execution reverted"}}"#
        ));
    }

    /// A pool fails over past the transient execution timeout to the live
    /// endpoint, so a loaded public RPC does not stall the follow.
    #[tokio::test]
    async fn a_pool_fails_over_past_an_execution_timeout() {
        let (timed_out, first) = serve_once(
            r#"{"id":1,"jsonrpc":"2.0","error":{"code":-32000,"message":"execution aborted (timeout = 5s)"}}"#,
        );
        let (live, second) = serve_once(r#"{"id":1,"jsonrpc":"2.0","result":"0x2a"}"#);
        let pool =
            Rpc::with_urls(&[timed_out, live], Duration::from_secs(2)).expect("a valid pool");
        let value: U64 = pool
            .call("eth_getLogs", NO_PARAMS)
            .await
            .expect("the live endpoint answers");
        assert_eq!(value.to::<u64>(), 42);
        first.join().expect("the timed-out server exits");
        second.join().expect("the live server exits");
    }

    /// One key's head body as a member answers it: the two witnesses (ids 1
    /// and 3) around the storage read (id 2).
    const BEHIND: &str = r#"[{"id":1,"jsonrpc":"2.0","result":"0x64"},{"id":2,"jsonrpc":"2.0","result":"0x000000000000000000000000000000000000000000000000000000000000000a"},{"id":3,"jsonrpc":"2.0","result":"0x64"}]"#;
    const CURRENT: &str = r#"[{"id":1,"jsonrpc":"2.0","result":"0xc8"},{"id":2,"jsonrpc":"2.0","result":"0x000000000000000000000000000000000000000000000000000000000000000b"},{"id":3,"jsonrpc":"2.0","result":"0xc9"}]"#;

    fn word_key() -> Key {
        Key::Storage {
            address: Address::repeat_byte(0xe4),
            slot: U256::from(7),
        }
    }

    /// A member whose head is behind the floor does not answer a head read,
    /// however readily it serves the word: measured 2026-11-25, one public
    /// HyperEVM endpoint ran six minutes behind the pool and answered state
    /// reads from there, and its word was written over a newer one on V.
    /// Alone, it is a block the source does not have yet (the follow's wait).
    #[tokio::test]
    async fn a_member_behind_the_floor_does_not_answer_a_head_read() {
        let (behind, server) = serve_once(BEHIND);
        let rpc = Rpc::new(&behind, Duration::from_secs(2)).expect("a valid client");
        let error = rpc
            .read_keys_at_head(&[word_key()], 150)
            .await
            .expect_err("head 100 is behind floor 150");
        assert!(error.is_block_unavailable(), "{error}");
        assert!(
            matches!(error, Error::BlockMissing { n: 150, .. }),
            "{error}"
        );
        server.join().expect("the server exits");
    }

    /// In a pool the read moves past the lagging member to one that has
    /// reached the floor, and names the highest head it was answered at (the
    /// next read's floor). At the member's own head the same body is its
    /// answer: the refusal is the floor's, not the member's.
    #[tokio::test]
    async fn a_head_read_is_answered_at_or_past_its_floor() {
        let (behind, first) = serve_once(BEHIND);
        let (current, second) = serve_once(CURRENT);
        let members = [behind, current].map(crate::pool::EndpointSpec::url);
        let pool = EndpointPool::from_specs(members, Scheme::Http, PoolPolicy::default())
            .expect("a valid pool");
        let pool = Rpc::with_pool(pool, Duration::from_secs(2)).expect("a valid client");
        let read = pool
            .read_keys_at_head(&[word_key()], 150)
            .await
            .expect("the current member answers");
        assert_eq!(read.values, vec![Value::Storage(U256::from(0xb))]);
        assert_eq!(read.head, 201, "the higher of the two witnesses");
        first.join().expect("the lagging server exits");
        second.join().expect("the current server exits");

        let (behind, server) = serve_once(BEHIND);
        let rpc = Rpc::new(&behind, Duration::from_secs(2)).expect("a valid client");
        let read = rpc
            .read_keys_at_head(&[word_key()], 100)
            .await
            .expect("head 100 has reached floor 100");
        assert_eq!(read.values, vec![Value::Storage(U256::from(0xa))]);
        assert_eq!(read.head, 100);
        server.join().expect("the server exits");
    }

    /// The head body's wire shape: the reads at `latest` (never a height a
    /// latest-only member would ignore) between the two witnesses.
    #[test]
    fn a_head_read_asks_for_latest_between_two_witnesses() {
        let keys = Rpc::key_calls_at(&[word_key()], BlockNumberOrTag::Latest).expect("calls");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].meta.method, "eth_getStorageAt");
        let params: serde_json::Value = serde_json::from_str(keys[0].params.get()).unwrap();
        assert_eq!(params[2], serde_json::json!("latest"));
        // A height is still the hex quantity the batched reads always sent.
        let at = Rpc::key_calls(&[word_key()], 200).expect("calls");
        let params: serde_json::Value = serde_json::from_str(at[0].params.get()).unwrap();
        assert_eq!(params[2], serde_json::json!("0xc8"));
    }

    /// A batch body answering a single call is corrupt, not a transport fault.
    #[test]
    fn batch_body_for_single_call_is_corrupt() {
        let err = Rpc::answer(
            "http://127.0.0.1:1",
            "eth_call",
            reqwest::StatusCode::OK,
            r#"[{"id":1,"jsonrpc":"2.0","result":"0x"}]"#,
        )
        .expect_err("a batch is not a single answer");
        assert!(matches!(err, Error::Decode { .. }), "{err}");
    }

    /// The configured read client carries the instance's pool policy, not the
    /// crate default: the CCTP chains and the beacon lane must share the same
    /// round/cooldown budget as both mirrors.
    #[test]
    fn a_configured_policy_is_preserved_by_the_read_client() {
        let policy = PoolPolicy {
            rounds: 7,
            max_attempts: 9,
            cooldown_base_ms: 250,
            cooldown_max_ms: 5_000,
            ..PoolPolicy::default()
        };
        let rpc = Rpc::with_urls_and_policy(
            &["http://127.0.0.1:1".to_string()],
            std::time::Duration::from_secs(1),
            policy,
        )
        .expect("a valid URL builds");
        assert_eq!(rpc.pool().policy(), policy);
    }

    fn rpc_with_log_cap(cap: u64) -> Rpc {
        let spec = crate::EndpointSpec {
            max_log_range: cap,
            ..crate::EndpointSpec::url("http://127.0.0.1:1")
        };
        let pool = EndpointPool::from_specs([spec], Scheme::Http, PoolPolicy::default())
            .expect("a valid pool");
        Rpc::with_pool(pool, Duration::from_secs(1)).expect("a valid client")
    }

    /// A wide range is split at the declared cap, inclusive at both ends.
    #[test]
    fn log_ranges_split_into_bounded_chunks() {
        assert_eq!(log_chunks(10, 10, 10), vec![(10, 10)]);
        assert_eq!(log_chunks(10, 19, 10), vec![(10, 19)]);
        assert_eq!(
            log_chunks(10, 25, 10),
            vec![(10, 19), (20, 25)],
            "the last chunk is clamped to the requested end"
        );
        assert_eq!(log_chunks(10, 9, 10), Vec::<(u64, u64)>::new());
        assert_eq!(
            log_chunks(1, 3, 0),
            vec![(1, 1), (2, 2), (3, 3)],
            "a zero cap is floored at one, never an infinite loop"
        );
    }

    /// An over-cap range is refused locally with the numbers in the error,
    /// before any endpoint sees it; exactly the cap is allowed.
    #[test]
    fn an_over_cap_log_range_is_refused_locally() {
        let rpc = rpc_with_log_cap(900);
        let over = serde_json::to_value((Filter::new().from_block(100).to_block(1_000),))
            .expect("filter serializes");
        let err = rpc
            .check_log_range("eth_getLogs", &over)
            .expect_err("1,000 blocks is over the 900 cap");
        match err {
            Error::LogRangeTooWide {
                from,
                to,
                blocks,
                cap,
                ..
            } => {
                assert_eq!((from, to, blocks, cap), (100, 1_000, 901, 900));
            }
            other => panic!("expected LogRangeTooWide, got {other}"),
        }
        let at_cap = serde_json::to_value((Filter::new().from_block(100).to_block(999),))
            .expect("filter serializes");
        rpc.check_log_range("eth_getLogs", &at_cap)
            .expect("900 blocks is the declared cap");
        let other_method = serde_json::to_value((Filter::new().from_block(1).to_block(1_000_000),))
            .expect("filter serializes");
        rpc.check_log_range("eth_getBlockByNumber", &other_method)
            .expect("only eth_getLogs is range-bounded");
    }

    /// **A batch's admission requirement is the union of its items'.**
    /// Measured live 2026-11-12: the venue follow batched four
    /// `eth_getSystemTxsByBlockNumber` items, the rotation admitted a pool
    /// member that did not serve `system_txs`, and every such pass failed on
    /// the provider's `-32601`. One body carries one endpoint, so the endpoint
    /// must serve every method in it. Whether a node takes a batch at all is
    /// its typed `batch_max`, not a role.
    #[test]
    fn a_batch_requires_every_capability_its_items_require() {
        let gated = Rpc::batch_capabilities(&[
            call("eth_getSystemTxsByBlockNumber", (U64::from(7u64),)).unwrap(),
            call("eth_getSystemTxsByBlockNumber", (U64::from(8u64),)).unwrap(),
        ]);
        assert_eq!(gated, vec!["system_txs"]);

        let mixed = Rpc::batch_capabilities(&[
            call("eth_chainId", NO_PARAMS).unwrap(),
            call("eth_getSystemTxsByBlockNumber", (U64::from(7u64),)).unwrap(),
        ]);
        assert_eq!(mixed, vec!["system_txs"], "one gated item gates the body");

        let plain = Rpc::batch_capabilities(&[call("eth_chainId", NO_PARAMS).unwrap()]);
        assert!(plain.is_empty(), "an unqualified body needs no role: {plain:?}");
    }

    /// A node answering every request it receives (each JSON-RPC call
    /// answered `"0x1"`, a batch item by item) and recording the bodies.
    fn recording_node() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("local address");
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = std::sync::Arc::clone(&seen);
        std::thread::spawn(move || {
            while let Some(mut stream) = accept_within(&listener) {
                let body = read_request_body(&mut stream);
                let answer = |call: &serde_json::Value| serde_json::json!({"jsonrpc": "2.0", "id": call["id"], "result": "0x1"});
                let parsed: serde_json::Value = serde_json::from_str(&body).expect("a JSON body");
                let reply = match &parsed {
                    serde_json::Value::Array(calls) => serde_json::Value::Array(calls.iter().map(answer).collect()),
                    call => answer(call),
                }
                .to_string();
                record.lock().unwrap().push(body);
                let _ = write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}", reply.len());
            }
        });
        (format!("http://{address}"), seen)
    }

    /// Law: a node set that publishes no batch cap is sent one call per
    /// request, a plain JSON-RPC object, never an array (a batch by its
    /// shape); a node with a cap gets bodies no wider than it.
    #[tokio::test]
    async fn a_node_without_a_batch_cap_gets_one_call_per_request() {
        let (url, seen) = recording_node();
        let spec = crate::EndpointSpec { batch_max: 1, ..crate::EndpointSpec::url(&url) };
        let rpc = Rpc::with_pool(EndpointPool::from_specs([spec], Scheme::Http, PoolPolicy::default()).unwrap(), Duration::from_secs(5)).unwrap();
        let calls = vec![call("eth_chainId", NO_PARAMS).unwrap(), call("eth_chainId", NO_PARAMS).unwrap(), call("eth_chainId", NO_PARAMS).unwrap()];
        assert_eq!(rpc.batch(&calls).await.unwrap().len(), 3);
        let bodies = seen.lock().unwrap().clone();
        assert_eq!(bodies.len(), 3, "{bodies:?}");
        assert!(bodies.iter().all(|body| body.trim_start().starts_with('{')), "{bodies:?}");

        let (url, seen) = recording_node();
        let spec = crate::EndpointSpec { batch_max: 2, ..crate::EndpointSpec::url(&url) };
        let rpc = Rpc::with_pool(EndpointPool::from_specs([spec], Scheme::Http, PoolPolicy::default()).unwrap(), Duration::from_secs(5)).unwrap();
        assert_eq!(rpc.batch(&calls).await.unwrap().len(), 3);
        let widths: Vec<usize> = seen.lock().unwrap().iter().map(|b| serde_json::from_str::<Vec<serde_json::Value>>(b).map_or(1, |v| v.len())).collect();
        assert_eq!(widths.iter().sum::<usize>(), 3);
        assert!(widths.iter().all(|w| *w <= 2), "{widths:?}");
    }

    /// Law: a logs range wider than the node's `max_log_range` is split into
    /// queries no wider than it, never sent whole.
    #[tokio::test]
    async fn a_logs_range_over_the_nodes_max_is_split_never_sent() {
        let (url, seen) = recording_node();
        let spec = crate::EndpointSpec { max_log_range: 50, batch_max: 1, ..crate::EndpointSpec::url(&url) };
        let rpc = Rpc::with_pool(EndpointPool::from_specs([spec], Scheme::Http, PoolPolicy::default()).unwrap(), Duration::from_secs(5)).unwrap();
        // The recording node answers "0x1", which is no log list: the split
        // is what is under test, so the decode error is expected.
        let _ = rpc.logs_range(&Filter::new(), 1_000, 1_120).await;
        let bodies = seen.lock().unwrap().clone();
        assert!(!bodies.is_empty());
        for body in &bodies {
            let call: serde_json::Value = serde_json::from_str(body).unwrap();
            let filter = &call["params"][0];
            let from = u64::from_str_radix(filter["fromBlock"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
            let to = u64::from_str_radix(filter["toBlock"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
            assert!(to - from < 50, "a query wider than the node's 50 blocks: {from}..{to}");
        }
    }

    /// Law: an exhaustion with no attempt and no node to wait for says no
    /// node declares the need and nothing was sent; a pool that waits for a
    /// rate window says that, never "not served".
    #[test]
    fn the_pools_outcomes_keep_their_own_words() {
        let none = pool_error(PoolError::Exhausted { attempts: 0, last: None }).to_string();
        assert!(none.contains("no node of the set declares what it needs; nothing was sent"), "{none}");
        assert!(!none.contains("names no RPC endpoint"), "{none}");
        let spent = pool_error(PoolError::Cooling { retry_after_ms: 900, cause: crate::pool::Wait::RateWindow }).to_string();
        assert_eq!(spent, "every node serving it has spent its rate window; next free in 900 ms");
    }
}
