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
//! It gives each request several bounded attempts instead of one long one.
//! Every attempt after the first goes to the next of the instance's fork
//! sources, on a fresh connection, and the source that answered stays the
//! preferred one. A request nobody answered comes back as HTTP 503 — the one
//! refusal anvil's own retry layer does retry — so the caller sees an error
//! only when every source has been tried several times over.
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
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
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

/// One upstream: where it is, and the name the logs may carry (a fork source
/// can be a keyed URL; only its host is ever logged).
struct Upstream {
    url: String,
    host: String,
    /// The bodies sent to it, the calls they carried and the attempts it
    /// failed (`diorama_anvil::UPSTREAM_SERIES`).
    requests: AtomicU64,
    calls: AtomicU64,
    faults: AtomicU64,
}

struct Forwarder {
    upstreams: Vec<Upstream>,
    section: ForkSourceSection,
    client: reqwest::Client,
    /// The upstream that answered last: the next request starts there.
    preferred: AtomicUsize,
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

/// The upstream an attempt goes to: the preferred one first, then the others
/// in order, wrapping.
fn upstream_for(preferred: usize, attempt: usize, upstreams: usize) -> usize {
    (preferred + attempt) % upstreams
}

impl Forwarder {
    async fn attempt(&self, upstream: &Upstream, body: Bytes, budget: Duration) -> Result<(StatusCode, Bytes), String> {
        let response = self
            .client
            .post(&upstream.url)
            .header(header::CONTENT_TYPE, "application/json")
            .timeout(budget)
            .body(body)
            .send()
            .await
            .map_err(describe)?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(describe)?;
        Ok((status, bytes))
    }

    /// One fetch's DEBUG line (method, source, duration, outcome), and a
    /// WARN when it took over `slow_fetch_ms`: anvil serves and mines
    /// nothing while a fork read is outstanding, so a stall names its cause
    /// here. Pure but for the log.
    fn timed(&self, method: &str, source: &str, took: Duration, fetched: &Result<(StatusCode, Bytes), String>) {
        let outcome = match fetched {
            Ok((status, _)) => format!("HTTP {}", status.as_u16()),
            Err(fault) => fault.clone(),
        };
        let ms = u64::try_from(took.as_millis()).unwrap_or(u64::MAX);
        tracing::debug!(method, source, ms, outcome, "fork source: fetched");
        if ms > self.section.slow_fetch_ms {
            tracing::warn!(method, source, ms, outcome, slow_ms = self.section.slow_fetch_ms, "fork source: a fetch was slow");
        }
    }

    async fn forward(&self, body: Bytes) -> Response {
        let preferred = self.preferred.load(Ordering::Relaxed);
        let mut last = String::from("no attempt was made");
        let (method, calls) = asked(&body);
        for (attempt, budget_ms) in budgets(&self.section, &body).iter().enumerate() {
            let index = upstream_for(preferred, attempt, self.upstreams.len());
            let upstream = &self.upstreams[index];
            let budget = Duration::from_millis(*budget_ms);
            let started = std::time::Instant::now();
            upstream.requests.fetch_add(1, Ordering::Relaxed);
            upstream.calls.fetch_add(calls, Ordering::Relaxed);
            let fetched = self.attempt(upstream, body.clone(), budget).await;
            self.timed(&method, &upstream.host, started.elapsed(), &fetched);
            if !matches!(&fetched, Ok((status, _)) if !try_elsewhere(*status)) {
                upstream.faults.fetch_add(1, Ordering::Relaxed);
            }
            match fetched {
                Ok((status, bytes)) if !try_elsewhere(status) => {
                    if index != preferred {
                        self.preferred.store(index, Ordering::Relaxed);
                        tracing::warn!(source = %upstream.host, attempt = attempt + 1, "fork source: answered after a failover; it is the preferred source now");
                    } else if attempt > 0 {
                        tracing::warn!(source = %upstream.host, attempt = attempt + 1, "fork source: answered on a retry");
                    }
                    return (status, [(header::CONTENT_TYPE, "application/json")], bytes).into_response();
                }
                Ok((status, _)) => last = format!("{} answered HTTP {status}", upstream.host),
                Err(e) => last = format!("{}: {e}", upstream.host),
            }
            tracing::warn!(attempt = attempt + 1, budget_ms, fault = %last, "fork source: an attempt failed");
        }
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
    for (index, upstream) in forwarder.upstreams.iter().enumerate() {
        let values = [&upstream.requests, &upstream.calls, &upstream.faults].map(|n| n.load(Ordering::Relaxed));
        diorama_anvil::render_upstream_row(&mut out, "fork", (&upstream.url, index), values);
    }
    out
}

/// The instance's fork sources, each with the host its log lines may carry.
fn upstreams_of(instance: &diorama_config::Unit) -> Vec<Upstream> {
    instance
        .fork_upstreams()
        .into_iter()
        .map(|url| Upstream {
            host: reqwest::Url::parse(&url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_owned))
                .unwrap_or_else(|| "?".to_owned()),
            url,
            requests: AtomicU64::new(0),
            calls: AtomicU64::new(0),
            faults: AtomicU64::new(0),
        })
        .collect()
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
    let upstreams = upstreams_of(&instance);
    if upstreams.is_empty() {
        return Err(fault("fork source", "the unit names no fork source ([chain] fork)".to_owned()));
    }
    let client = client().map_err(|e| fault("fork source http client", e.to_string()))?;
    let addr = format!("{}:{}", section.addr, section.port);
    tracing::info!(
        sources = ?upstreams.iter().map(|u| u.host.as_str()).collect::<Vec<_>>(),
        point_read_timeouts_ms = ?section.point_read_timeouts_ms,
        other_timeouts_ms = ?section.other_timeouts_ms,
        "fork source starting"
    );
    let forwarder = Arc::new(Forwarder {
        upstreams,
        section,
        client,
        preferred: AtomicUsize::new(0),
    });
    let router = Router::new()
        .route("/", post(forward))
        .route("/healthz", get(|| async { "ok" }))
        .route("/metrics", get(metrics))
        .layer(DefaultBodyLimit::max(16 * 1024 * 1024))
        .with_state(forwarder);
    let stop = diorama_config::boot::shutdown_signal();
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
            upstreams: vec![Upstream {
                url,
                host: "source.test".into(),
                requests: AtomicU64::new(0),
                calls: AtomicU64::new(0),
                faults: AtomicU64::new(0),
            }],
            section: section(),
            client: client().unwrap(),
            preferred: AtomicUsize::new(0),
        }
    }

    /// Law: the forwarder counts each source's bodies and the calls they
    /// carried (a batch array's items), in the upstream series every process
    /// exports.
    #[tokio::test]
    async fn each_source_counts_its_bodies_and_their_calls() {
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
        let read = Bytes::from_static(br#"{"jsonrpc":"2.0","id":1,"method":"eth_getBalance","params":["0x00","latest"]}"#);
        let text = || String::from_utf8(written.lock().unwrap().clone()).unwrap();

        forwarder_over(0).await.forward(read.clone()).await;
        assert!(text().contains("fork source: fetched method=\"eth_getBalance\" source=\"source.test\""), "{}", text());
        assert!(!text().contains("WARN"), "a fast fetch is no WARN: {}", text());

        forwarder_over(1200).await.forward(read).await;
        let warn = text().lines().find(|l| l.contains("WARN")).map(str::to_owned).unwrap_or_default();
        assert!(warn.contains("fork source: a fetch was slow") && warn.contains("method=\"eth_getBalance\""), "{warn}");
        let ms: u64 = warn.split("ms=").nth(1).and_then(|r| r.split(' ').next()).and_then(|n| n.parse().ok()).unwrap_or(0);
        assert!((1200..4000).contains(&ms), "its duration, {ms} ms: {warn}");
        assert!(warn.contains("outcome=\"HTTP 200\""), "{warn}");
    }

    /// The attempts walk the sources from the preferred one, wrapping; a
    /// single source is retried (on a fresh connection).
    #[test]
    fn attempts_rotate_from_the_preferred_source() {
        assert_eq!((0..3).map(|a| upstream_for(0, a, 3)).collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!((0..3).map(|a| upstream_for(2, a, 3)).collect::<Vec<_>>(), [2, 0, 1]);
        assert_eq!((0..3).map(|a| upstream_for(0, a, 1)).collect::<Vec<_>>(), [0, 0, 0]);
    }
}
