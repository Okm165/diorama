//! The print loop's first pass against an engine that is not serving yet: a
//! roll starts the pool keeper and the chain engine together (both Recreate),
//! and the keeper's first read used to land before the engine listened.

use super::first_prints;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The log lines a test's subscriber wrote.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Self;
    fn make_writer(&'a self) -> Self {
        self.clone()
    }
}

impl Captured {
    fn warnings(&self) -> Vec<String> {
        let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        text.lines().filter(|line| line.contains(" WARN ")).map(str::to_string).collect()
    }
}

/// A local address nothing listens on yet (bound once, then released).
async fn free_address() -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap()
}

/// Serve an engine's `GET /admin/feed` (one print) at `address` once `after`
/// has passed. IO: a listener, for the test's life.
fn engine_after(address: std::net::SocketAddr, after: Duration) {
    let rows = serde_json::json!([
        {"name": "HYPE", "kind": "print", "target": "0x00000000000000000000000000000000000000aa"},
        {"name": "ETH", "kind": "bridged", "target": "0x00000000000000000000000000000000000000bb"}
    ]);
    let router = axum::Router::new().route(
        "/admin/feed",
        axum::routing::get(move || {
            let rows = rows.clone();
            async move { axum::Json(rows) }
        }),
    );
    tokio::spawn(async move {
        tokio::time::sleep(after).await;
        let listener = tokio::net::TcpListener::bind(address).await.unwrap();
        axum::serve(listener, router).await
    });
}

/// Law (2026-12-21 20:23:34Z: the keeper's first pass read the venue engine
/// 3.2 s before it listened, and warned): the first pass waits for an engine
/// that is not listening yet, retrying quietly within its bound, and reads
/// its prints with no WARN.
#[tokio::test]
async fn the_first_pass_waits_for_an_engine_that_is_starting() {
    let address = free_address().await;
    engine_after(address, Duration::from_millis(300));
    let logs = Captured::default();
    let subscriber = tracing_subscriber::fmt().with_writer(logs.clone()).with_ansi(false).finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let url = format!("http://{address}/admin/feed");
    let prints = first_prints(&reqwest::Client::new(), &url, Duration::from_secs(3), Duration::from_millis(50)).await;
    assert_eq!(prints.len(), 1, "the engine's one print is read");
    assert_eq!(prints[0].0, "HYPE");
    assert!(logs.warnings().is_empty(), "a starting engine is no warning: {:?}", logs.warnings());
}

/// Law: an engine that does not come up within the bound is a real miss:
/// one WARN, once the bound has passed, and a pass with nothing to do.
#[tokio::test]
async fn an_engine_that_never_listens_is_one_warning_at_the_bound() {
    let address = free_address().await;
    let logs = Captured::default();
    let subscriber = tracing_subscriber::fmt().with_writer(logs.clone()).with_ansi(false).finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let url = format!("http://{address}/admin/feed");
    let started = std::time::Instant::now();
    let prints = first_prints(&reqwest::Client::new(), &url, Duration::from_millis(400), Duration::from_millis(50)).await;
    assert!(prints.is_empty());
    assert!(started.elapsed() >= Duration::from_millis(400), "it waited for the bound: {:?}", started.elapsed());
    let warnings = logs.warnings();
    assert_eq!(warnings.len(), 1, "one warning: {warnings:?}");
    assert!(warnings[0].contains("the chain's feed list is unreachable"), "{}", warnings[0]);
}
