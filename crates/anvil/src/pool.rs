//! The shared endpoint pool: one rotation, admission, health and retry
//! policy for every transport in the workspace.
//!
//! The mirrors read from several endpoints of the same logical source (reth,
//! the HyperEVM RPC, the venue's REST/WS API, the beacon API). The pool
//! answers four questions in one place, so the JSON-RPC client, the REST
//! client, the websocket lane and the beacon client cannot drift apart:
//!
//! 1. **Which endpoint next?** Each round starts at a random healthy endpoint
//!    and visits every healthy endpoint once. The random start is a
//!    per-pool counter run through splitmix64, not a mutable RNG: concurrent
//!    callers get distinct starts without a lock.
//! 2. **What happens to a failed endpoint?** It is skipped for an
//!    exponentially growing cooldown (base 1 s, cap 60 s) and retried in a
//!    later round. A success lifts the cooldown and takes one failure off the
//!    count (a flapping endpoint's next fault resumes where its count stands);
//!    an answer to a request sent before the latest fault changes no health.
//!    A provider's own rate refusal (HTTP 429/503) also teaches a node with no
//!    stated rate a measured pace ([`EndpointPool::record_throttle`]): it is
//!    sent no faster than the provider showed it takes, not hammered.
//!    Faults are logged once per endpoint per minute, with the minute's
//!    counts ([`MinuteTally`]), never one line per fault.
//! 3. **What if every endpoint is cooling?** The pool refuses admission and
//!    reports the earliest retry. One jittered emergency probe per cooldown
//!    window is allowed, so an outage is never a permanent refusal *and* never
//!    a retry amplifier: a round of six cooling endpoints does not become
//!    twenty-four requests.
//! 4. **What does one attempt look like?** [`EndpointPool::execute`] owns the
//!    whole loop — admission, attempt budget, backoff, health recording and
//!    failover. A transport implements [`Attempt`] (one request against one
//!    endpoint) and never re-implements rotation or sleep.
//!
//! **It is the multiplexer.** One pool holds the configured set of nodes
//! of one chain or venue, each with its typed capabilities
//! ([`EndpointSpec`]: the roles it serves, its [`StateDepth`], its
//! `max_log_range`, its `batch_max` and its `rate_per_minute`), and routes
//! every request only on them: a node is admitted for a request when it
//! serves the request's roles and its state read ([`StateRead`]: an archive
//! read never reaches a latest-only node) and has budget left in its rate
//! window. Among the admitted, the **fastest measured node is tried first**
//! (the owner's R153, 2026-12-21, which replaces the unrated-first rule of
//! 2ed38a4): each node's answers keep an EWMA of its latency, a node not yet
//! measured is tried first once (its probe), and equal speeds keep the old
//! order (unrated first, then the rated with most of their minute left). A
//! rated node is still never sent more than its own row allows: a spent one
//! is not admitted, whatever its speed. Measured 2026-12-21 on HyperEVM: the
//! unrated hyperlend archive answered in 485 ms (p50) against sentio's 230
//! and dRPC's 247, and anvil-v mines nothing while it serves a cold fork
//! read, so every cold read on the slowest archive stalled the chain twice
//! as long. A need no node declares is refused at start
//! ([`EndpointPool::require`]), never discovered at runtime.
//!
//! The pool is transport-free: it validates URL schemes and owns health, not
//! HTTP. `diorama_anvil::Rpc`, the venue's REST/WS clients and the beacon
//! client all consume the same executor, so "both mirrors use the same logic"
//! is a type-level fact rather than a convention.
use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

/// The two wire schemes a pool may serve. JSON-RPC and REST pools are HTTP;
/// the venue's market feed is WS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    Http,
    Ws,
}

impl Scheme {
    /// Whether `url` carries this scheme. The check is deliberately a prefix
    /// test on the two accepted spellings, matching the config boundary; a
    /// URL with no host is caught by the transport's own error.
    fn accepts(self, url: &str) -> bool {
        match self {
            Scheme::Http => url.starts_with("http://") || url.starts_with("https://"),
            Scheme::Ws => url.starts_with("ws://") || url.starts_with("wss://"),
        }
    }

    /// The scheme's name for diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Scheme::Http => "http",
            Scheme::Ws => "ws",
        }
    }
}

/// The pool's policy. `rounds` is the number of full rotations one logical
/// call may make; `max_attempts` is the hard per-call budget (a pool with many
/// endpoints must not multiply the rounds into a request storm). The cooldown
/// is the delay before a failed endpoint is eligible again; the emergency
/// probe is the one jittered attempt allowed while every endpoint is cooling.
///
/// The fields are milliseconds and plain integers so the same shape is a TOML
/// table (`[endpoint_defaults]`) and a runtime value without a second unit
/// convention.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PoolPolicy {
    pub rounds: u32,
    pub max_attempts: u32,
    pub cooldown_base_ms: u64,
    pub cooldown_max_ms: u64,
    pub jitter_ms: u64,
    /// Allow one probe per cooldown window while every endpoint is cooling.
    pub emergency_probe: bool,
    /// The minimum spacing between emergency probes.
    pub emergency_probe_ms: u64,
}

impl Default for PoolPolicy {
    fn default() -> Self {
        Self {
            rounds: 4,
            max_attempts: 12,
            cooldown_base_ms: 1_000,
            cooldown_max_ms: 60_000,
            jitter_ms: 250,
            emergency_probe: true,
            emergency_probe_ms: 1_000,
        }
    }
}

impl PoolPolicy {
    pub fn cooldown_base(&self) -> Duration {
        Duration::from_millis(self.cooldown_base_ms)
    }

    pub fn cooldown_max(&self) -> Duration {
        Duration::from_millis(self.cooldown_max_ms)
    }

    pub fn jitter(&self) -> Duration {
        Duration::from_millis(self.jitter_ms)
    }

    /// The per-call budget, never zero: a policy that cannot make one attempt
    /// is a config error, and a silent zero would look like an outage.
    pub fn attempts_budget(&self) -> u32 {
        self.max_attempts.max(1)
    }
}

/// A node's rate window: `rate_per_minute` counts the calls of the last minute,
/// a batch body as the calls it carries (a provider's published "requests" is a
/// JSON-RPC call; five twenty-call bodies are a hundred of them, not five).
const RATE_WINDOW_MS: u64 = 60_000;

/// The even spacing between the calls of an endpoint that states a per-second
/// limit: ceiling of `1_000 / rate_per_second` ms, never zero (25 a second is
/// one slot every 40 ms). An endpoint whose provider publishes only a minute
/// budget keeps the rolling-minute count and no synthetic per-second spacing.
/// The longest a request waits for a rated node's next paced slot rather than
/// take a node with less of its minute left: one second, a per-second limit's
/// whole period. A node whose slot is further off counts as spent.
const PACE_WAIT_MS: u64 = 1_000;

fn second_gap_ms(rate_per_second: u64) -> u64 {
    let rate = rate_per_second.max(1);
    1_000u64.saturating_add(rate - 1).checked_div(rate).unwrap_or(1_000).max(1)
}

/// The slowest pace a node with no stated rate is ever taught by its
/// provider's refusals: one call a second, the base cooldown's step. A
/// provider that refuses even that is cooled by its growing cooldown.
const LEARNED_FLOOR_PER_MINUTE: u32 = 60;

/// The even spacing of a learned pace: `60_000 / per_minute` ms, rounded up.
fn learned_gap_ms(per_minute: u32) -> u64 {
    RATE_WINDOW_MS.div_ceil(u64::from(per_minute.max(1)))
}

/// The client-side `eth_getLogs` range cap when an endpoint does not declare
/// one. It is the public HyperEVM RPC's measured free-plan cap (a larger range
/// is refused or stalls the provider); a deployment whose endpoint allows
/// more can raise it per group, and the public HyperEVM source pins 900.
pub const DEFAULT_MAX_LOG_RANGE_BLOCKS: u64 = 10_000;

/// How deep a node serves state, its one routing fact for state reads
/// (`eth_call`, `eth_getBalance`, `eth_getStorageAt`, `eth_getCode`,
/// `eth_getTransactionCount`, `eth_getProof` at a block).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StateDepth {
    /// State at the latest block only (Hyperliquid's own HyperEVM RPC:
    /// "only the latest block is supported").
    Latest,
    /// State at every block from this one on (a pruned node).
    ArchiveFrom(u64),
    /// State at every block (the mirror's own anvils).
    #[default]
    Archive,
}

/// What state a request reads, as the multiplexer routes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StateRead {
    /// Not a state read (a block, a receipt, logs, the head).
    #[default]
    None,
    /// State at `latest`.
    Latest,
    /// State at this block number: an archive read.
    At(u64),
    /// State at a block named by its hash: an archive read of unknown depth.
    ByHash,
}

impl StateRead {
    /// The more demanding of two reads (a body lands on one node, which must
    /// serve every read in it). Pure.
    #[must_use]
    pub fn and(self, other: StateRead) -> StateRead {
        use StateRead::{At, ByHash, Latest, None};
        match (self, other) {
            (ByHash, _) | (_, ByHash) => ByHash,
            (At(a), At(b)) => At(a.min(b)),
            (At(n), _) | (_, At(n)) => At(n),
            (Latest, _) | (_, Latest) => Latest,
            (None, None) => None,
        }
    }
}

impl StateDepth {
    /// Whether a node of this depth serves `read`. Pure.
    #[must_use]
    pub fn serves(self, read: StateRead) -> bool {
        match (self, read) {
            (_, StateRead::None | StateRead::Latest) | (StateDepth::Archive, _) => true,
            (StateDepth::Latest, StateRead::At(_) | StateRead::ByHash) => false,
            (StateDepth::ArchiveFrom(from), StateRead::At(block)) => block >= from,
            // A hash names no number; a pruned archive may not reach it.
            (StateDepth::ArchiveFrom(_), StateRead::ByHash) => false,
        }
    }
}

/// One endpoint: its URL plus the attributes that make a pool more than a
/// blind URL list. `roles` empty means "serves every role"; a required role is
/// an intersection, so an archive-only endpoint is never selected for a
/// `latest`-only read unless it also carries that role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointSpec {
    pub url: String,
    #[serde(default)]
    pub roles: BTreeSet<String>,
    /// The chain id the endpoint must answer. `None` means "not asserted";
    /// a source pool sets it so a wrong-chain provider is a boot fault, not a
    /// silent correctness fault.
    #[serde(default)]
    pub chain_id: Option<u64>,
    /// Relative preference in admission. A healthy endpoint's chance of being
    /// visited first is proportional to its weight; every healthy endpoint is
    /// still visited once per round, so weight orders failover, it does not
    /// hide a backup.
    #[serde(default = "one")]
    pub weight: u32,
    /// The widest block range this endpoint accepts in one `eth_getLogs`
    /// call. The client splits wider scans and refuses an over-cap raw call
    /// locally; `None` is not allowed so a hand-built pool cannot omit the
    /// bound.
    #[serde(default = "default_max_log_range")]
    pub max_log_range: u64,
    /// How deep the node serves state.
    #[serde(default)]
    pub state: StateDepth,
    /// The most calls one body may carry. `1`: one call per body, never a
    /// batch array (a provider that publishes no batch cap).
    #[serde(default = "one")]
    pub batch_max: u32,
    /// The requests the node takes a minute (`None`: no stated limit).
    #[serde(default)]
    pub rate_per_minute: Option<u32>,
    /// The requests the node takes a second where its provider publishes one:
    /// calls are evenly spaced at this rate inside the endpoint's rate window.
    #[serde(default)]
    pub rate_per_second: Option<u32>,
}

const fn one() -> u32 {
    1
}

const fn default_max_log_range() -> u64 {
    DEFAULT_MAX_LOG_RANGE_BLOCKS
}

impl EndpointSpec {
    /// A URL with no attributes (the one-URL form).
    pub fn url(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            roles: BTreeSet::new(),
            chain_id: None,
            weight: 1,
            max_log_range: DEFAULT_MAX_LOG_RANGE_BLOCKS,
            state: StateDepth::Archive,
            // A URL built in code is one of the mirror's own nodes (an
            // anvil, measured to answer 500-item bodies); an upstream node's
            // cap is its configured row.
            batch_max: u32::try_from(crate::ANVIL_BATCH_MAX_ITEMS).unwrap_or(u32::MAX),
            rate_per_minute: None,
            rate_per_second: None,
        }
    }

    fn serves(&self, required: &[&str]) -> bool {
        // An empty `roles` means "no declared restrictions": the endpoint is
        // admitted for every unqualified call, but never claims a capability
        // it did not declare: a `historical`/`traces`/`market_ws` requirement
        // is opt-in.
        required.iter().all(|role| self.roles.contains(*role))
    }
}

/// One endpoint's health, kept in atomics so the hot path has no lock.
#[derive(Debug)]
struct Health {
    down_until_ms: AtomicU64,
    failures: AtomicU32,
    attempts: AtomicU64,
    /// The calls the bodies sent to it carried (a JSON-RPC batch array's
    /// items; one for a single call or a REST read).
    items: AtomicU64,
    faults: AtomicU64,
    last_ok_ms: AtomicU64,
    /// When the latest fault was recorded (ms): an answer to a request sent
    /// before it is no evidence about the endpoint since.
    last_fault_ms: AtomicU64,
    /// The faults that were the provider's own rate refusal.
    throttles: AtomicU64,
    /// The calls a minute a node with no stated rate was measured to take
    /// before its provider refused (0: never refused), spaced evenly through
    /// `next_at_ms`.
    learned_per_minute: AtomicU32,
    /// When the learned pace was last cut, and last raised (ms).
    last_cut_ms: AtomicU64,
    last_raise_ms: AtomicU64,
    /// The bodies (sent ms, calls) of the last minute of a node with no
    /// stated rate: the measure a refusal cuts its pace from.
    bodies: std::sync::Mutex<VecDeque<(u64, u64)>>,
    /// This minute's counts, written out once the minute has passed.
    minute: std::sync::Mutex<MinuteTally>,
    /// The EWMA (weight 1/8) of the node's answer latency, plus one ms so a
    /// measured 0 ms differs from 0, "not measured yet".
    latency_ewma: AtomicU64,
    /// Declared roles this endpoint has been measured **not** to serve, as a
    /// bitmask over its own `EndpointSpec::roles` (the set's iteration order
    /// is its `Ord` order, so bit `n` is stable for the process). A
    /// capability claim is a nominal fact; an endpoint that answers `-32601`
    /// for the method it gated has retired that claim for this process.
    retired: AtomicU64,
    /// When the bodies of the last minute were sent (ms), for the node's
    /// `rate_per_minute`.
    sent: std::sync::Mutex<VecDeque<u64>>,
    /// The earliest instant (ms) the next body may be sent under the node's
    /// stated rate, spaced evenly across the minute so a published per-second
    /// limit is never met with a burst. Guarded by `sent`'s lock for atomic
    /// admission and reservation.
    next_at_ms: AtomicU64,
}

impl Health {
    fn new() -> Self {
        Self {
            down_until_ms: AtomicU64::new(0),
            failures: AtomicU32::new(0),
            attempts: AtomicU64::new(0),
            items: AtomicU64::new(0),
            faults: AtomicU64::new(0),
            last_ok_ms: AtomicU64::new(0),
            last_fault_ms: AtomicU64::new(0),
            throttles: AtomicU64::new(0),
            learned_per_minute: AtomicU32::new(0),
            last_cut_ms: AtomicU64::new(0),
            last_raise_ms: AtomicU64::new(0),
            bodies: std::sync::Mutex::new(VecDeque::new()),
            minute: std::sync::Mutex::new(MinuteTally::default()),
            latency_ewma: AtomicU64::new(0),
            retired: AtomicU64::new(0),
            sent: std::sync::Mutex::new(VecDeque::new()),
            next_at_ms: AtomicU64::new(0),
        }
    }
}

/// One endpoint's counts for one wall-clock minute: the one log line the
/// pool writes about an endpoint's faults (a fault per line flooded the
/// HyperEVM engine's log with 1,574 DEBUG lines in 40 minutes, 2026-12-21).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MinuteTally {
    /// The minute's start (ms, a multiple of 60,000).
    pub minute_ms: u64,
    /// Bodies sent, answers recorded, faults, and the faults that were the
    /// provider's own rate refusal.
    pub sent: u64,
    pub served: u64,
    pub faults: u64,
    pub throttles: u64,
}

impl MinuteTally {
    fn is_empty(&self) -> bool {
        self.sent == 0 && self.served == 0 && self.faults == 0
    }

    /// The line's level: WARN when the endpoint failed and served nothing in
    /// the minute (a member down), INFO when it failed some and served others
    /// (a flapping member the pool routed around), DEBUG when clean.
    #[must_use]
    pub fn level(&self) -> tracing::Level {
        match (self.faults, self.served) {
            (0, _) => tracing::Level::DEBUG,
            (_, 0) => tracing::Level::WARN,
            _ => tracing::Level::INFO,
        }
    }
}

/// A read-only health snapshot for `/status`, logs and tests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EndpointSnapshot {
    pub index: usize,
    pub url: String,
    pub chain_id: Option<u64>,
    pub roles: Vec<String>,
    /// Declared roles retired at runtime because the endpoint refused the
    /// method they gate (see [`EndpointPool::retire_capability`]).
    pub retired_roles: Vec<String>,
    pub weight: u32,
    pub max_log_range: u64,
    pub down_until_ms: u64,
    pub failures: u32,
    /// The bodies sent to the endpoint (one request each).
    pub attempts: u64,
    /// The calls those bodies carried.
    pub items: u64,
    pub faults: u64,
    pub last_ok_ms: u64,
    /// The faults that were the provider's own rate refusal (HTTP 429/503).
    pub throttles: u64,
    /// The calls a minute this process measured an unrated node to take
    /// before it refused for its own rate (`None`: never refused; a rated
    /// node keeps its row and never learns one).
    pub learned_per_minute: Option<u32>,
    /// The EWMA of the node's answer latency, ms (`None`: not measured yet).
    pub latency_ewma_ms: Option<u64>,
}

/// One call's admission decision. Healthy endpoints are returned in random
/// order; when none is healthy `indices` is empty, `degraded` is true and
/// `retry_after_ms` names the earliest cooldown expiry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admission {
    pub indices: Vec<usize>,
    pub degraded: bool,
    pub retry_after_ms: u64,
    /// None admitted only because every serving node's rate window is
    /// spent (none is cooling): the request waits for the window, a paced
    /// stream, rather than failing.
    pub rate_spent: bool,
}

/// One endpoint attempt's outcome: the transport's answer or its fault. The
/// executor records health; the transport never touches the pool's counters.
pub enum AttemptOutcome<T, E> {
    Served(T),
    Fault(E),
}

/// One logical call's mutable budget while its rounds run: the body's call weight, attempts spent, whether
/// a round sent anything, and the last endpoint fault.
struct Trial<F> {
    weight: u64,
    attempts: u32,
    sent: bool,
    last: Option<F>,
}

/// The endpoint that served a logical call, plus its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Served<T> {
    pub index: usize,
    pub value: T,
}

/// A logical call's exhaustion. `Cooling` carries the earliest retry; a
/// caller may sleep and retry, or surface it as a `Retry-After`.
#[derive(Debug)]
pub enum PoolError<E> {
    Exhausted { attempts: u32, last: Option<E> },
    Cooling { retry_after_ms: u64, cause: Wait },
}

/// Why no node can take a request yet: what the caller waits for. Neither
/// is "not served": that is a node's own `-32601`, or no node declaring the
/// need ([`crate::Error::Unserved`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    /// Every serving node is cooling after faults.
    Cooldown,
    /// Every serving node has spent its rate window (the requests it was
    /// sent in the last minute reached its stated rate).
    RateWindow,
}

impl fmt::Display for Wait {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Wait::Cooldown => "every endpoint is cooling; retry",
            Wait::RateWindow => "every node serving it has spent its rate window; next free",
        })
    }
}

impl<E: fmt::Display> fmt::Display for PoolError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PoolError::Exhausted { attempts, last } => match last {
                Some(last) => write!(f, "{attempts} endpoint attempt(s) failed; last: {last}"),
                None => write!(f, "{attempts} endpoint attempt(s) failed"),
            },
            PoolError::Cooling {
                retry_after_ms,
                cause,
            } => write!(f, "{cause} in {retry_after_ms} ms"),
        }
    }
}

impl<E: fmt::Debug + fmt::Display> std::error::Error for PoolError<E> {}

/// One request against one endpoint. The executor supplies the index (and
/// therefore the URL); the transport supplies the request and classifies its
/// own answer. This is the only trait a lane implements — rotation, admission,
/// cooldown, attempt budgets and sleep live in [`EndpointPool::execute`].
#[allow(async_fn_in_trait)]
pub trait Attempt {
    type Output;
    type Fault;

    /// How many provider calls one body carries for the endpoint's minute: one for a REST read or a
    /// single JSON-RPC call, the call count for a batch body. Rate admission reserves all of them
    /// atomically before the request is sent.
    fn calls(&self) -> u64 {
        1
    }

    async fn attempt(&self, index: usize) -> AttemptOutcome<Self::Output, Self::Fault>;

    /// Whether `fault` was the provider's own rate refusal (HTTP 429 or 503),
    /// and the wait it stated: the pool then learns the node's pace rather
    /// than only cooling it. `None` (the default): an ordinary fault.
    fn throttle(&self, _fault: &Self::Fault) -> Option<Throttle> {
        None
    }
}

/// A provider's refusal for its own rate: HTTP 429 or 503, and the wait its
/// `Retry-After` stated, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Throttle {
    pub retry_after_ms: Option<u64>,
}

/// Whether an HTTP status is a provider's refusal for its own rate or load:
/// 429 (Too Many Requests) or 503 (Service Unavailable).
#[must_use]
pub const fn is_rate_refusal(status: u16) -> bool {
    status == 429 || status == 503
}

/// A `Retry-After` value in ms: its delta-seconds form. An HTTP-date (or
/// anything else) states no wait this process can trust on its own clock.
#[must_use]
pub fn retry_after_ms(value: Option<&str>) -> Option<u64> {
    value?.trim().parse::<u64>().ok().map(|seconds| seconds.saturating_mul(1_000))
}

/// A validated set of endpoints plus their health. Cloning shares the
/// endpoint list and health cells (the pool is one logical object); the
/// rotation counter continues from the parent's value.
#[derive(Debug)]
pub struct EndpointPool {
    endpoints: Arc<[EndpointSpec]>,
    health: Arc<[Health]>,
    policy: PoolPolicy,
    start: AtomicU64,
    /// Per-process entropy: two pods with the same endpoint list must not
    /// retry in lockstep.
    seed: u64,
    /// The next time an emergency probe may be made (wall ms).
    emergency_at: Arc<AtomicU64>,
}

impl Clone for EndpointPool {
    fn clone(&self) -> Self {
        Self {
            endpoints: Arc::clone(&self.endpoints),
            health: Arc::clone(&self.health),
            policy: self.policy,
            start: AtomicU64::new(self.start.load(Ordering::Relaxed)),
            seed: self.seed,
            emergency_at: Arc::clone(&self.emergency_at),
        }
    }
}

impl EndpointPool {
    /// Build a pool over `urls`. Empty entries are dropped, duplicates are
    /// removed in first-seen order, and every entry must carry `scheme`.
    /// `primary()` is the first surviving entry.
    pub fn new(urls: &[String], scheme: Scheme, policy: PoolPolicy) -> Result<Self> {
        let specs: Vec<EndpointSpec> = urls.iter().map(EndpointSpec::url).collect();
        Self::from_specs(specs, scheme, policy)
    }

    /// Build a pool over attributed endpoints. The config layer turns
    /// `[endpoints.<name>]` into these; the URL-only constructor remains for
    /// the one-URL call sites.
    pub fn from_specs(
        specs: impl IntoIterator<Item = EndpointSpec>,
        scheme: Scheme,
        policy: PoolPolicy,
    ) -> Result<Self> {
        let mut endpoints: Vec<EndpointSpec> = Vec::new();
        for mut spec in specs {
            spec.url = spec.url.trim().trim_end_matches('/').to_string();
            if spec.url.is_empty() {
                continue;
            }
            if !scheme.accepts(&spec.url) {
                return Err(Error::InvalidEndpoint {
                    endpoint: spec.url.into(),
                });
            }
            if spec.weight == 0 {
                return Err(Error::InvalidEndpointAttribute {
                    endpoint: spec.url.into(),
                    detail: "weight must be >= 1".into(),
                });
            }
            if spec.max_log_range == 0 {
                return Err(Error::InvalidEndpointAttribute {
                    endpoint: spec.url.into(),
                    detail: "max_log_range must be > 0".into(),
                });
            }
            match endpoints.iter().find(|known| known.url == spec.url) {
                None => endpoints.push(spec),
                Some(known) if same_attributes(known, &spec) => {}
                Some(_) => {
                    return Err(Error::ConflictingEndpointAttributes {
                        endpoint: spec.url.into(),
                        detail: "the same URL is declared with different roles/chain_id/weight/max_log_range"
                            .into(),
                    });
                }
            }
        }
        if endpoints.is_empty() {
            return Err(Error::Unserved {
                what: "the client".to_string(),
                detail: "it names no RPC endpoint".to_string(),
            });
        }
        let health: Vec<Health> = endpoints.iter().map(|_| Health::new()).collect();
        Ok(Self {
            endpoints: endpoints.into(),
            health: health.into(),
            policy,
            start: AtomicU64::new(0),
            seed: process_seed(),
            emergency_at: Arc::new(AtomicU64::new(0)),
        })
    }

    /// A single-endpoint HTTP pool (the write client and a one-URL source).
    pub fn one(url: &str) -> Result<Self> {
        Self::new(&[url.to_string()], Scheme::Http, PoolPolicy::default())
    }

    /// The declared primary endpoint (the first one).
    pub fn primary(&self) -> &str {
        self.endpoints[0].url.as_str()
    }

    /// The primary endpoint's declared capabilities (roles): the lanes that
    /// build on this pool require them at admission, so a member that did
    /// not claim the plane is routed around rather than asked.
    pub fn primary_roles(&self) -> Vec<String> {
        self.endpoints[0].roles.iter().cloned().collect()
    }

    /// Every endpoint, in declaration order.
    pub fn urls(&self) -> Vec<&str> {
        self.endpoints
            .iter()
            .map(|spec| spec.url.as_str())
            .collect()
    }

    /// Every endpoint's full attributes, in declaration order.
    pub fn specs(&self) -> &[EndpointSpec] {
        &self.endpoints
    }

    /// One endpoint by index.
    pub fn url(&self, index: usize) -> &str {
        &self.endpoints[index].url
    }

    /// One endpoint's declared chain id.
    pub fn chain_id(&self, index: usize) -> Option<u64> {
        self.endpoints[index].chain_id
    }

    /// Refuse a pool whose *declared* chain identity disagrees with the chain
    /// the caller is about to serve. This is the cheap half of the boot
    /// assert (no request); [`crate::Rpc::verify_chain`] follows it with the
    /// live `eth_chainId` check on every endpoint.
    pub fn verify_declared_chain(&self, expected: u64) -> Result<()> {
        for (index, spec) in self.endpoints.iter().enumerate() {
            if let Some(declared) = spec.chain_id {
                if declared != expected {
                    return Err(Error::WrongChain {
                        endpoint: self.url(index).into(),
                        got: declared,
                        want: expected,
                    });
                }
            }
        }
        Ok(())
    }

    /// The narrowest declared `eth_getLogs` range in the pool. A pooled call
    /// may land on any endpoint, so splitting by the minimum is the only
    /// bound that holds whichever endpoint serves each chunk.
    pub fn log_range_cap(&self) -> u64 {
        self.endpoints
            .iter()
            .map(|spec| spec.max_log_range)
            .min()
            .unwrap_or(1)
            .max(1)
    }

    /// How many endpoints serve `roles` now (declared and not retired).
    pub fn claimants(&self, roles: &[&str]) -> usize {
        (0..self.endpoints.len())
            .filter(|index| self.serves(*index, roles))
            .count()
    }

    pub fn len(&self) -> usize {
        self.endpoints.len()
    }

    pub fn is_empty(&self) -> bool {
        self.endpoints.is_empty()
    }

    pub fn policy(&self) -> PoolPolicy {
        self.policy
    }

    /// The per-process jitter seed (exposed for tests and diagnostics).
    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// Whether endpoint `index` may serve a call requiring `required`: it
    /// declared the roles **and** has not retired them at runtime.
    fn serves(&self, index: usize, required: &[&str]) -> bool {
        let spec = &self.endpoints[index];
        if !spec.serves(required) {
            return false;
        }
        let retired = self.health[index].retired.load(Ordering::Relaxed);
        retired == 0
            || required.iter().all(|role| {
                spec.roles
                    .iter()
                    .position(|declared| declared == role)
                    // `spec.serves` already proved membership; the fallback
                    // keeps the check total if the two ever drift. A role set
                    // wider than the mask's 64 bits is never retireable and
                    // stays intact.
                    .is_none_or(|bit| role_bit(bit).is_none_or(|flag| retired & flag == 0))
            })
    }

    /// Retire one **declared** role of the endpoint at `url` for the process
    /// lifetime, because the endpoint answered `-32601` for the method that
    /// role gates.
    ///
    /// A capability claim is only as good as the last answer: the live
    /// HyperEVM pool's official endpoint serves `eth_getSystemTxsByBlockNumber`
    /// on a cold probe and intermittently answers `-32601` under load
    /// (measured 2026-11-15: 65 of 96 follow passes failed on it). The audit
    /// measured the disagreement but only warned, so the pool kept rotating
    /// the gated method onto the liar. Retirement is fail-safe: the endpoint
    /// stays in the pool for every unqualified call, and only the gated
    /// method moves to a member that answers it.
    ///
    /// The last endpoint that still serves a role is never retired: every
    /// provider lags its own system-tx index for the newest block now and
    /// then, and retiring each in turn on such a refusal would leave the
    /// gated method no endpoint at all for the rest of the process (the
    /// caller fails over to another claimant, or retries the pass).
    ///
    /// `true` means this call made the transition (the caller logs once).
    pub fn retire_capability(&self, url: &str, role: &str) -> bool {
        if self.claimants(&[role]) <= 1 {
            return false;
        }
        let Some((index, spec)) = self
            .endpoints
            .iter()
            .enumerate()
            .find(|(_, spec)| spec.url == url)
        else {
            return false;
        };
        let Some(bit) = spec.roles.iter().position(|declared| declared == role) else {
            return false;
        };
        let Some(mask) = role_bit(bit) else {
            // More than 64 declared roles on one endpoint: the claim is not
            // representable, so it is left intact rather than retired by a
            // colliding bit.
            return false;
        };
        self.health[index].retired.fetch_or(mask, Ordering::Relaxed) & mask == 0
    }

    /// [`Self::retire_capability`] for a method's whole requirement set.
    /// Returns the roles this call retired (empty on a repeat).
    pub fn retire_capabilities(&self, url: &str, roles: &[&str]) -> Vec<String> {
        roles
            .iter()
            .filter(|role| self.retire_capability(url, role))
            .map(|role| (*role).to_string())
            .collect()
    }

    /// Admission for one round: healthy endpoints that serve `roles`, in
    /// random order. Cooling endpoints are omitted; if none is healthy the
    /// caller gets the earliest retry instead of the whole cooling set.
    pub fn admit(&self, now_ms: u64, roles: &[&str]) -> Admission {
        self.admit_for(now_ms, roles, StateRead::None)
    }

    /// The nodes to try for a request of `roles` reading `read`, in the
    /// multiplexer's order (the module docs): serving, healthy and with
    /// budget, the fastest measured first (an unmeasured node first, for its
    /// probe; equal speeds: the unrated in weighted order, then the rated
    /// with most of their minute left). A rated node only waiting for its
    /// next paced slot (at most [`PACE_WAIT_MS`] off) keeps its place: when
    /// it ranks first, the request waits for that slot. None admitted: the
    /// earliest instant a cooldown or a rate window frees one.
    pub fn admit_for(&self, now_ms: u64, roles: &[&str], read: StateRead) -> Admission {
        self.admit_for_weighted(now_ms, roles, read, 1)
    }

    /// [`Self::admit_for`] for a body carrying `items` provider calls: only endpoints with room for every item
    /// are admitted, and the wait names when enough of the rolling minute has expired.
    pub fn admit_for_weighted(&self, now_ms: u64, roles: &[&str], read: StateRead, items: u64) -> Admission {
        let body_calls = items.max(1);
        let mut indices: Vec<usize> = (0..self.endpoints.len())
            .filter(|index| self.serves_need(*index, roles, read))
            .collect();
        weighted_order(
            &mut indices,
            &self.endpoints,
            splitmix64(self.start.fetch_add(1, Ordering::Relaxed) ^ self.seed),
        );
        // (index, tier: 0 unrated / 1 rated, minute share left, the instant
        // its next paced slot opens).
        let mut ranked: Vec<(usize, u8, u64, u64)> = Vec::with_capacity(indices.len());
        let mut cooling = Vec::with_capacity(indices.len());
        let mut spent_until = u64::MAX;
        for index in indices {
            if self.health[index].down_until_ms.load(Ordering::Relaxed) > now_ms {
                cooling.push(index);
                continue;
            }
            // A node with no stated rate, taught a pace by its provider's
            // refusal, keeps its place in the unrated tier but waits for its
            // slot; meanwhile the rated nodes serve, each within its row.
            if let Some(wait) = self.learned_wait(index, now_ms) {
                spent_until = spent_until.min(now_ms.saturating_add(wait));
                continue;
            }
            match self.budget_weighted(index, now_ms, body_calls) {
                (None, _) => ranked.push((index, 0, u64::MAX, now_ms)),
                (Some(left), free_at) if u64::from(left) < body_calls || free_at > now_ms.saturating_add(PACE_WAIT_MS) => {
                    spent_until = spent_until.min(free_at);
                }
                (Some(left), free_at) => ranked.push((index, 1, self.minute_share(index, left), free_at)),
            }
        }
        // Stable over the weighted random order: equal keys keep it.
        ranked.sort_by_key(|&(index, tier, share, _)| (self.speed_rank(index), tier, std::cmp::Reverse(share)));
        // The rated node with most of its minute left is the one to spend,
        // even when its next paced slot is a moment away: the request waits
        // for that slot rather than spend a scarcer node's minute (measured
        // 2026-12-17 on HyperEVM: the official node, the only one serving
        // system transactions, at its 100 calls a minute for 42 h while the
        // archive, paced at one call per 40 ms, used 31 of its 1,500; every
        // read sent inside the archive's slot gap went to the official node,
        // and the follow's system-transaction bodies waited a minute for room).
        if let Some(&(_, _, _, ready_at)) = ranked.first().filter(|(_, _, _, ready_at)| *ready_at > now_ms) {
            return Admission { indices: Vec::new(), degraded: false, retry_after_ms: ready_at - now_ms, rate_spent: true };
        }
        let healthy: Vec<usize> = ranked
            .into_iter()
            .filter(|(_, _, _, ready_at)| *ready_at <= now_ms)
            .map(|(index, _, _, _)| index)
            .collect();
        self.admission(now_ms, healthy, &cooling, spent_until)
    }

    /// The share of its minute a rated node has `left`, in millionths (left /
    /// rate, compared exactly): the most of its minute left is spent first.
    fn minute_share(&self, index: usize, left: u32) -> u64 {
        let rate = match (self.endpoints[index].rate_per_minute, self.endpoints[index].rate_per_second) {
            (Some(minute), _) => u64::from(minute.max(1)),
            (None, Some(second)) => u64::from(second.max(1)) * 60,
            (None, None) => 1,
        };
        u64::from(left) * 1_000_000 / rate
    }

    /// The admission result once every endpoint's health, depth and budget are classified: the ordered healthy
    /// set, or the earliest instant a cooldown or a rate window frees one.
    fn admission(&self, now_ms: u64, healthy: Vec<usize>, cooling: &[usize], spent_until: u64) -> Admission {
        if !healthy.is_empty() {
            return Admission {
                indices: healthy,
                degraded: false,
                retry_after_ms: 0,
                rate_spent: false,
            };
        }
        let cooled = self.retry_after_ms(now_ms, cooling);
        let spent = if spent_until == u64::MAX {
            0
        } else {
            spent_until.saturating_sub(now_ms).max(1)
        };
        let retry_after_ms = match (cooled, spent) {
            (0, pause) | (pause, 0) => pause,
            (a, b) => a.min(b),
        };
        Admission {
            indices: Vec::new(),
            degraded: true,
            retry_after_ms,
            rate_spent: cooling.is_empty() && spent_until != u64::MAX,
        }
    }

    /// The one jittered probe allowed while every endpoint is cooling. It is
    /// rate-limited per pool (not per caller), so an outage cannot be turned
    /// into a request storm by concurrency. `None` means "wait".
    pub fn emergency_probe(&self, now_ms: u64, roles: &[&str]) -> Option<usize> {
        self.emergency_probe_for(now_ms, roles, StateRead::None)
    }

    /// [`Self::emergency_probe`] for a request reading `read`: only a node
    /// that serves it, and never one whose rate window is spent.
    pub fn emergency_probe_for(
        &self,
        now_ms: u64,
        roles: &[&str],
        read: StateRead,
    ) -> Option<usize> {
        if !self.policy.emergency_probe {
            return None;
        }
        let next = self.emergency_at.load(Ordering::Relaxed);
        if now_ms < next {
            return None;
        }
        let mut candidates: Vec<usize> = (0..self.endpoints.len())
            .filter(|index| self.serves_need(*index, roles, read))
            .filter(|index| self.budget(*index, now_ms).0 != Some(0))
            .collect();
        if candidates.is_empty() {
            return None;
        }
        // The endpoint closest to its cooldown expiry is the least bad probe.
        // The old code sorted and then ignored the order by picking randomly;
        // now the earliest cohort is the candidate set, and weight (with the
        // pool's seeded entropy) only breaks ties inside it.
        let earliest = candidates
            .iter()
            .map(|index| self.health[*index].down_until_ms.load(Ordering::Relaxed))
            .min()
            .unwrap_or(0);
        candidates
            .retain(|index| self.health[*index].down_until_ms.load(Ordering::Relaxed) == earliest);
        weighted_order(
            &mut candidates,
            &self.endpoints,
            splitmix64(self.seed ^ now_ms),
        );
        let pick = candidates[0];
        let spacing = self
            .policy
            .emergency_probe_ms
            .max(self.policy.cooldown_base_ms)
            .max(1);
        let target = now_ms
            .saturating_add(spacing)
            .saturating_add(self.jitter(now_ms, pick));
        // Only one concurrent caller may take the probe: a check-then-store would let every waiter probe.
        self.emergency_at
            .compare_exchange(next, target, Ordering::Relaxed, Ordering::Relaxed)
            .ok()
            .map(|_| pick)
    }

    /// The earliest cooldown expiry among `cooling`, in ms from `now`.
    fn retry_after_ms(&self, now_ms: u64, cooling: &[usize]) -> u64 {
        cooling
            .iter()
            .map(|index| self.health[*index].down_until_ms.load(Ordering::Relaxed))
            .min()
            .map(|until| until.saturating_sub(now_ms))
            .unwrap_or(0)
    }

    /// The next wall-clock ms at which any endpoint serving `roles` is
    /// healthy again (0 when one is healthy now).
    pub fn next_ready_ms(&self, now_ms: u64, roles: &[&str]) -> u64 {
        self.next_ready(now_ms, roles).0
    }

    /// The earliest instant a node serving `roles` can take a request, and
    /// what it waits for: its cooldown or its rate window. `now_ms` when one
    /// can now, or when none serves (nothing to wait for).
    pub fn next_ready(&self, now_ms: u64, roles: &[&str]) -> (u64, Wait) {
        let mut next = (u64::MAX, Wait::Cooldown);
        for index in 0..self.endpoints.len() {
            if !self.serves(index, roles) {
                continue;
            }
            let down = self.health[index].down_until_ms.load(Ordering::Relaxed);
            let ready = if down > now_ms {
                (down, Wait::Cooldown)
            } else if let Some(wait) = self.spent_for(index, now_ms) {
                (now_ms.saturating_add(wait.max(1)), Wait::RateWindow)
            } else {
                return (now_ms, Wait::Cooldown);
            };
            if ready.0 < next.0 {
                next = ready;
            }
        }
        if next.0 == u64::MAX {
            (now_ms, Wait::Cooldown)
        } else {
            next
        }
    }

    /// Atomically reserve `items` calls of `index`'s rolling minute before a request is sent, and where the
    /// endpoint declares `rate_per_second` reserve the evenly spaced per-second slots for the body as well.
    /// Returns false, changing no counter or timestamp, when the endpoint lacks room for all items or its
    /// next slot is still in the future.
    pub fn reserve_attempt(&self, index: usize, items: u64, now_ms: u64) -> bool {
        let items = items.max(1);
        let minute = self.endpoints[index].rate_per_minute;
        let second = self.endpoints[index].rate_per_second;
        if minute.is_none() && second.is_none() {
            return self.reserve_unrated(index, items, now_ms);
        }
        let mut sent = self.health[index]
            .sent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(rate) = minute {
            let rate = u64::from(rate);
            while sent
                .front()
                .is_some_and(|at| now_ms.saturating_sub(*at) >= RATE_WINDOW_MS)
            {
                sent.pop_front();
            }
            if sent.len() as u64 + items > rate {
                return false;
            }
        }
        if let Some(rate_per_second) = second {
            let rate = u64::from(rate_per_second);
            if items > rate || now_ms < self.health[index].next_at_ms.load(Ordering::Relaxed) {
                return false;
            }
            let gap = second_gap_ms(rate);
            self.health[index]
                .next_at_ms
                .store(now_ms.saturating_add(gap.saturating_mul(items)), Ordering::Relaxed);
        }
        if minute.is_some() {
            for _ in 0..items {
                sent.push_back(now_ms);
            }
        }
        drop(sent);
        self.health[index].attempts.fetch_add(1, Ordering::Relaxed);
        self.health[index].items.fetch_add(items, Ordering::Relaxed);
        self.tally(index, now_ms, |minute| minute.sent += 1);
        true
    }

    /// [`Self::reserve_attempt`] for a node whose row states no rate: always
    /// admitted, unless its provider taught it a pace and its next slot is
    /// still ahead; its bodies are kept a minute, the measure a refusal cuts
    /// the pace from.
    fn reserve_unrated(&self, index: usize, items: u64, now_ms: u64) -> bool {
        let health = &self.health[index];
        let mut bodies = health.bodies.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while bodies.front().is_some_and(|(at, _)| now_ms.saturating_sub(*at) >= RATE_WINDOW_MS) {
            bodies.pop_front();
        }
        let learned = health.learned_per_minute.load(Ordering::Relaxed);
        if learned > 0 {
            if now_ms < health.next_at_ms.load(Ordering::Relaxed) {
                return false;
            }
            health
                .next_at_ms
                .store(now_ms.saturating_add(learned_gap_ms(learned).saturating_mul(items)), Ordering::Relaxed);
        }
        bodies.push_back((now_ms, items));
        drop(bodies);
        health.attempts.fetch_add(1, Ordering::Relaxed);
        health.items.fetch_add(items, Ordering::Relaxed);
        self.tally(index, now_ms, |minute| minute.sent += 1);
        true
    }

    /// The remaining budget of `index` and the earliest instant `items` calls fit in its rolling minute or
    /// paced per-second slots: `None` for an unrated node; `u64::MAX` when the rate is below `items` (never
    /// fits). Composes the rolling-minute allocation with the evenly-spaced next slot under the same lock.
    fn budget_weighted(&self, index: usize, now_ms: u64, items: u64) -> (Option<u32>, u64) {
        let minute = self.endpoints[index].rate_per_minute;
        let second = self.endpoints[index].rate_per_second;
        if minute.is_none() && second.is_none() {
            return (None, 0);
        }
        let mut sent = self.health[index]
            .sent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut left = u32::MAX;
        let mut window_free_at = now_ms;
        if let Some(rate) = minute {
            let rate = u64::from(rate);
            while sent
                .front()
                .is_some_and(|at| now_ms.saturating_sub(*at) >= RATE_WINDOW_MS)
            {
                sent.pop_front();
            }
            let used = sent.len() as u64;
            left = u32::try_from(rate.saturating_sub(used)).unwrap_or(u32::MAX);
            window_free_at = if items > rate {
                u64::MAX
            } else if used.saturating_add(items) <= rate {
                now_ms
            } else {
                let need = (used + items - rate) as usize;
                sent.get(need.saturating_sub(1))
                    .map_or(now_ms, |at| at.saturating_add(RATE_WINDOW_MS))
            };
        } else if let Some(rate) = second {
            let rate = u64::from(rate);
            left = u32::try_from(rate).unwrap_or(u32::MAX);
            window_free_at = if items > rate { u64::MAX } else { now_ms };
        }
        let next_at = if second.is_some() {
            self.health[index].next_at_ms.load(Ordering::Relaxed)
        } else {
            0
        };
        let second_cannot_fit = second.is_some_and(|rate| items > u64::from(rate));
        let free_at = if second_cannot_fit { u64::MAX } else { window_free_at.max(next_at) };
        (Some(left), free_at)
    }

    /// When `items` calls of `index`'s rate window are free, if not now: a wait in ms. `None` when they fit
    /// (or the endpoint is unrated).
    #[must_use]
    pub fn spent_for_items(&self, index: usize, now_ms: u64, items: u64) -> Option<u64> {
        if let Some(wait) = self.learned_wait(index, now_ms) {
            return Some(wait);
        }
        let (left, at) = self.budget_weighted(index, now_ms, items.max(1));
        left?;
        (at > now_ms).then(|| at.saturating_sub(now_ms).max(1))
    }

    /// The bodies `index` may still take in the minute ending at `now_ms`
    /// (`None`: no stated rate), and the earliest instant its rolling window or
    /// its evenly-spaced next slot admits another body.
    fn budget(&self, index: usize, now_ms: u64) -> (Option<u32>, u64) {
        let minute = self.endpoints[index].rate_per_minute;
        let second = self.endpoints[index].rate_per_second;
        if minute.is_none() && second.is_none() {
            return (None, 0);
        }
        let mut sent = self.health[index]
            .sent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut left = u32::MAX;
        let mut window_free_at = now_ms;
        if let Some(rate) = minute {
            while sent
                .front()
                .is_some_and(|at| now_ms.saturating_sub(*at) >= RATE_WINDOW_MS)
            {
                sent.pop_front();
            }
            let used = u32::try_from(sent.len()).unwrap_or(u32::MAX);
            left = rate.saturating_sub(used);
            if left == 0 {
                window_free_at = sent
                    .front()
                    .map_or(now_ms, |at| at.saturating_add(RATE_WINDOW_MS));
            }
        } else if let Some(rate) = second {
            left = rate;
        }
        let next_at = if second.is_some() {
            self.health[index].next_at_ms.load(Ordering::Relaxed)
        } else {
            0
        };
        (Some(left), window_free_at.max(next_at))
    }

    /// When `index`'s rate window or pacing slot frees a body, if it is spent
    /// now (`None`: it has budget and a slot, or no stated rate): a wait in ms.
    #[must_use]
    pub fn spent_for(&self, index: usize, now_ms: u64) -> Option<u64> {
        if let Some(wait) = self.learned_wait(index, now_ms) {
            return Some(wait);
        }
        match self.budget(index, now_ms) {
            (Some(_), free_at) if free_at > now_ms => Some(free_at.saturating_sub(now_ms).max(1)),
            _ => None,
        }
    }

    /// Whether `index`'s row states no rate (the owner's exception).
    fn unrated(&self, index: usize) -> bool {
        self.endpoints[index].rate_per_minute.is_none() && self.endpoints[index].rate_per_second.is_none()
    }

    /// The wait for the next slot of a node with no stated rate whose
    /// provider taught it a pace (`None`: no pace, or its slot is open).
    fn learned_wait(&self, index: usize, now_ms: u64) -> Option<u64> {
        if !self.unrated(index) || self.health[index].learned_per_minute.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let next = self.health[index].next_at_ms.load(Ordering::Relaxed);
        (next > now_ms).then(|| next - now_ms)
    }

    /// Whether `index` serves `roles` and `read` (its declared, unretired
    /// roles and its state depth).
    fn serves_need(&self, index: usize, roles: &[&str], read: StateRead) -> bool {
        self.serves(index, roles) && self.endpoints[index].state.serves(read)
    }

    /// The most calls one body may carry to any node serving `roles` and
    /// `read`: a body is cut before a node is chosen, so it fits every
    /// eligible node. `1` when none batches (or none serves).
    #[must_use]
    pub fn batch_cap(&self, roles: &[&str], read: StateRead) -> usize {
        (0..self.endpoints.len())
            .filter(|index| self.serves_need(*index, roles, read))
            .map(|index| self.endpoints[index].batch_max)
            .min()
            .map_or(1, |cap| usize::try_from(cap.max(1)).unwrap_or(usize::MAX))
    }

    /// Refuse at start a need no node declares: `roles` and `read` (the
    /// caller's own requirement, named in the error).
    ///
    /// # Errors
    /// [`Error::Unserved`] naming the need when no node of the set serves it.
    pub fn require(&self, what: &str, roles: &[&str], read: StateRead) -> Result<()> {
        if (0..self.endpoints.len()).any(|index| self.serves_need(index, roles, read)) {
            return Ok(());
        }
        Err(Error::Unserved {
            what: what.to_string(),
            detail: format!(
                "roles {roles:?}, state read {read:?}; declared: {}",
                self.endpoints
                    .iter()
                    .map(|spec| format!(
                        "{} {:?} roles {:?}",
                        crate::endpoint_label(&spec.url),
                        spec.state,
                        spec.roles
                    ))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        })
    }

    /// A served answer to a request sent at `sent_ms`, arriving at `now_ms`.
    ///
    /// The minimal rule that keeps a flapping endpoint's cooldown: an answer to
    /// a request sent before the endpoint's latest fault is no evidence about it
    /// since (a burst's in-flight answers arrive after its first refusal), so it
    /// changes no health but `last_ok_ms`; a fresh answer lifts the cooldown and
    /// takes **one** failure off the count. A node failing more than half its
    /// attempts climbs to the cap; one failing a few cools briefly; one that
    /// recovered returns to the base step by step, not in one answer. Measured
    /// 2026-12-21 (rpc.hyperlend.finance, 92% served, 503s in bursts of up to
    /// nine): zeroing on every success kept its cooldown at the base second.
    pub fn record_answer(&self, index: usize, sent_ms: u64, now_ms: u64) {
        self.observe_latency(index, now_ms.saturating_sub(sent_ms));
        self.record_served(index, sent_ms, now_ms);
    }

    /// A node's answer latency into its EWMA (the admission's speed).
    fn observe_latency(&self, index: usize, latency_ms: u64) {
        let sample = latency_ms.saturating_add(1);
        let _ = self.health[index].latency_ewma.try_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
            Some(if old == 0 { sample } else { (old.saturating_mul(7).saturating_add(sample)) / 8 })
        });
    }

    /// The admission's speed key: 0 for a node not yet measured (its probe
    /// comes first), else its latency EWMA (+1).
    fn speed_rank(&self, index: usize) -> u64 {
        self.health[index].latency_ewma.load(Ordering::Relaxed)
    }

    /// [`Self::record_answer`]'s health half, with no latency sample.
    fn record_served(&self, index: usize, sent_ms: u64, now_ms: u64) {
        let health = &self.health[index];
        health.last_ok_ms.fetch_max(now_ms, Ordering::Relaxed);
        self.tally(index, now_ms, |minute| minute.served += 1);
        if sent_ms < health.last_fault_ms.load(Ordering::Relaxed) {
            return;
        }
        let _ = health
            .failures
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |failures| Some(failures.saturating_sub(1)));
        health.down_until_ms.store(0, Ordering::Relaxed);
        // A clean minute since the last cut and the last raise: a quarter more
        // pace (the provider's capacity moves; a fixed cut would starve it).
        let learned = health.learned_per_minute.load(Ordering::Relaxed);
        let raised = health.last_raise_ms.load(Ordering::Relaxed);
        if learned > 0
            && now_ms.saturating_sub(health.last_cut_ms.load(Ordering::Relaxed)) >= RATE_WINDOW_MS
            && now_ms.saturating_sub(raised) >= RATE_WINDOW_MS
            && health
                .last_raise_ms
                .compare_exchange(raised, now_ms, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            health
                .learned_per_minute
                .store(learned.saturating_add((learned / 4).max(1)), Ordering::Relaxed);
        }
    }

    /// A provider's own rate refusal (HTTP 429/503) of a request sent at
    /// `sent_ms`: a fault (the cooldown grows as for any), held for the wait
    /// its `Retry-After` stated (up to the cooldown cap), and, for a node whose
    /// row states no rate, a measured pace: three quarters of the calls it took
    /// in the last minute (or of its current pace, the lower), spaced evenly,
    /// never below [`LEARNED_FLOOR_PER_MINUTE`]. A refusal of a request sent
    /// before the last cut is the same event (a burst's in-flight refusals) and
    /// cuts nothing. A rated node keeps its row: the owner's stated budget is
    /// not replaced by a measured one. Each clean minute raises the pace by a
    /// quarter ([`Self::record_answer`]).
    pub fn record_throttle(&self, index: usize, sent_ms: u64, retry_after_ms: Option<u64>, now_ms: u64) {
        self.record_failure(index, now_ms);
        let health = &self.health[index];
        health.throttles.fetch_add(1, Ordering::Relaxed);
        self.tally(index, now_ms, |minute| minute.throttles += 1);
        if let Some(wait) = retry_after_ms {
            let until = now_ms.saturating_add(wait.min(self.policy.cooldown_max_ms));
            health.down_until_ms.fetch_max(until, Ordering::Relaxed);
        }
        if !self.unrated(index) || sent_ms < health.last_cut_ms.load(Ordering::Relaxed) {
            return;
        }
        let used: u64 = {
            let mut bodies = health.bodies.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            while bodies.front().is_some_and(|(at, _)| now_ms.saturating_sub(*at) >= RATE_WINDOW_MS) {
                bodies.pop_front();
            }
            bodies.iter().map(|(_, calls)| *calls).sum()
        };
        let current = match health.learned_per_minute.load(Ordering::Relaxed) {
            0 => u64::MAX,
            pace => u64::from(pace),
        };
        let cut = current.min(used.max(1)).saturating_mul(3) / 4;
        let pace = u32::try_from(cut).unwrap_or(u32::MAX).max(LEARNED_FLOOR_PER_MINUTE);
        health.learned_per_minute.store(pace, Ordering::Relaxed);
        health.last_cut_ms.store(now_ms, Ordering::Relaxed);
    }

    /// A served answer to a request sent just now (a serial caller: one
    /// request in flight on the endpoint): [`Self::record_answer`].
    /// It measures no latency: a serial caller's "success" (a websocket
    /// session's first data) is not one request's round trip.
    pub fn record_success(&self, index: usize, now_ms: u64) {
        self.record_served(index, now_ms, now_ms);
    }

    /// A fault: cool the endpoint down for an exponentially growing window.
    /// The first failure waits `cooldown_base`, the second twice that, and so
    /// on to `cooldown_max`; the jitter is seeded from process entropy, the
    /// endpoint's URL and the failure count, so two pods (or two pools in one
    /// process) do not retry in lockstep.
    pub fn record_failure(&self, index: usize, now_ms: u64) {
        let health = &self.health[index];
        let failures = health
            .failures
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        health.faults.fetch_add(1, Ordering::Relaxed);
        health.last_fault_ms.fetch_max(now_ms, Ordering::Relaxed);
        self.tally(index, now_ms, |minute| minute.faults += 1);
        // The exponent is bounded by the type, not by a guessed failure
        // count: a shift past u64's width saturates to the cap, exactly as a
        // large-but-representable exponent does.
        let exponent = failures.saturating_sub(1);
        let base = self.policy.cooldown_base_ms;
        let cap = self.policy.cooldown_max_ms;
        let factor = 1u64.checked_shl(exponent).unwrap_or(u64::MAX);
        let cooldown = base.saturating_mul(factor).min(cap);
        let jitter = self.jitter(now_ms, index);
        health.down_until_ms.store(
            now_ms.saturating_add(cooldown).saturating_add(jitter),
            Ordering::Relaxed,
        );
        // Do not probe the endpoint again in the same instant it failed: the
        // first emergency probe is one base cooldown away, then rate-limited.
        let earliest = now_ms
            .saturating_add(self.policy.cooldown_base_ms.max(1))
            .saturating_add(jitter);
        self.emergency_at.fetch_max(earliest, Ordering::Relaxed);
    }

    /// Count one event in `index`'s minute. The first event of a later
    /// minute writes the finished one out (one line per endpoint per minute
    /// with events; a minute with none writes nothing) and starts the next.
    fn tally(&self, index: usize, now_ms: u64, count: impl FnOnce(&mut MinuteTally)) {
        let start = now_ms - now_ms % RATE_WINDOW_MS;
        let finished = {
            let mut minute = self.health[index].minute.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let finished = (minute.minute_ms < start).then(|| {
                std::mem::replace(&mut *minute, MinuteTally { minute_ms: start, ..MinuteTally::default() })
            });
            count(&mut minute);
            finished
        };
        if let Some(finished) = finished.filter(|tally| !tally.is_empty()) {
            self.log_minute(index, &finished);
        }
    }

    /// The minute's one line for an endpoint (level by [`MinuteTally::level`]).
    fn log_minute(&self, index: usize, tally: &MinuteTally) {
        let health = &self.health[index];
        let endpoint = crate::endpoint_label(self.url(index));
        let learned = health.learned_per_minute.load(Ordering::Relaxed);
        let failures = health.failures.load(Ordering::Relaxed);
        macro_rules! line {
            ($level:ident) => {
                tracing::$level!(
                    endpoint = %endpoint,
                    minute_ms = tally.minute_ms,
                    sent = tally.sent,
                    served = tally.served,
                    faults = tally.faults,
                    throttles = tally.throttles,
                    failures,
                    learned_per_minute = learned,
                    "endpoint minute"
                )
            };
        }
        match tally.level() {
            tracing::Level::WARN => line!(warn),
            tracing::Level::INFO => line!(info),
            _ => line!(debug),
        }
    }

    /// The current minute's counts of `index` (for `/status` and tests).
    #[must_use]
    pub fn minute_tally(&self, index: usize) -> MinuteTally {
        *self.health[index].minute.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn jitter(&self, now_ms: u64, index: usize) -> u64 {
        let jitter_ms = self.policy.jitter_ms;
        if jitter_ms == 0 {
            return 0;
        }
        let url_seed = fnv1a(self.endpoints[index].url.as_bytes());
        splitmix64(self.seed ^ url_seed ^ now_ms) % (jitter_ms + 1)
    }

    /// One logical call over the pool: admission, failover, bounded backoff
    /// and the per-call attempt budget in one place.
    ///
    /// The transport implements [`Attempt`] for one endpoint; it never loops,
    /// sleeps or touches health. A successful attempt is the first success;
    /// a fault cools the endpoint and moves to the next admitted endpoint. If
    /// every endpoint is cooling, one rate-limited emergency probe is allowed,
    /// then the call either waits for the earliest cooldown or returns
    /// [`PoolError::Cooling`] — never the old "try all cooling endpoints every
    /// round" amplification.
    pub async fn execute<A: Attempt>(
        &self,
        attempt: &A,
        roles: &[&str],
    ) -> std::result::Result<Served<A::Output>, PoolError<A::Fault>> {
        self.execute_for(attempt, roles, StateRead::None).await
    }

    /// [`Self::execute`] for a request reading `read`: the multiplexer's
    /// admission ([`Self::admit_for`]) every round.
    pub async fn execute_for<A: Attempt>(
        &self,
        attempt: &A,
        roles: &[&str],
        read: StateRead,
    ) -> std::result::Result<Served<A::Output>, PoolError<A::Fault>> {
        let policy = self.policy;
        let budget = policy.attempts_budget();
        let mut trial = Trial {
            weight: attempt.calls().max(1),
            attempts: 0,
            sent: false,
            last: None,
        };
        let mut backoff =
            crate::backoff::Backoff::new(policy.cooldown_base(), policy.cooldown_max());
        let mut round = 0u32;
        while round < policy.rounds && trial.attempts < budget {
            let now = now_ms();
            let admission = self.admit_for_weighted(now, roles, read, trial.weight);
            if admission.rate_spent {
                // Every serving node's rolling window is spent: this is a
                // paced stream, not a failed rotation. Wait for the earliest
                // body-sized opening and re-admit without spending a round.
                let wait = admission.retry_after_ms.clamp(1, RATE_WINDOW_MS);
                tokio::time::sleep(Duration::from_millis(wait)).await;
                continue;
            }
            let indices = if admission.indices.is_empty() {
                if let Some(index) = self.emergency_probe_for(now, roles, read) {
                    vec![index]
                } else if admission.retry_after_ms == 0 {
                    // No endpoint serves the requested roles (or the pool has
                    // no matching endpoint at all): waiting cannot change that.
                    return Err(PoolError::Exhausted { attempts: trial.attempts, last: trial.last });
                } else {
                    let wait = admission.retry_after_ms.min(policy.cooldown_max_ms.max(1));
                    tokio::time::sleep(Duration::from_millis(wait)).await;
                    // Waiting for a cooldown sends no request: it is not one
                    // of the rounds (`rounds` bounds failed attempt rotations).
                    continue;
                }
            } else {
                admission.indices
            };
            if let Some(served) = self.try_round_weighted(attempt, &indices, &mut trial).await {
                return Ok(served);
            }
            if !trial.sent && trial.attempts < budget {
                self.wait_for_room(&indices, trial.weight).await;
                continue;
            }
            round += 1;
            if round < policy.rounds && trial.attempts < budget {
                let delay = backoff.delay();
                let jitter = self.jitter(now_ms(), 0);
                tokio::time::sleep(delay + Duration::from_millis(jitter)).await;
                backoff.record(crate::backoff::Progress::Stalled);
            }
        }
        Err(self.out_of_rounds(roles, trial.attempts, trial.last))
    }

    /// Another caller took the admitted room before this call could reserve it: wait for the earliest
    /// admitted endpoint's rate slot or window instead of spinning or burning a retry round.
    async fn wait_for_room(&self, indices: &[usize], weight: u64) {
        let wait = indices
            .iter()
            .filter_map(|&index| self.spent_for_items(index, now_ms(), weight))
            .min()
            .unwrap_or(1)
            .clamp(1, RATE_WINDOW_MS);
        tokio::time::sleep(Duration::from_millis(wait)).await;
    }

    /// The executor's answer once its rounds are spent: a wait (a cooldown
    /// or a rate window, with the earliest instant a serving node frees) or,
    /// with nothing to wait for, exhaustion with what was tried.
    fn out_of_rounds<F>(&self, roles: &[&str], attempts: u32, last: Option<F>) -> PoolError<F> {
        let now = now_ms();
        let (next, cause) = self.next_ready(now, roles);
        if next > now {
            PoolError::Cooling {
                retry_after_ms: next - now,
                cause,
            }
        } else {
            PoolError::Exhausted { attempts, last }
        }
    }

    /// Try one round's admitted endpoints, recording health and the budget.
    /// `Some` is the first success; `None` means every admitted attempt
    /// faulted (the caller decides whether to wait and rotate again).
    async fn try_round_weighted<A: Attempt>(
        &self,
        attempt: &A,
        indices: &[usize],
        trial: &mut Trial<A::Fault>,
    ) -> Option<Served<A::Output>> {
        let budget = self.policy.attempts_budget();
        for &index in indices {
            if trial.attempts >= budget {
                break;
            }
            // Reserve the body's whole call weight atomically: losing the race against a concurrent caller
            // counts no attempt. Before anything is sent the round ends there and the call is admitted again
            // once there is room (the admission's order holds: the next node is a scarcer minute, not a
            // spare one); after a fault, the failover goes on to the next node.
            if !self.reserve_attempt(index, trial.weight, now_ms()) {
                if !trial.sent {
                    return None;
                }
                continue;
            }
            trial.attempts += 1;
            trial.sent = true;
            let sent_ms = now_ms();
            match attempt.attempt(index).await {
                AttemptOutcome::Served(value) => {
                    self.record_answer(index, sent_ms, now_ms());
                    return Some(Served { index, value });
                }
                AttemptOutcome::Fault(fault) => {
                    match attempt.throttle(&fault) {
                        Some(throttle) => self.record_throttle(index, sent_ms, throttle.retry_after_ms, now_ms()),
                        None => self.record_failure(index, now_ms()),
                    }
                    trial.last = Some(fault);
                }
            }
        }
        None
    }

    /// The health snapshot, one row per endpoint.
    pub fn snapshot(&self) -> Vec<EndpointSnapshot> {
        self.health
            .iter()
            .enumerate()
            .map(|(index, health)| EndpointSnapshot {
                index,
                url: self.endpoints[index].url.clone(),
                chain_id: self.endpoints[index].chain_id,
                roles: self.endpoints[index].roles.iter().cloned().collect(),
                retired_roles: retired_roles(self.endpoints[index].roles.iter(), health),
                weight: self.endpoints[index].weight,
                max_log_range: self.endpoints[index].max_log_range,
                down_until_ms: health.down_until_ms.load(Ordering::Relaxed),
                failures: health.failures.load(Ordering::Relaxed),
                attempts: health.attempts.load(Ordering::Relaxed),
                items: health.items.load(Ordering::Relaxed),
                faults: health.faults.load(Ordering::Relaxed),
                last_ok_ms: health.last_ok_ms.load(Ordering::Relaxed),
                throttles: health.throttles.load(Ordering::Relaxed),
                learned_per_minute: Some(health.learned_per_minute.load(Ordering::Relaxed)).filter(|pace| *pace > 0),
                latency_ewma_ms: health.latency_ewma.load(Ordering::Relaxed).checked_sub(1),
            })
            .collect()
    }
}

/// The bit one declared role occupies in [`Health::retired`].
fn role_bit(bit: usize) -> Option<u64> {
    u32::try_from(bit)
        .ok()
        .and_then(|bit| 1u64.checked_shl(bit))
}

/// The declared roles of one endpoint that were retired at runtime.
fn retired_roles<'a>(roles: impl Iterator<Item = &'a String>, health: &Health) -> Vec<String> {
    let mask = health.retired.load(Ordering::Relaxed);
    if mask == 0 {
        return Vec::new();
    }
    roles
        .enumerate()
        .filter(|(bit, _)| role_bit(*bit).is_some_and(|flag| mask & flag != 0))
        .map(|(_, role)| role.clone())
        .collect()
}

/// Wall-clock milliseconds since the Unix epoch: the one clock every process
/// reads (re-exported as `diorama_config::boot::now_ms`), for the pool's
/// health, the simulators' served time, the feed bridge's deadlines and the
/// CCTP store's timestamps. Wall time, so a restart does not inherit a stale
/// monotonic base; callers compare deltas and ordering, never the absolute
/// value.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// splitmix64: a small, allocation-free mixer for a counter. Its output is
/// deterministic per seed, so tests can pin a rotation without a global RNG.
fn splitmix64(seed: u64) -> u64 {
    let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// FNV-1a: the endpoint's stable identity for jitter, independent of its
/// position in the list (reordering the config must not synchronize retries).
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Per-process entropy for jitter. Deliberately not a cryptographic seed: it
/// only has to differ between pods that started at different times (the
/// process id and the clock are enough; the stack address breaks ties between
/// pools in one process).
fn process_seed() -> u64 {
    let marker = 0u8;
    let address = std::ptr::addr_of!(marker) as u64;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    splitmix64(nanos ^ u64::from(std::process::id()) ^ address)
}

/// Whether two declarations of the same URL carry the same attributes.
fn same_attributes(a: &EndpointSpec, b: &EndpointSpec) -> bool {
    a == b
}

/// A weighted random permutation (Efraimidis–Spirakis): each endpoint draws
/// `u^(1/weight)` and the largest keys come first. Every endpoint remains in
/// the order exactly once (weight changes the expected position, not
/// eligibility), and the keys are derived from the pool's seeded splitmix, so
/// tests can pin a seed and two pods do not share a rotation.
fn weighted_order(indices: &mut [usize], endpoints: &[EndpointSpec], seed: u64) {
    let weight_of = |index: usize| endpoints[index].weight.max(1) as f64;
    let key = |index: usize| {
        let mixed = splitmix64(seed ^ (index as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        // A uniform draw in (0, 1): 53 random bits, the f64 mantissa's width.
        let u = ((mixed >> 11) as f64 + 1.0) / ((1u64 << 53) as f64 + 1.0);
        u.powf(1.0 / weight_of(index))
    };
    indices.sort_by(|a, b| {
        key(*b)
            .partial_cmp(&key(*a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    fn http(urls: &[&str]) -> EndpointPool {
        EndpointPool::new(
            &urls
                .iter()
                .map(|url| (*url).to_string())
                .collect::<Vec<_>>(),
            Scheme::Http,
            PoolPolicy::default(),
        )
        .expect("a valid pool")
    }

    struct Probe {
        attempts: AtomicU32,
        fail_until: u32,
    }

    impl Attempt for Probe {
        type Output = u32;
        type Fault = &'static str;

        async fn attempt(&self, _index: usize) -> AttemptOutcome<u32, &'static str> {
            let attempt = self.attempts.fetch_add(1, Ordering::Relaxed) + 1;
            if attempt <= self.fail_until {
                AttemptOutcome::Fault("refused")
            } else {
                AttemptOutcome::Served(attempt)
            }
        }
    }

    #[test]
    fn a_pool_validates_trims_and_deduplicates() {
        let pool = http(&[" http://a:8545/ ", "http://a:8545", "https://b:443"]);
        assert_eq!(pool.urls(), ["http://a:8545", "https://b:443"]);
        assert_eq!(pool.primary(), "http://a:8545");
        assert!(EndpointPool::new(&[], Scheme::Http, PoolPolicy::default()).is_err());
        assert!(
            EndpointPool::new(
                &["ftp://a".to_string()],
                Scheme::Http,
                PoolPolicy::default()
            )
            .is_err()
        );
        assert!(
            EndpointPool::new(
                &["wss://a/ws".to_string()],
                Scheme::Http,
                PoolPolicy::default()
            )
            .is_err()
        );
        assert!(
            EndpointPool::new(
                &["wss://a/ws".to_string()],
                Scheme::Ws,
                PoolPolicy::default()
            )
            .is_ok()
        );
    }

    #[test]
    fn every_round_visits_every_healthy_endpoint_once() {
        let pool = http(&["http://a", "http://b", "http://c", "http://d"]);
        let mut starts = std::collections::HashSet::new();
        for _ in 0..16 {
            let admission = pool.admit(0, &[]);
            assert!(!admission.degraded);
            let mut sorted = admission.indices.clone();
            sorted.sort_unstable();
            assert_eq!(sorted, vec![0, 1, 2, 3]);
            starts.insert(admission.indices[0]);
        }
        assert!(starts.len() > 1, "the start must rotate across rounds");
    }

    #[test]
    fn a_failed_endpoint_is_skipped_then_retried_after_cooldown() {
        let pool = http(&["http://a", "http://b"]);
        pool.record_failure(0, 1_000);
        let admission = pool.admit(1_000, &[]);
        assert!(!admission.degraded);
        assert_eq!(
            admission.indices,
            vec![1],
            "the cooling endpoint is skipped"
        );
        // The first cooldown is 1 s plus at most 250 ms of jitter; 3 s is
        // safely past it.
        let admission = pool.admit(3_000, &[]);
        assert!(!admission.degraded);
        assert!(
            admission.indices.contains(&0),
            "the endpoint returns after the cooldown"
        );
    }

    #[test]
    fn repeated_failures_grow_to_the_cap_and_a_success_lifts_the_cooldown() {
        let pool = http(&["http://a", "http://b"]);
        let policy = pool.policy();
        for _ in 0..8 {
            pool.record_failure(0, 0);
        }
        let snapshot = pool.snapshot();
        assert_eq!(snapshot[0].failures, 8);
        let down = snapshot[0].down_until_ms;
        assert!(down >= policy.cooldown_max_ms);
        pool.record_success(0, 10_000);
        let snapshot = pool.snapshot();
        assert_eq!(snapshot[0].failures, 7, "one answer takes one failure off, not all");
        assert_eq!(snapshot[0].down_until_ms, 0);
        assert_eq!(snapshot[0].last_ok_ms, 10_000);
    }

    /// Law (2026-12-21, the HyperEVM engine after the 15:34Z epoch): a flapping endpoint keeps its
    /// cooldown through one success. Measured: rpc.hyperlend.finance served 92% of 9,711 requests and
    /// refused the rest with HTTP 503 in concurrent bursts (787 faults in 415 bursts, up to nine in
    /// half a second); every success zeroed the failure count and lifted the cooldown, so the burst's
    /// in-flight answers re-admitted it at once and its cooldown never passed the base second. An answer
    /// to a request sent before the latest fault says nothing of the endpoint since, so it changes no
    /// health; a fresh answer lifts the cooldown and takes one failure off the count, not all of them.
    #[test]
    fn a_flapping_endpoint_keeps_its_cooldown_through_one_success() {
        let pool = http(&["http://a", "http://b"]);
        for at in [1_000, 1_010, 1_020] {
            pool.record_failure(0, at);
        }
        let cooling = pool.snapshot()[0].down_until_ms;
        assert!(cooling >= 1_020 + 4_000, "three faults: four seconds");
        pool.record_answer(0, 1_005, 1_030);
        let stale = &pool.snapshot()[0];
        assert_eq!(
            (stale.failures, stale.down_until_ms, stale.last_ok_ms),
            (3, cooling, 1_030),
            "an answer sent before the latest fault keeps the cooldown"
        );
        pool.record_answer(0, 6_000, 6_100);
        let fresh = &pool.snapshot()[0];
        assert_eq!((fresh.failures, fresh.down_until_ms), (2, 0), "a fresh answer lifts it, one failure off");
        pool.record_failure(0, 7_000);
        assert!(
            pool.snapshot()[0].down_until_ms >= 7_000 + 4_000,
            "the next fault resumes at the count's cooldown, not the base second"
        );
    }

    /// The HyperEVM archive set as deployed 2026-12-21: the unrated hyperlend archive and dRPC's
    /// archive at 1,500 a minute.
    fn archive_pair() -> EndpointPool {
        EndpointPool::from_specs(
            [
                node("https://unrated.example", StateDepth::Archive, 1, None),
                node("https://rated.example", StateDepth::Archive, 3, Some(1_500)),
            ],
            Scheme::Http,
            PoolPolicy::default(),
        )
        .unwrap()
    }

    /// Law: a 429/503 is the provider's own rate refusal, and the pool learns the unrated node's
    /// measured pace from it rather than hammering it. Measured 2026-12-21: rpc.hyperlend.finance,
    /// unrated and so tried first, took ~230 calls a minute and refused 8% with HTTP 503 in bursts.
    /// The first refusal sets its pace to three quarters of the calls it took in the last minute,
    /// spaced evenly; refusals of requests sent before that cut are the same event and cut nothing;
    /// while it waits for its next slot the rated node serves (its row still bounds it); each clean
    /// minute raises the pace by a quarter; the pace never drops below one call a second.
    #[test]
    fn a_providers_refusal_teaches_an_unrated_node_a_measured_pace() {
        let pool = archive_pair();
        let start = 1_000_000;
        for call in 0..240 {
            assert!(pool.reserve_attempt(0, 1, start + call * 250), "unrated: never refused before a refusal");
        }
        let cut = start + 59_900;
        pool.record_throttle(0, cut - 100, None, cut);
        assert_eq!(pool.snapshot()[0].learned_per_minute, Some(180), "three quarters of its minute's 240");
        assert_eq!(pool.snapshot()[0].throttles, 1);
        pool.record_throttle(0, cut - 50, None, cut + 10);
        assert_eq!(pool.snapshot()[0].learned_per_minute, Some(180), "the same burst cuts once");
        assert_eq!(pool.snapshot()[0].throttles, 2);

        let open = cut + 10_000;
        pool.record_answer(0, open, open);
        assert!(pool.reserve_attempt(0, 1, open), "its slot is open");
        assert!(!pool.reserve_attempt(0, 1, open + 1), "the next waits its paced gap");
        assert_eq!(pool.spent_for(0, open + 1), Some(333), "60,000 / 180, rounded up, less the 1 ms gone");
        pool.record_answer(1, open - 500, open);
        assert_eq!(pool.admit(open + 1, &[]).indices, vec![1], "the rated node serves meanwhile");
        assert_eq!(pool.admit(open + 334, &[]).indices, vec![0, 1], "its slot open: the faster is first again");

        let clean = cut + RATE_WINDOW_MS;
        pool.record_answer(0, clean, clean);
        assert_eq!(pool.snapshot()[0].learned_per_minute, Some(225), "a clean minute: a quarter more");
        pool.record_answer(0, clean + 1, clean + 1);
        assert_eq!(pool.snapshot()[0].learned_per_minute, Some(225), "once a minute");

        for (step, at) in (0..20u64).map(|step| (step, clean + 10_000 + step * 10)) {
            pool.record_throttle(0, at, None, at + 1);
            assert!(pool.snapshot()[0].learned_per_minute >= Some(60), "step {step}: floor of one a second");
        }
        assert_eq!(pool.snapshot()[0].learned_per_minute, Some(60));
    }

    /// Law: a rated node keeps its row (the owner's stated budget is never replaced by a measured
    /// one); its refusal cools it and is counted. A stated `Retry-After` holds any node for that
    /// wait, up to the cooldown cap.
    #[test]
    fn a_retry_after_is_honoured_and_a_rated_row_is_kept() {
        let pool = archive_pair();
        let now = 5_000_000;
        pool.record_throttle(1, now, Some(30_000), now);
        let rated = &pool.snapshot()[1];
        assert_eq!((rated.learned_per_minute, rated.throttles), (None, 1));
        assert!(rated.down_until_ms >= now + 30_000, "the stated wait");
        pool.record_throttle(0, now, Some(3_600_000), now);
        let capped = pool.snapshot()[0].down_until_ms;
        let policy = pool.policy();
        assert!(
            capped >= now + policy.cooldown_max_ms && capped <= now + policy.cooldown_max_ms + policy.jitter_ms,
            "an hour is held to the cooldown cap: {capped}"
        );
        assert_eq!(retry_after_ms(Some("120")), Some(120_000));
        assert_eq!(retry_after_ms(Some(" 2 ")), Some(2_000));
        assert_eq!(retry_after_ms(Some("Wed, 21 Oct 2026 07:28:00 GMT")), None);
        assert_eq!(retry_after_ms(None), None);
        assert!(is_rate_refusal(503) && is_rate_refusal(429) && !is_rate_refusal(502));
    }

    /// One endpoint refusing for its rate, the next serving.
    struct Refused;

    impl Attempt for Refused {
        type Output = usize;
        type Fault = Option<Throttle>;

        async fn attempt(&self, index: usize) -> AttemptOutcome<usize, Option<Throttle>> {
            if index == 0 {
                AttemptOutcome::Fault(Some(Throttle { retry_after_ms: None }))
            } else {
                AttemptOutcome::Served(index)
            }
        }

        fn throttle(&self, fault: &Option<Throttle>) -> Option<Throttle> {
            *fault
        }
    }

    /// Law (the executor's side): a fault the transport names a rate refusal is recorded as one.
    #[test]
    fn the_executor_records_a_rate_refusal_as_one() {
        let pool = archive_pair();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let served = runtime.block_on(pool.execute(&Refused, &[])).expect("the rated node serves");
        assert_eq!(served.index, 1);
        let refused = &pool.snapshot()[0];
        assert_eq!((refused.throttles, refused.faults), (1, 1));
        assert!(refused.learned_per_minute.is_some());
    }

    /// Law (2026-12-21: 1,574 DEBUG lines for 787 hyperlend faults in 40 minutes): an endpoint's
    /// events are counted per wall-clock minute and written out once, when its next minute begins;
    /// the line is WARN only for a member that failed and served nothing, INFO for one that flapped
    /// and still served, DEBUG when clean.
    #[test]
    fn faults_are_counted_per_endpoint_per_minute() {
        let pool = archive_pair();
        let minute = 1_800_000;
        assert!(pool.reserve_attempt(0, 1, minute + 1));
        assert!(pool.reserve_attempt(0, 1, minute + 2));
        pool.record_answer(0, minute + 1, minute + 3);
        pool.record_throttle(0, minute + 2, None, minute + 4);
        pool.record_failure(1, minute + 5);
        assert_eq!(
            pool.minute_tally(0),
            MinuteTally { minute_ms: minute, sent: 2, served: 1, faults: 1, throttles: 1 }
        );
        assert_eq!(pool.minute_tally(0).level(), tracing::Level::INFO, "flapping, served");
        assert_eq!(pool.minute_tally(1).level(), tracing::Level::WARN, "failed, served nothing");
        assert!(pool.reserve_attempt(0, 1, minute + RATE_WINDOW_MS + 7));
        assert_eq!(
            pool.minute_tally(0),
            MinuteTally { minute_ms: minute + RATE_WINDOW_MS, sent: 1, ..MinuteTally::default() },
            "the next minute starts afresh"
        );
        assert_eq!(pool.minute_tally(0).level(), tracing::Level::DEBUG);
    }

    /// Law (OWNER R153, 2026-12-21: fastest measured first). Measured that day at the fork pin:
    /// the unrated hyperlend archive answered in 485 ms (p50), dRPC in 247; under the old
    /// unrated-first rule every cold read went to hyperlend, and anvil-v mined nothing while it
    /// waited. When a slow and a fast node both qualify, the fast one takes the reads; an
    /// unmeasured node is tried first once (its probe); a rated node is never sent past its row,
    /// however fast, and no node is dropped from the order.
    #[test]
    fn the_fastest_measured_node_takes_the_reads() {
        let pool = EndpointPool::from_specs(
            [
                node("https://slow.example", StateDepth::Archive, 1, None),
                node("https://fast.example", StateDepth::Archive, 3, Some(2)),
            ],
            Scheme::Http,
            PoolPolicy::default(),
        )
        .unwrap();
        let read = StateRead::At(54_503_507);
        let now = now_ms();
        assert_eq!(pool.admit_for(now, &[], read).indices, vec![0, 1], "unmeasured: the old order");
        pool.record_answer(0, now - 485, now);
        assert_eq!(pool.admit_for(now, &[], read).indices, vec![1, 0], "the unmeasured node's probe first");
        pool.record_answer(1, now - 247, now);
        assert_eq!(pool.snapshot()[1].latency_ewma_ms, Some(247));
        assert_eq!(pool.admit_for(now, &[], read).indices, vec![1, 0], "both qualify: the fast one first");

        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let asked = Where(std::sync::Mutex::default());
        let served = runtime.block_on(pool.execute_for(&asked, &[], read)).expect("served");
        assert_eq!((served.index, asked.0.lock().unwrap().clone()), (1, vec![1]), "the fast one takes the read");

        assert!(pool.reserve_attempt(1, 1, now_ms()), "its row's second call");
        assert_eq!(
            pool.admit_for(now_ms(), &[], read).indices,
            vec![0],
            "spent: the slow one serves, the fast one is never sent past its row"
        );
    }

    #[test]
    fn a_very_large_failure_count_still_caps_without_overflowing_the_shift() {
        let pool = http(&["http://a", "http://b"]);
        let cap = pool.policy().cooldown_max_ms;
        for _ in 0..100 {
            pool.record_failure(0, 0);
        }
        let down = pool.snapshot()[0].down_until_ms;
        assert!(
            down >= cap,
            "a failure count past the u64 shift width saturates at the cap"
        );
    }

    #[test]
    fn an_all_cooling_pool_refuses_admission_and_names_the_retry() {
        let pool = http(&["http://a", "http://b"]);
        pool.record_failure(0, 0);
        pool.record_failure(1, 0);
        let admission = pool.admit(0, &[]);
        assert!(admission.degraded);
        assert!(
            admission.indices.is_empty(),
            "a cooling endpoint is never re-tried in-place"
        );
        assert!(admission.retry_after_ms >= 1_000);
    }

    #[test]
    fn the_emergency_probe_is_rate_limited() {
        let pool = http(&["http://a", "http://b"]);
        pool.record_failure(0, 0);
        pool.record_failure(1, 0);
        assert!(
            pool.emergency_probe(0, &[]).is_none(),
            "a failure does not earn an immediate re-probe"
        );
        let first = pool
            .emergency_probe(2_000, &[])
            .expect("one probe is allowed");
        assert!(first < 2);
        assert!(
            pool.emergency_probe(2_001, &[]).is_none(),
            "the second probe inside the window is refused"
        );
        assert!(
            pool.emergency_probe(4_000, &[]).is_some(),
            "the next window admits one probe"
        );
    }

    #[test]
    fn execute_fails_over_then_records_the_served_endpoint() {
        let pool = http(&["http://a", "http://b"]);
        let probe = Probe {
            attempts: AtomicU32::new(0),
            fail_until: 1,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let served = runtime
            .block_on(pool.execute(&probe, &[]))
            .expect("the second attempt serves");
        assert_eq!(served.value, 2);
        assert_eq!(probe.attempts.load(Ordering::Relaxed), 2);
        let snapshot = pool.snapshot();
        assert_eq!(
            snapshot.iter().map(|endpoint| endpoint.faults).sum::<u64>(),
            1,
            "exactly the first attempt was cooled"
        );
        assert_eq!(snapshot[served.index].failures, 0);
    }

    #[test]
    fn execute_honours_the_attempt_budget() {
        let policy = PoolPolicy {
            max_attempts: 2,
            rounds: 4,
            ..PoolPolicy::default()
        };
        let pool = EndpointPool::new(
            &["http://a".into(), "http://b".into(), "http://c".into()],
            Scheme::Http,
            policy,
        )
        .unwrap();
        let probe = Probe {
            attempts: AtomicU32::new(0),
            fail_until: 99,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let error = runtime.block_on(pool.execute(&probe, &[])).unwrap_err();
        assert!(matches!(
            error,
            PoolError::Cooling { .. } | PoolError::Exhausted { .. }
        ));
        assert_eq!(probe.attempts.load(Ordering::Relaxed), 2);
    }

    /// Law: waiting for a cooldown sends no request, so it spends no rotation
    /// round: with one round, the node that serves after the cooldown succeeds.
    #[test]
    fn a_cooling_wait_spends_no_round() {
        let policy = PoolPolicy {
            rounds: 1,
            max_attempts: 4,
            cooldown_base_ms: 1,
            cooldown_max_ms: 1,
            jitter_ms: 0,
            emergency_probe: false,
            ..PoolPolicy::default()
        };
        let pool = EndpointPool::from_specs(
            [
                node("https://spent.example", StateDepth::Archive, 1, Some(1)),
                node("https://cooling.example", StateDepth::Archive, 1, None),
            ],
            Scheme::Http,
            policy,
        )
        .expect("a valid pool");
        let now = now_ms();
        assert!(pool.reserve_attempt(0, 1, now), "spend the minute-rated node");
        pool.record_failure(1, now);
        let probe = Probe {
            attempts: AtomicU32::new(0),
            fail_until: 0,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let served = runtime
            .block_on(pool.execute(&probe, &[]))
            .expect("the waited-for node serves");
        assert_eq!(served.index, 1);
        assert_eq!(probe.attempts.load(Ordering::Relaxed), 1);
    }

    /// Law: a paced endpoint's rolling window is a wait, not a failed round;
    /// the follow's system-tx batch waits out the official node's minute and
    /// still serves on its single round.
    #[test]
    fn a_rate_spent_wait_spends_no_round() {
        let policy = PoolPolicy {
            rounds: 1,
            max_attempts: 4,
            ..PoolPolicy::default()
        };
        let mut paced = node("https://paced.example", StateDepth::Archive, 1, None);
        paced.rate_per_second = Some(1_000);
        let pool = EndpointPool::from_specs([paced], Scheme::Http, policy).expect("a valid pool");
        let now = now_ms();
        assert!(pool.reserve_attempt(0, 1, now), "take the next second slot");
        assert!(
            pool.admit_for(now, &[], StateRead::None).rate_spent,
            "the only node is rate-spent, not unserved"
        );
        let probe = Probe {
            attempts: AtomicU32::new(0),
            fail_until: 0,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let served = runtime
            .block_on(pool.execute(&probe, &[]))
            .expect("the paced wait ends in an attempt");
        assert_eq!(served.value, 1);
        assert_eq!(probe.attempts.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn roles_filter_admission_and_emergency_probes() {
        let mut archive = EndpointSpec::url("http://archive");
        archive.roles.insert("historical".into());
        archive.chain_id = Some(1);
        let pool = EndpointPool::from_specs(
            [archive, EndpointSpec::url("http://latest")],
            Scheme::Http,
            PoolPolicy::default(),
        )
        .unwrap();
        let admission = pool.admit(0, &["historical"]);
        assert_eq!(admission.indices, vec![0]);
        assert_eq!(pool.chain_id(0), Some(1));
        assert_eq!(pool.snapshot()[0].roles, vec!["historical".to_string()]);
    }

    /// A declared capability is only as good as the last answer. An endpoint
    /// that answers `-32601` for the method it gated has retired that claim:
    /// the gated call stops being admitted to it, every unqualified call still
    /// is, and a repeat retirement is not a second transition.
    #[test]
    fn a_refused_capability_is_retired_from_admission() {
        let mut liar = EndpointSpec::url("http://liar");
        liar.roles.insert("system_txs".into());
        liar.roles.insert("bal".into());
        let mut honest = EndpointSpec::url("http://honest");
        honest.roles.insert("system_txs".into());
        let pool =
            EndpointPool::from_specs([liar, honest], Scheme::Http, PoolPolicy::default()).unwrap();

        assert_eq!(pool.admit(0, &["system_txs"]).indices.len(), 2);
        assert!(pool.retire_capability("http://liar", "system_txs"));
        assert!(
            !pool.retire_capability("http://liar", "system_txs"),
            "the transition is reported once"
        );
        assert!(
            !pool.retire_capability("http://liar", "traces"),
            "a role the endpoint never declared cannot be retired"
        );
        assert!(
            !pool.retire_capability("http://unknown", "system_txs"),
            "an unknown URL is not an endpoint"
        );

        assert_eq!(
            pool.admit(0, &["system_txs"]).indices,
            vec![1],
            "the gated method moves to the member that answers it"
        );
        assert_eq!(
            pool.admit(0, &["bal"]).indices,
            vec![0],
            "an unrelated capability of the same endpoint is untouched"
        );
        let all = pool.admit(0, &[]);
        assert_eq!(
            all.indices.len(),
            2,
            "an unqualified call still admits the liar"
        );
        assert_eq!(
            pool.snapshot()[0].retired_roles,
            vec!["system_txs".to_string()]
        );
    }

    /// The last member that serves a role keeps it: refusals retire the
    /// claims one by one down to one claimant, never to none (on 2026-12-06
    /// the venue follow's pool was one retirement from no system-tx
    /// endpoint for the rest of the process).
    #[test]
    fn the_last_claimant_of_a_role_is_never_retired() {
        let mut first = EndpointSpec::url("http://a");
        first.roles.insert("system_txs".into());
        let mut second = EndpointSpec::url("http://b");
        second.roles.insert("system_txs".into());
        let pool =
            EndpointPool::from_specs([first, second], Scheme::Http, PoolPolicy::default()).unwrap();
        assert!(pool.retire_capability("http://a", "system_txs"));
        assert!(!pool.retire_capability("http://b", "system_txs"));
        assert_eq!(pool.claimants(&["system_txs"]), 1);
        assert_eq!(pool.admit(0, &["system_txs"]).indices, vec![1]);
        assert_eq!(pool.admit(0, &[]).indices.len(), 2);
    }

    #[test]
    fn execute_refuses_immediately_when_no_endpoint_serves_the_role() {
        let pool = http(&["http://a", "http://b"]);
        let probe = Probe {
            attempts: AtomicU32::new(0),
            fail_until: 0,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let error = runtime
            .block_on(pool.execute(&probe, &["historical"]))
            .expect_err("no endpoint declares historical");
        assert!(
            matches!(error, PoolError::Exhausted { attempts: 0, .. }),
            "{error}"
        );
        assert_eq!(probe.attempts.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_single_endpoint_pool_keeps_the_old_shape() {
        let pool = http(&["http://a"]);
        assert_eq!(pool.admit(0, &[]).indices, vec![0]);
        assert_eq!(pool.len(), 1);
    }

    #[test]
    fn duplicate_urls_with_conflicting_attributes_are_refused() {
        let mut first = EndpointSpec::url("http://a");
        first.chain_id = Some(1);
        let mut second = EndpointSpec::url("http://a/");
        second.chain_id = Some(999);
        let error = EndpointPool::from_specs([first, second], Scheme::Http, PoolPolicy::default())
            .expect_err("one URL cannot be two chains");
        assert!(
            matches!(error, Error::ConflictingEndpointAttributes { .. }),
            "{error}"
        );

        // Identical declarations are still one endpoint.
        let pool = EndpointPool::from_specs(
            [
                EndpointSpec::url("http://a/"),
                EndpointSpec::url("http://a"),
            ],
            Scheme::Http,
            PoolPolicy::default(),
        )
        .expect("identical duplicates deduplicate");
        assert_eq!(pool.len(), 1);
    }

    #[test]
    fn a_zero_weight_or_log_cap_is_refused() {
        let mut spec = EndpointSpec::url("http://a");
        spec.weight = 0;
        assert!(matches!(
            EndpointPool::from_specs([spec], Scheme::Http, PoolPolicy::default()),
            Err(Error::InvalidEndpointAttribute { .. })
        ));
        let mut spec = EndpointSpec::url("http://a");
        spec.max_log_range = 0;
        assert!(matches!(
            EndpointPool::from_specs([spec], Scheme::Http, PoolPolicy::default()),
            Err(Error::InvalidEndpointAttribute { .. })
        ));
    }

    #[test]
    fn weight_orders_admission_without_hiding_the_backup() {
        let mut preferred = EndpointSpec::url("http://a");
        preferred.weight = 9;
        let pool = EndpointPool::from_specs(
            [preferred, EndpointSpec::url("http://b")],
            Scheme::Http,
            PoolPolicy::default(),
        )
        .unwrap();
        let mut first = [0usize; 2];
        for _ in 0..256 {
            let admission = pool.admit(0, &[]);
            assert_eq!(
                admission.indices.len(),
                2,
                "both healthy endpoints stay admitted"
            );
            first[admission.indices[0]] += 1;
        }
        assert!(
            first[0] > first[1] * 3,
            "the weight-9 endpoint should usually lead: {first:?}"
        );
    }

    #[test]
    fn weighted_order_is_a_permutation() {
        let mut specs = vec![EndpointSpec::url("http://a"); 4];
        for (index, spec) in specs.iter_mut().enumerate() {
            spec.url = format!("http://{index}");
            spec.weight = index as u32 + 1;
        }
        for seed in 0..32 {
            let mut indices: Vec<usize> = (0..specs.len()).collect();
            weighted_order(&mut indices, &specs, seed);
            let mut sorted = indices.clone();
            sorted.sort_unstable();
            assert_eq!(sorted, vec![0, 1, 2, 3], "seed {seed}: {indices:?}");
        }
    }

    #[test]
    fn declared_chain_ids_are_checked_before_a_request() {
        let mut spec = EndpointSpec::url("http://a");
        spec.chain_id = Some(999);
        let pool = EndpointPool::from_specs([spec], Scheme::Http, PoolPolicy::default()).unwrap();
        let error = pool
            .verify_declared_chain(1)
            .expect_err("declared 999 is not chain 1");
        assert!(
            matches!(
                error,
                Error::WrongChain {
                    got: 999,
                    want: 1,
                    ..
                }
            ),
            "{error}"
        );
        pool.verify_declared_chain(999)
            .expect("the declared chain matches");
    }

    #[test]
    fn the_emergency_probe_prefers_the_earliest_cooldown() {
        let pool = http(&["http://a", "http://b"]);
        pool.record_failure(0, 0);
        pool.record_failure(1, 500);
        // Both are cooling; the probe must pick the endpoint that became
        // eligible first (b's cooldown starts 500 ms later).
        let pick = pool
            .emergency_probe(10_000, &[])
            .expect("one probe is due after both cooldowns");
        assert_eq!(pick, 0);
    }

    fn node(url: &str, state: StateDepth, batch_max: u32, rate: Option<u32>) -> EndpointSpec {
        EndpointSpec {
            state,
            batch_max,
            rate_per_minute: rate,
            ..EndpointSpec::url(url)
        }
    }

    /// The HyperEVM set: the official node (latest-only, 100 a minute, no
    /// published batch cap) and the archive (no stated limit).
    fn hyperevm() -> EndpointPool {
        EndpointPool::from_specs(
            [
                node("https://official.example", StateDepth::Latest, 1, Some(100)),
                node("https://archive.example", StateDepth::Archive, 1, None),
            ],
            Scheme::Http,
            PoolPolicy::default(),
        )
        .unwrap()
    }

    /// Law: an archive read never reaches a latest-only node, a pruned node
    /// serves only blocks at or above its depth, and a need no node declares
    /// is refused at start.
    #[test]
    fn an_archive_read_never_reaches_a_latest_only_node() {
        let pool = hyperevm();
        for read in [StateRead::At(53_780_515), StateRead::ByHash] {
            assert_eq!(pool.admit_for(0, &[], read).indices, [1], "{read:?}");
        }
        let mut both = pool.admit_for(0, &[], StateRead::Latest).indices;
        both.sort_unstable();
        assert_eq!(both, [0, 1], "latest state and plain reads go to either");
        let pruned = node(
            "https://reth.example",
            StateDepth::ArchiveFrom(26_450_000),
            2_000,
            None,
        );
        assert!(
            pruned.state.serves(StateRead::At(26_450_000))
                && !pruned.state.serves(StateRead::At(26_449_999))
        );

        let latest_only = EndpointPool::from_specs(
            [node(
                "https://official.example",
                StateDepth::Latest,
                1,
                Some(100),
            )],
            Scheme::Http,
            PoolPolicy::default(),
        )
        .unwrap();
        let refused = latest_only
            .require("the fork", &[], StateRead::At(1))
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("the fork") && refused.contains("no node"),
            "{refused}"
        );
        assert!(
            latest_only
                .require("the follow", &[], StateRead::Latest)
                .is_ok()
        );
    }

    /// Law: a node is sent no more than its own rate a minute, and a rated
    /// node's minute (the scarce one) is spent only on what no unrated node
    /// serves: the unrated archive is tried first; a read only the rated node
    /// serves goes to it while its budget lasts, then waits for its window
    /// (a paced stream: the admission says the set is only rate-spent).
    #[test]
    fn a_node_takes_no_more_than_its_rate() {
        let pool = EndpointPool::from_specs(
            [
                node("https://official.example", StateDepth::Latest, 1, Some(2)),
                node("https://archive.example", StateDepth::Archive, 1, None),
            ],
            Scheme::Http,
            PoolPolicy::default(),
        )
        .unwrap();
        let now = now_ms();
        assert_eq!(
            pool.admit_for(now, &[], StateRead::None).indices,
            [1, 0],
            "the unrated node first, the scarce minute last"
        );
        assert!(pool.reserve_attempt(0, 1, now));
        assert!(pool.reserve_attempt(0, 1, now), "a minute budget allows its burst");
        assert_eq!(
            pool.admit_for(now, &[], StateRead::None).indices,
            [1],
            "spent: only the other node"
        );
        assert!(pool.spent_for(0, now).is_some_and(|wait| wait <= RATE_WINDOW_MS));
        assert!(
            pool.admit_for(now + RATE_WINDOW_MS + 1, &[], StateRead::None)
                .indices
                .contains(&0),
            "the window frees it"
        );
    }

    /// Law: a node whose rate window is spent is waited for as a rate wait, never reported as not served.
    #[test]
    fn a_spent_rated_node_is_waited_for() {
        let alone = EndpointPool::from_specs(
            [node("https://official.example", StateDepth::Latest, 1, Some(1))],
            Scheme::Http,
            PoolPolicy::default(),
        )
        .unwrap();
        assert!(alone.reserve_attempt(0, 1, now_ms()));
        let waiting = alone.admit_for(now_ms(), &[], StateRead::None);
        assert!(
            waiting.indices.is_empty()
                && waiting.retry_after_ms > 0
                && waiting.retry_after_ms <= RATE_WINDOW_MS
        );
        assert!(
            waiting.rate_spent,
            "only rate-spent: the request waits for the window instead of failing"
        );
    }

    /// Law: a body's calls count against the rolling minute, so five twenty-call bodies spend a
    /// hundred-call minute and a sixth waits for the oldest body to leave it.
    #[test]
    fn a_batch_spends_its_calls_of_the_minute_not_one_body() {
        let pool = EndpointPool::from_specs(
            [node("https://one.example", StateDepth::Archive, 20, Some(100))],
            Scheme::Http,
            PoolPolicy::default(),
        )
        .expect("one endpoint");
        let now = now_ms();
        for body in 0..5 {
            assert!(pool.reserve_attempt(0, 20, now), "body {body} is within the minute");
            if body < 4 {
                assert_eq!(pool.spent_for(0, now), None, "body {body} leaves room");
            }
        }
        assert!(!pool.reserve_attempt(0, 1, now), "a sixth body has no room");
        assert!(
            pool.spent_for(0, now).is_some(),
            "five twenty-call bodies spend a hundred-call minute"
        );
    }

    /// Law: when a node publishes a per-second limit, its calls take evenly spaced seconds slots
    /// inside the minute (25 a second is one slot every 40 ms; a three-call body takes 120 ms), so a
    /// per-second provider limit is never met with a burst. A node with no per-second row keeps its
    /// rolling-minute burst, so boot probes of a few calls are not refused.
    #[test]
    fn a_second_limit_is_spaced_at_its_published_rate() {
        let spec = EndpointSpec {
            rate_per_minute: Some(1500),
            rate_per_second: Some(25),
            ..node("https://one.example", StateDepth::Archive, 20, None)
        };
        let pool = EndpointPool::from_specs([spec], Scheme::Http, PoolPolicy::default()).expect("one endpoint");
        let now = now_ms();
        let gap = second_gap_ms(25);
        assert_eq!(gap, 40);
        assert!(pool.reserve_attempt(0, 3, now), "a three-call body fits its spaced slots");
        assert_eq!(pool.spent_for_items(0, now, 1), Some(3 * gap));
        assert!(!pool.reserve_attempt(0, 1, now), "no burst inside the body's slots");
        let next = now + 3 * gap;
        assert!(!pool.reserve_attempt(0, 3, next - 1));
        assert!(pool.reserve_attempt(0, 3, next));
        assert!(!pool.reserve_attempt(0, 26, next + 3 * gap), "a body wider than the second cannot fit");
        assert_eq!(pool.snapshot()[0].items, 6);
    }

    /// The HyperEVM set as deployed (config/units/hyperevm/host.example.toml): the official node, the
    /// only one serving system transactions, at 100 calls a minute; the archive at 1,500 a minute paced
    /// 25 a second.
    fn paced_hyperevm() -> EndpointPool {
        let official = EndpointSpec {
            roles: ["system_txs".to_string()].into(),
            ..node("https://official.example", StateDepth::Latest, 20, Some(100))
        };
        let archive = EndpointSpec {
            rate_per_minute: Some(1500),
            rate_per_second: Some(25),
            ..node("https://archive.example", StateDepth::Archive, 3, None)
        };
        EndpointPool::from_specs([official, archive], Scheme::Http, PoolPolicy::default()).unwrap()
    }

    /// Law (2026-12-17, V's follow 60-120 s late): a rated node that is only waiting for its next paced
    /// slot keeps its rank. While it has the most of its minute left, a read waits for its slot (a paced
    /// wait, not a failure) and is never sent to a node with less of its minute left; a read only the
    /// other node serves goes to it at once; once the slot is open the paced node is first. Measured
    /// before: the official node at its 100 calls a minute for 42 h, the archive at 31 of its 1,500,
    /// every read sent inside the archive's 40 ms slot gap spilled onto the official node, and the
    /// follow's system-transaction bodies waited about a minute for room.
    #[test]
    fn a_paced_node_with_most_of_its_minute_left_is_waited_for_not_spilled_over() {
        let pool = paced_hyperevm();
        let now = now_ms();
        assert!(pool.reserve_attempt(0, 61, now), "a window's system transactions on the official node");
        assert!(pool.reserve_attempt(1, 3, now), "one three-call body on the archive: its next slot is 120 ms off");
        let admission = pool.admit(now, &[]);
        assert!(admission.indices.is_empty() && admission.rate_spent && !admission.degraded, "a paced wait: {admission:?}");
        assert_eq!(admission.retry_after_ms, 120);
        assert_eq!(pool.admit(now, &["system_txs"]).indices, vec![0], "what only the official node serves goes at once");
        assert_eq!(pool.admit(now + 120, &[]).indices, vec![1, 0], "its slot open: the archive first");
        pool.record_failure(1, now + 120);
        assert_eq!(pool.admit(now + 120, &[]).indices, vec![0], "a cooling archive fails over to the official node");
    }

    /// One attempt per endpoint asked, each served by the endpoint's index.
    struct Where(std::sync::Mutex<Vec<usize>>);

    impl Attempt for Where {
        type Output = usize;
        type Fault = &'static str;

        async fn attempt(&self, index: usize) -> AttemptOutcome<usize, &'static str> {
            self.0.lock().unwrap().push(index);
            AttemptOutcome::Served(index)
        }
    }

    /// Law (the executor's side of the same): a read is sent to the archive after its slot, never to
    /// the official node it had room on; losing a node's slot to a concurrent caller sends nothing to
    /// the next node, the call is admitted again.
    #[test]
    fn a_read_waits_for_the_paced_node_rather_than_spend_the_scarce_one() {
        let pool = paced_hyperevm();
        let now = now_ms();
        assert!(pool.reserve_attempt(0, 61, now) && pool.reserve_attempt(1, 3, now));
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let asked = Where(std::sync::Mutex::default());
        let served = runtime.block_on(pool.execute(&asked, &[])).expect("served after the slot");
        assert_eq!((served.index, asked.0.lock().unwrap().clone()), (1, vec![1]));

        let mut trial = Trial { weight: 1, attempts: 0, sent: false, last: None };
        assert!(pool.reserve_attempt(1, 3, now_ms() + 1_000), "a concurrent caller takes the archive's next slots");
        let lost = runtime.block_on(pool.try_round_weighted(&asked, &[1, 0], &mut trial));
        assert!(lost.is_none() && !trial.sent, "nothing sent this round");
        assert_eq!(asked.0.lock().unwrap().clone(), vec![1], "the official node was not asked");
    }

    #[test]
    fn a_spent_window_is_a_wait_never_not_served() {
        let alone = EndpointPool::from_specs(
            [node(
                "https://official.example",
                StateDepth::Latest,
                1,
                Some(1),
            )],
            Scheme::Http,
            PoolPolicy::default(),
        )
        .unwrap();
        let now = now_ms();
        assert_eq!(
            alone.next_ready(now, &[]),
            (now, Wait::Cooldown),
            "ready now: nothing to wait for"
        );
        assert!(alone.reserve_attempt(0, 1, now));
        let (at, cause) = alone.next_ready(now, &[]);
        assert_eq!(cause, Wait::RateWindow);
        assert!(at > now && at <= now + RATE_WINDOW_MS + 1_000);
        let spent = crate::Error::PoolCooling {
            retry_after_ms: 1_500,
            cause: Wait::RateWindow,
        };
        assert_eq!(
            spent.to_string(),
            "every node serving it has spent its rate window; next free in 1500 ms"
        );
        let cooling = crate::Error::PoolCooling {
            retry_after_ms: 1_500,
            cause: Wait::Cooldown,
        };
        assert_eq!(
            cooling.to_string(),
            "every endpoint is cooling; retry in 1500 ms"
        );
        let cooled: PoolError<crate::Error> = PoolError::Cooling {
            retry_after_ms: 1_500,
            cause: Wait::RateWindow,
        };
        assert_eq!(cooled.to_string(), spent.to_string());
        assert!(
            !spent.to_string().contains("serves it:"),
            "a wait is never worded as not served"
        );
    }

    /// Law: a body is cut to the narrowest cap of the nodes that may answer
    /// it: a set where one eligible node takes no batch sends one call per
    /// body, while a read only the batching node serves is cut to its cap.
    #[test]
    fn a_body_fits_every_node_that_may_answer_it() {
        let pool = EndpointPool::from_specs(
            [
                node("https://official.example", StateDepth::Latest, 1, Some(100)),
                node("https://reth.example", StateDepth::Archive, 2_000, None),
            ],
            Scheme::Http,
            PoolPolicy::default(),
        )
        .unwrap();
        assert_eq!(pool.batch_cap(&[], StateRead::Latest), 1);
        assert_eq!(pool.batch_cap(&[], StateRead::At(5)), 2_000);
        assert_eq!(hyperevm().batch_cap(&[], StateRead::None), 1);
    }

    /// Admission and reservation together spend a rated node no further than its rate even when several
    /// callers race for the same last units; a failed reservation changes nothing.
    #[test]
    fn rate_reservation_is_atomic_and_charges_every_batch_item() {
        let pool = EndpointPool::from_specs(
            [node("https://one.example", StateDepth::Archive, 20, Some(5))],
            Scheme::Http,
            PoolPolicy::default(),
        )
        .expect("one endpoint");
        let now = now_ms();
        std::thread::scope(|s| {
            let handles: Vec<_> = (0..16)
                .map(|_| {
                    let pool = &pool;
                    s.spawn(move || pool.reserve_attempt(0, 1, now))
                })
                .collect();
            let won = handles
                .into_iter()
                .map(|h| h.join().expect("thread"))
                .filter(|x| *x)
                .count();
            assert_eq!(won, 5, "exactly the five free units are reserved");
        });
        let snap = pool.snapshot();
        assert_eq!(snap[0].attempts, 5, "five racing callers reserve the five units: {snap:?}");
        assert_eq!(snap[0].items, 5);
        assert!(!pool.reserve_attempt(0, 3, now));
        assert_eq!(pool.snapshot()[0].attempts, 5, "a lost reservation counts nothing");
        assert!(pool.reserve_attempt(0, 5, now + RATE_WINDOW_MS + 1));
        assert_eq!(pool.snapshot()[0].items, 10);
    }

    /// A weighted batch is admitted only where all its calls fit, and spent_for_items names when enough
    /// of the oldest calls expire to make room for the whole batch.
    #[test]
    fn a_weighted_admission_waits_for_all_the_batchs_calls() {
        let pool = EndpointPool::from_specs(
            [node("https://one.example", StateDepth::Archive, 20, Some(10))],
            Scheme::Http,
            PoolPolicy::default(),
        )
        .expect("one endpoint");
        let now = now_ms();
        assert!(pool.reserve_attempt(0, 6, now));
        assert!(pool.reserve_attempt(0, 2, now));
        assert!(pool.admit_for_weighted(now, &[], StateRead::None, 3).indices.is_empty());
        assert!(!pool.admit_for_weighted(now, &[], StateRead::None, 2).indices.is_empty());
        assert!(!pool.reserve_attempt(0, 3, now));
        let wait = pool.spent_for_items(0, now, 3).expect("a wait");
        assert!((RATE_WINDOW_MS - 1..=RATE_WINDOW_MS).contains(&wait), "wait {wait}");
        assert!(pool.reserve_attempt(0, 3, now + wait + 1));
        assert_eq!(pool.snapshot()[0].items, 11);
    }

    /// A conflicting duplicate URL is refused for every attribute, and an identical one is dropped silently.
    #[test]
    fn a_duplicate_endpoint_must_match_every_attribute() {
        let base = node("https://one.example", StateDepth::Archive, 1, Some(10));
        let build = |specs: Vec<EndpointSpec>| {
            EndpointPool::from_specs(specs, Scheme::Http, PoolPolicy::default())
        };
        assert!(build(vec![base.clone(), base.clone()]).is_ok());
        for mutate in [
            |s: &mut EndpointSpec| s.state = StateDepth::Latest,
            |s: &mut EndpointSpec| s.batch_max = 7,
            |s: &mut EndpointSpec| s.rate_per_minute = Some(99),
            |s: &mut EndpointSpec| s.rate_per_second = Some(99),
        ] {
            let mut other = base.clone();
            mutate(&mut other);
            assert!(matches!(
                build(vec![base.clone(), other]),
                Err(crate::Error::ConflictingEndpointAttributes { .. })
            ));
        }
    }

    /// A cooling pool lets one concurrent caller take the emergency probe; the rest see the spacing.
    #[test]
    fn the_emergency_probe_is_a_single_claim() {
        let pool = EndpointPool::from_specs(
            [node("https://one.example", StateDepth::Archive, 1, Some(100))],
            Scheme::Http,
            PoolPolicy::default(),
        )
        .expect("one endpoint");
        let now = now_ms();
        pool.record_failure(0, now);
        let probe_at = now + 5_000;
        let got: Vec<bool> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..16)
                .map(|_| {
                    let pool = &pool;
                    s.spawn(move || pool.emergency_probe_for(probe_at, &[], StateRead::None).is_some())
                })
                .collect();
            handles.into_iter().map(|h| h.join().expect("thread")).collect()
        });
        assert_eq!(got.iter().filter(|x| **x).count(), 1, "{got:?}");
    }
}
