//! `fork-source` — the forwarder between an anvil and its fork source.
//!
//! Why this exists
//! ---------------
//! A fork-mode anvil reads every address it has not touched yet from its fork
//! source, one JSON-RPC request per fact. anvil gives that request `--timeout`
//! (45 s by default) and retries it only when the source answers HTTP 429 or
//! 503 — never when it does not answer at all (foundry 1.8.6 builds its fork
//! provider on alloy's `RateLimitRetryPolicy`; a timeout is a custom
//! transport error and is not retryable). While the request is outstanding
//! the node serves nothing and mines nothing.
//!
//! Measured 2026-11-25 12:31:57Z on chain 999: one account read the public
//! source did not answer failed after exactly 45 s as `Internal error: failed
//! to get account`, the caller's deployment simulation aborted on it, the
//! next read of the same address took another 45 s, and V produced no block
//! in either window. The same source answered 150 of 150 reads on fresh
//! connections (p50 245 ms, p99 481 ms).
//!
//! What it does
//! ------------
//! It gives each request several bounded attempts instead of one long one,
//! each on a fresh connection, to the node the chain's multiplexer admits
//! (`diorama_anvil::EndpointPool`, the one set of nodes the chain reads
//! through): every forwarded read is a state read at the fork's pin, so only
//! a node that serves state at that depth is ever asked (a latest-only node
//! in the set never is), within its own rate row. A need no node of the set
//! serves is refused at start. A request nobody answered comes back as HTTP
//! 503 — the one refusal anvil's own retry layer does retry — so the caller
//! sees an error only when every admitted node has been tried several times
//! over.
//!
//! It forwards bodies verbatim and holds no state: an answer is the
//! source's, byte for byte, and an HTTP 200 carrying a JSON-RPC error is an
//! answer too. Every fork source of an instance must therefore serve pinned
//! state; the forwarder cannot tell an archive from an endpoint that answers
//! every block with its latest state.
use crate::engine::ShellFault;
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use diorama_config::ForkSourceSection;
use diorama_anvil::{EndpointPool, StateRead};
use std::sync::Arc;
use std::time::Duration;

/// The requests that read one fact by its id. A source answers them in
/// hundreds of milliseconds or not at all, so they get short attempts.
const POINT_READS: [&str; 16] = [
    "eth_getBalance",
    "eth_getTransactionCount",
    "eth_getCode",
    "eth_getStorageAt",
    "eth_getProof",
    "eth_getAccount",
    "eth_getAccountInfo",
    "eth_getBlockByNumber",
    "eth_getBlockByHash",
    "eth_getTransactionByHash",
    "eth_getTransactionReceipt",
    "eth_getBlockReceipts",
    "eth_blockNumber",
    "eth_chainId",
    "eth_gasPrice",
    "net_version",
];

struct Forwarder {
    /// The chain's node set, as its multiplexer admits them.
    pool: EndpointPool,
    /// The state every forwarded read asks: the fork's pin (before one is
    /// set, an archive read of unknown depth).
    read: StateRead,
    section: ForkSourceSection,
    client: reqwest::Client,
}

/// The per-attempt budgets a request gets: a single point read's short
/// attempts, or the longer ones of everything else (a batch included).
fn budgets<'a>(section: &'a ForkSourceSection, body: &[u8]) -> &'a [u64] {
    #[derive(serde::Deserialize)]
    struct Peek {
        method: String,
    }
    match serde_json::from_slice::<Peek>(body) {
        Ok(peek) if POINT_READS.contains(&peek.method.as_str()) => &section.point_read_timeouts_ms,
        _ => &section.other_timeouts_ms,
    }
}

/// What a request asks, for its log lines (its method, a batch's size, or
/// `?`), and the calls it carries. Pure.
fn asked(body: &[u8]) -> (String, u64) {
    match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(serde_json::Value::Array(calls)) => (format!("batch of {}", calls.len()), calls.len() as u64),
        Ok(call) => (call.get("method").and_then(serde_json::Value::as_str).unwrap_or("?").to_owned(), 1),
        Err(_) => ("?".to_owned(), 1),
    }
}

/// Whether an HTTP answer means "ask again elsewhere": the source refused for
/// load (429) or failed on its side (5xx). Anything else is its answer.
fn try_elsewhere(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

impl Forwarder {
    async fn attempt(&self, url: &str, body: Bytes, budget: Duration) -> Result<(StatusCode, Bytes, Option<u64>), String> {
        let response = self
            .client
            .post(url)
            .header(header::CONTENT_TYPE, "application/json")
            .timeout(budget)
            .body(body)
            .send()
            .await
            .map_err(describe)?;
        let status = response.status();
        let retry_after = diorama_anvil::retry_after_ms(
            response.headers().get(header::RETRY_AFTER).and_then(|value| value.to_str().ok()),
        );
        let bytes = response.bytes().await.map_err(describe)?;
        Ok((status, bytes, retry_after))
    }

    /// One fetch's DEBUG line (method, source, duration, outcome), and a
    /// WARN when it took over `slow_fetch_ms`: anvil serves and mines
    /// nothing while a fork read is outstanding, so a stall names its cause
    /// here. Pure but for the log.
    fn timed(&self, method: &str, source: &str, took: Duration, fetched: &Result<(StatusCode, Bytes, Option<u64>), String>) {
        let outcome = match fetched {
            Ok((status, _, _)) => format!("HTTP {}", status.as_u16()),
            Err(fault) => fault.clone(),
        };
        let ms = u64::try_from(took.as_millis()).unwrap_or(u64::MAX);
        tracing::debug!(method, source, ms, outcome, "fork source: fetched");
        if ms > self.section.slow_fetch_ms {
            tracing::warn!(method, source, ms, outcome, slow_ms = self.section.slow_fetch_ms, "fork source: a fetch was slow");
        }
    }

    /// Wait, inside one attempt's budget, for a node serving the fork's state to admit and reserve `calls`,
    /// then return its index and URL. A cooling or paced node is waited for rather than turned into an
    /// immediate 503, so a single 429 cools the endpoint for its cooldown and the retry succeeds. The bool
    /// of the error is whether another attempt is worth making (the budget ran out) or no node serves the
    /// read at all.
    async fn reserve_within(&self, calls: u64, budget: Duration) -> Result<(usize, String), (String, bool)> {
        let deadline = std::time::Instant::now() + budget;
        loop {
            let admission = self.pool.admit_for_weighted(diorama_anvil::now_ms(), &[], self.read, calls);
            if admission.indices.is_empty() {
                if admission.retry_after_ms == 0 {
                    return Err(("no node serving the fork's state is admitted".to_owned(), false));
                }
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err((format!("no node serving the fork's state was admitted within {} ms", budget.as_millis()), true));
                }
                let wait = admission.retry_after_ms.min(u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX)).max(1);
                tokio::time::sleep(Duration::from_millis(wait)).await;
                continue;
            }
            let mut next_wait: Option<u64> = None;
            for &index in &admission.indices {
                if self.pool.reserve_attempt(index, calls, diorama_anvil::now_ms()) {
                    return Ok((index, self.pool.url(index).to_owned()));
                }
                if let Some(wait) = self.pool.spent_for_items(index, diorama_anvil::now_ms(), calls) {
                    next_wait = Some(next_wait.map_or(wait, |current: u64| current.min(wait)));
                }
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err((format!("no node serving the fork's state had room for {calls} calls"), true));
            }
            let wait = next_wait.unwrap_or(1).min(u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX)).max(1);
            tokio::time::sleep(Duration::from_millis(wait)).await;
        }
    }

    /// A failed fetch into the pool's health: a 429/503 is the provider's
    /// own rate refusal (the pool learns the node's pace from it), anything
    /// else a fault. The fault's text for the forwarder's answer.
    fn record_fault(&self, index: usize, sent_ms: u64, host: &str, fault: Result<(StatusCode, Bytes, Option<u64>), String>) -> String {
        let now = diorama_anvil::now_ms();
        match fault {
            Ok((status, _, retry_after)) if diorama_anvil::is_rate_refusal(status.as_u16()) => {
                self.pool.record_throttle(index, sent_ms, retry_after, now);
                format!("{host} answered HTTP {status}")
            }
            Ok((status, _, _)) => {
                self.pool.record_failure(index, now);
                format!("{host} answered HTTP {status}")
            }
            Err(e) => {
                self.pool.record_failure(index, now);
                format!("{host}: {e}")
            }
        }
    }

    async fn forward(&self, body: Bytes) -> Response {
        let mut last = String::from("no attempt was made");
        let (method, calls) = asked(&body);
        let calls = calls.max(1);
        for (attempt, budget_ms) in budgets(&self.section, &body).iter().enumerate() {
            let budget = Duration::from_millis(*budget_ms);
            let attempt_started = std::time::Instant::now();
            let (index, url) = match self.reserve_within(calls, budget).await {
                Ok(found) => found,
                Err((fault, retry)) => {
                    last = fault;
                    tracing::warn!(attempt = attempt + 1, budget_ms, fault = %last, "fork source: an attempt failed");
                    if retry {
                        continue;
                    }
                    break;
                }
            };
            let host = diorama_anvil::endpoint_host(&url).to_owned();
            let remaining = budget.saturating_sub(attempt_started.elapsed()).max(Duration::from_millis(1));
            let started = std::time::Instant::now();
            let sent_ms = diorama_anvil::now_ms();
            let fetched = self.attempt(&url, body.clone(), remaining).await;
            self.timed(&method, &host, started.elapsed(), &fetched);
            match fetched {
                Ok((status, bytes, _)) if !try_elsewhere(status) => {
                    self.pool.record_answer(index, sent_ms, diorama_anvil::now_ms());
                    if attempt > 0 {
                        // The failed attempts are in the pool's `endpoint minute` line.
                        tracing::trace!(source = %host, attempt = attempt + 1, "fork source: answered on a retry");
                    }
                    return (status, [(header::CONTENT_TYPE, "application/json")], bytes).into_response();
                }
                fault => last = self.record_fault(index, sent_ms, &host, fault),
            }
            tracing::trace!(attempt = attempt + 1, budget_ms, fault = %last, "fork source: an attempt failed");
        }
        // Every attempt failed: anvil is refused this read, the forwarder's one
        // WARN (the per-endpoint counts are in the pool's `endpoint minute`).
        tracing::warn!(method = %method, fault = %last, "fork source: no source answered");
        // 503 is the one refusal anvil's own retry layer retries.
        (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("fork source: no source answered ({last})"),
        )
            .into_response()
    }
}

/// A transport fault without its URL (the URL can carry a key).
fn describe(error: reqwest::Error) -> String {
    if error.is_timeout() {
        "no answer inside the attempt's budget".to_owned()
    } else if error.is_connect() {
        "could not connect".to_owned()
    } else {
        error.without_url().to_string()
    }
}

async fn forward(State(forwarder): State<Arc<Forwarder>>, body: Bytes) -> Response {
    forwarder.forward(body).await
}

/// `GET /metrics`: each fork source's requests, calls and faults, as every
/// process exports its upstreams (`diorama_anvil::render_upstream`).
async fn metrics(State(forwarder): State<Arc<Forwarder>>) -> String {
    let mut out = String::new();
    diorama_anvil::render_upstream_headers(&mut out);
    diorama_anvil::render_upstream(&mut out, "fork", &forwarder.pool);
    out
}

/// The upstream client. HTTP/1 only, on purpose: a request that timed out
/// must not leave its connection behind for the retry to reuse (HTTP/1 drops
/// it; a multiplexed connection would carry the next stream too).
fn client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .http1_only()
        .connect_timeout(Duration::from_secs(3))
        .pool_idle_timeout(Duration::from_secs(30))
        .build()
}

/// Each rated node's rows as this pool paces them, for the start line (host
/// only: the URL can carry a key). Pure.
fn rate_rows(specs: &[diorama_anvil::EndpointSpec]) -> Vec<String> {
    specs
        .iter()
        .filter(|spec| spec.rate_per_minute.is_some() || spec.rate_per_second.is_some())
        .map(|spec| format!("{} {:?}/min {:?}/s", diorama_anvil::endpoint_host(&spec.url), spec.rate_per_minute, spec.rate_per_second))
        .collect()
}

/// Serve the forwarder for the instance at `config` until the process ends.
pub async fn run<E>(config: &std::path::Path) -> Result<(), E>
where
    E: From<ShellFault> + From<diorama_config::ConfigError>,
{
    let (instance, _unresolved) = diorama_config::Unit::inspect(config)?;
    let fault = |what: &'static str, detail: String| {
        E::from(ShellFault::Io {
            what,
            path: config.display().to_string(),
            source: std::io::Error::other(detail),
        })
    };
    let section = instance
        .engine
        .as_ref()
        .map(|engine| engine.fork_source.clone())
        .ok_or_else(|| fault("fork source", "the unit has no [engine]".to_owned()))?;
    let urls = instance.fork_upstreams();
    if urls.is_empty() {
        return Err(fault("fork source", "the unit names no fork source ([chain] fork)".to_owned()));
    }
    // A node the engine reads too carries only the forwarder's part of its
    // rate rows: both pods leave on one IP and pace their own pools.
    let specs = instance.spender_specs(&urls, diorama_config::Spender::ForkSource);
    let rates = rate_rows(&specs);
    let pool = EndpointPool::from_specs(specs, diorama_anvil::Scheme::Http, instance.endpoint_policy())
        .map_err(|e| fault("fork source nodes", e.to_string()))?;
    let read = instance.fork_read();
    pool.require("the fork source", &[], read).map_err(|e| fault("fork source nodes", e.to_string()))?;
    let client = client().map_err(|e| fault("fork source http client", e.to_string()))?;
    let addr = format!("{}:{}", section.addr, section.port);
    tracing::info!(
        nodes = ?urls.iter().map(|u| diorama_anvil::endpoint_host(u).to_owned()).collect::<Vec<_>>(),
        read = ?read,
        rates = ?rates,
        point_read_timeouts_ms = ?section.point_read_timeouts_ms,
        other_timeouts_ms = ?section.other_timeouts_ms,
        "fork source starting"
    );
    let forwarder = Arc::new(Forwarder {
        pool,
        read,
        section,
        client,
    });
    let router = Router::new()
        .route("/", post(forward))
        .route("/healthz", get(|| async { "ok" }))
        .route("/metrics", get(metrics))
        .layer(DefaultBodyLimit::max(16 * 1024 * 1024))
        .with_state(forwarder);
    let stop = diorama_config::boot::shutdown_signal();
    let stop = (stop, crate::engine::FORWARDER_DRAIN);
    crate::engine::serve_router_until("fork source", diorama_config::served::Requests::Forward, addr, router, stop).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn section() -> ForkSourceSection {
        ForkSourceSection {
            addr: "127.0.0.1".into(),
            port: 0,
            point_read_timeouts_ms: vec![4000, 5000, 6000],
            other_timeouts_ms: vec![9000, 9000],
            slow_fetch_ms: 1000,
            rate_share_percent: 40,
        }
    }

    /// A single point read gets the short attempts; a log range, a batch or
    /// anything unparseable gets the long ones (slow and right is an answer).
    #[test]
    fn a_point_read_gets_short_attempts_and_everything_else_long_ones() {
        let s = section();
        let read = br#"{"jsonrpc":"2.0","id":1,"method":"eth_getBalance","params":["0x00",{"blockHash":"0x01"}]}"#;
        assert_eq!(budgets(&s, read), &[4000, 5000, 6000]);
        let logs = br#"{"jsonrpc":"2.0","id":1,"method":"eth_getLogs","params":[{}]}"#;
        assert_eq!(budgets(&s, logs), &[9000, 9000]);
        let batch = br#"[{"jsonrpc":"2.0","id":1,"method":"eth_getBalance","params":[]}]"#;
        assert_eq!(budgets(&s, batch), &[9000, 9000]);
        assert_eq!(budgets(&s, b"not json"), &[9000, 9000]);
    }

    /// Every attempt list ends before anvil stops waiting (20 s in the
    /// manifests), so the node hears an answer or a 503, never its own timeout.
    #[test]
    fn the_attempts_end_before_anvil_stops_waiting() {
        let s = section();
        assert!(s.point_read_timeouts_ms.iter().sum::<u64>() < 20_000);
        assert!(s.other_timeouts_ms.iter().sum::<u64>() < 20_000);
    }

    /// A source's load refusal or failure is "ask elsewhere"; a 200 (a
    /// JSON-RPC error included) and a 4xx are its answer.
    #[test]
    fn only_load_refusals_and_server_faults_are_tried_elsewhere() {
        assert!(try_elsewhere(StatusCode::TOO_MANY_REQUESTS));
        assert!(try_elsewhere(StatusCode::BAD_GATEWAY));
        assert!(try_elsewhere(StatusCode::GATEWAY_TIMEOUT));
        assert!(!try_elsewhere(StatusCode::OK));
        assert!(!try_elsewhere(StatusCode::BAD_REQUEST));
        assert!(!try_elsewhere(StatusCode::NOT_FOUND));
    }

    /// The log lines a closure writes, as text (a fmt subscriber at DEBUG,
    /// for this thread only).
    struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A DEBUG subscriber writing nowhere, for this thread: a test that
    /// drives the forwarder without one would cache its log callsites as
    /// disabled for the whole process, and the log law beside it would read
    /// nothing.
    fn debug_sink() -> tracing::subscriber::DefaultGuard {
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(std::io::sink)
            .finish();
        tracing::subscriber::set_default(subscriber)
    }

    /// A source answering `eth_getBalance` after `delay_ms`, and the
    /// forwarder in front of it.
    async fn forwarder_over(delay_ms: u64) -> Forwarder {
        let source = Router::new().route("/", post(move || async move {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            r#"{"jsonrpc":"2.0","id":1,"result":"0x1"}"#
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, source).await });
        Forwarder {
            pool: EndpointPool::new(&[url], diorama_anvil::Scheme::Http, diorama_anvil::PoolPolicy::default()).unwrap(),
            read: StateRead::At(100),
            section: section(),
            client: client().unwrap(),
        }
    }

    /// Law: the forwarder counts each source's bodies and the calls they
    /// carried (a batch array's items), in the upstream series every process
    /// exports.
    #[tokio::test]
    async fn each_source_counts_its_bodies_and_their_calls() {
        let _logs = debug_sink();
        let forwarder = Arc::new(forwarder_over(0).await);
        let one = Bytes::from_static(br#"{"jsonrpc":"2.0","id":1,"method":"eth_getBalance","params":["0x00","latest"]}"#);
        let batch = Bytes::from_static(br#"[{"jsonrpc":"2.0","id":1,"method":"eth_chainId","params":[]},{"jsonrpc":"2.0","id":2,"method":"eth_chainId","params":[]},{"jsonrpc":"2.0","id":3,"method":"eth_chainId","params":[]}]"#);
        forwarder.forward(one).await;
        forwarder.forward(batch).await;
        let out = metrics(State(forwarder)).await;
        assert!(out.contains(r#"diorama_upstream_requests_total{upstream="fork",endpoint="#) && out.contains(r#"index="0"} 2"#), "{out}");
        assert!(out.contains(r#"diorama_upstream_calls_total{upstream="fork""#) && out.contains(r#"index="0"} 4"#), "{out}");
    }

    /// Law: every fetch is a DEBUG line naming its method, source, duration
    /// and outcome, and one over `slow_fetch_ms` (1 s) is also a WARN with
    /// its method and duration, so the next stall of a fork names its cause:
    /// a source answering in 1.2 s yields the WARN, one answering at once
    /// only the DEBUG line.
    #[tokio::test]
    async fn a_slow_upstream_fetch_is_a_warn_naming_its_method_and_duration() {
        let written = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&written);
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(move || Captured(std::sync::Arc::clone(&sink)))
            .finish();
        let _scope = tracing::subscriber::set_default(subscriber);
        // Another test may have met the same callsites with no subscriber,
        // and their interest is cached process-wide.
        tracing::callsite::rebuild_interest_cache();
        let read = Bytes::from_static(br#"{"jsonrpc":"2.0","id":1,"method":"eth_getBalance","params":["0x00","latest"]}"#);
        let text = || String::from_utf8(written.lock().unwrap().clone()).unwrap();

        forwarder_over(0).await.forward(read.clone()).await;
        assert!(text().contains("fork source: fetched method=\"eth_getBalance\" source=\"127.0.0.1\""), "{}", text());
        assert!(!text().contains("WARN"), "a fast fetch is no WARN: {}", text());

        forwarder_over(1200).await.forward(read).await;
        let warn = text().lines().find(|l| l.contains("WARN")).map(str::to_owned).unwrap_or_default();
        assert!(warn.contains("fork source: a fetch was slow") && warn.contains("method=\"eth_getBalance\""), "{warn}");
        let ms: u64 = warn.split("ms=").nth(1).and_then(|r| r.split(' ').next()).and_then(|n| n.parse().ok()).unwrap_or(0);
        assert!((1200..4000).contains(&ms), "its duration, {ms} ms: {warn}");
        assert!(warn.contains("outcome=\"HTTP 200\""), "{warn}");
    }

    /// Law: the fork is read only from a node that serves state at its pin:
    /// in a set of a latest-only node and an archive, every attempt goes to
    /// the archive, and a set with no such node is refused at start.
    #[tokio::test]
    async fn the_fork_reads_only_from_a_node_serving_its_pin() {
        let _logs = debug_sink();
        let (latest_url, latest_hits) = counting_source().await;
        let (archive_url, archive_hits) = counting_source().await;
        let latest = diorama_anvil::EndpointSpec { state: diorama_anvil::StateDepth::Latest, ..diorama_anvil::EndpointSpec::url(latest_url.clone()) };
        let archive = diorama_anvil::EndpointSpec { state: diorama_anvil::StateDepth::Archive, ..diorama_anvil::EndpointSpec::url(archive_url) };
        let forwarder = Forwarder {
            pool: EndpointPool::from_specs([latest.clone(), archive], diorama_anvil::Scheme::Http, diorama_anvil::PoolPolicy::default()).unwrap(),
            read: StateRead::At(53_780_515),
            section: section(),
            client: client().unwrap(),
        };
        let read = Bytes::from_static(br#"{"jsonrpc":"2.0","id":1,"method":"eth_getStorageAt","params":["0x00","0x0","0x334a0a3"]}"#);
        for _ in 0..5 {
            forwarder.forward(read.clone()).await;
        }
        assert_eq!(latest_hits.load(std::sync::atomic::Ordering::Relaxed), 0, "a latest-only node is never asked");
        assert_eq!(archive_hits.load(std::sync::atomic::Ordering::Relaxed), 5);
        let alone = EndpointPool::from_specs([latest], diorama_anvil::Scheme::Http, diorama_anvil::PoolPolicy::default()).unwrap();
        assert!(alone.require("the fork source", &[], StateRead::At(53_780_515)).is_err());
    }

    /// Law: a 429 cools a rated fork source for its cooldown and the forwarder
    /// waits out both the cooldown and the node's paced slot inside the attempt's
    /// budget, then retries and returns the source's answer; one load refusal
    /// never becomes an immediate 503 to anvil.
    #[tokio::test]
    async fn a_load_refusal_is_waited_out_not_turned_into_an_immediate_503() {
        let _logs = debug_sink();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&hits);
        let source = Router::new().route("/", post(move || {
            let counter = std::sync::Arc::clone(&counter);
            async move {
                if counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                    (StatusCode::TOO_MANY_REQUESTS, "slow down")
                } else {
                    (StatusCode::OK, r#"{"jsonrpc":"2.0","id":1,"result":"0x1"}"#)
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, source).await });
        let spec = diorama_anvil::EndpointSpec {
            rate_per_minute: Some(600),
            rate_per_second: Some(10),
            ..diorama_anvil::EndpointSpec::url(url)
        };
        let policy = diorama_anvil::PoolPolicy {
            cooldown_base_ms: 50,
            cooldown_max_ms: 100,
            ..diorama_anvil::PoolPolicy::default()
        };
        let forwarder = Forwarder {
            pool: EndpointPool::from_specs([spec], diorama_anvil::Scheme::Http, policy).unwrap(),
            read: StateRead::At(100),
            section: section(),
            client: client().unwrap(),
        };
        let read = Bytes::from_static(br#"{"jsonrpc":"2.0","id":1,"method":"eth_getBalance","params":["0x00","latest"]}"#);
        let started = std::time::Instant::now();
        let response = forwarder.forward(read).await;
        assert_eq!(response.status(), StatusCode::OK, "the retry answers after the wait");
        assert_eq!(hits.load(std::sync::atomic::Ordering::Relaxed), 2);
        assert!(started.elapsed() >= Duration::from_millis(90), "the cooldown and paced slot were waited out: {:?}", started.elapsed());
    }

    /// A source answering every read and counting them.
    async fn counting_source() -> (String, Arc<std::sync::atomic::AtomicU64>) {
        let hits = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let count = Arc::clone(&hits);
        let source = Router::new().route("/", post(move || {
            let count = Arc::clone(&count);
            async move {
                count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                r#"{"jsonrpc":"2.0","id":1,"result":"0x1"}"#
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, source).await });
        (url, hits)
    }
}
