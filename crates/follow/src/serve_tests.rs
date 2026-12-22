use super::*;
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message as Client;

/// A venue of one versioned market: `sub` subscribes (answered `ok`), `bye`
/// unsubscribes (answered with nothing); a live subscription pushes the
/// market's version when it moved.
struct Toy {
    version: watch::Sender<u64>,
    /// Each frame is padded to this many bytes (a heavy channel).
    padding: usize,
    /// The subscriptions sessions hold.
    held: Arc<std::sync::atomic::AtomicUsize>,
}

struct Live {
    last: Option<u64>,
    held: Arc<std::sync::atomic::AtomicUsize>,
}

impl Drop for Live {
    fn drop(&mut self) {
        self.held.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// A toy venue at version 0, its frames unpadded.
fn toy() -> Arc<Toy> {
    Arc::new(Toy { version: watch::channel(0).0, padding: 0, held: Arc::default() })
}

impl Served for Toy {
    type Live = Live;

    fn greeting(&self) -> Option<String> {
        Some("hello".into())
    }

    fn push_every(&self) -> Duration {
        Duration::from_secs(3_600)
    }

    fn coalesce(&self) -> Duration {
        Duration::from_millis(20)
    }

    fn send_within(&self) -> Duration {
        Duration::from_millis(250)
    }

    fn changes(&self) -> watch::Receiver<u64> {
        self.version.subscribe()
    }

    async fn warm(&self, _text: &str) {}

    fn request(&self, text: &str, subs: &mut Vec<Live>) -> Option<String> {
        match text {
            "sub" => {
                self.held.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                subs.push(Live { last: None, held: self.held.clone() });
                Some("ok".into())
            }
            "bye" => {
                subs.clear();
                None
            }
            _ => Some("?".into()),
        }
    }

    fn pushes(&self, live: &mut Live, _now_ms: u64) -> Vec<String> {
        let version = *self.version.borrow();
        if live.last == Some(version) {
            return Vec::new();
        }
        live.last = Some(version);
        vec![format!("v{version}{}", " ".repeat(self.padding))]
    }

    fn is_market(&self, _live: &Live) -> bool {
        true
    }
}

/// The next text frame, or `None` within `wait`.
async fn next<S: StreamExt<Item = Result<Client, tokio_tungstenite::tungstenite::Error>> + Unpin>(socket: &mut S, wait: Duration) -> Option<String> {
    match tokio::time::timeout(wait, socket.next()).await {
        Ok(Some(Ok(Client::Text(text)))) => Some(text.to_string()),
        _ => None,
    }
}

/// The toy venue's `/stream` on a local port: its URL.
async fn serve_toy(toy: Arc<Toy>) -> String {
    serve_toy_in(toy, Sessions::default()).await
}

/// The toy venue's `/stream`, its sessions counted in `sessions`: its URL.
async fn serve_toy_in(toy: Arc<Toy>, sessions: Sessions) -> String {
    let app = axum::Router::new().route(
        "/stream",
        axum::routing::get(move |upgrade: axum::extract::ws::WebSocketUpgrade| {
            let (served, sessions) = (toy.clone(), sessions.clone());
            async move { upgrade.on_upgrade(move |socket| session(served, socket, sessions)) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/stream", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    url
}

/// Law: the served session greets, answers a request and pushes the
/// subscription it admitted at once, pushes a market change after the
/// venue's window (and nothing when nothing moved), and nothing once the
/// client unsubscribed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_served_session_greets_answers_and_pushes_what_moved() {
    let toy = toy();
    let url = serve_toy(toy.clone()).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    let wait = Duration::from_secs(2);
    assert_eq!(next(&mut socket, wait).await.as_deref(), Some("hello"));
    socket.send(Client::Text("sub".into())).await.unwrap();
    assert_eq!(next(&mut socket, wait).await.as_deref(), Some("ok"));
    assert_eq!(next(&mut socket, wait).await.as_deref(), Some("v0"), "the first frame right after the answer");
    toy.version.send_replace(1);
    assert_eq!(next(&mut socket, wait).await.as_deref(), Some("v1"), "a change, pushed after the window");
    assert_eq!(next(&mut socket, Duration::from_millis(200)).await, None, "nothing moved: nothing sent");
    socket.send(Client::Text("bye".into())).await.unwrap();
    toy.version.send_replace(2);
    assert_eq!(next(&mut socket, Duration::from_millis(300)).await, None, "unsubscribed: nothing pushed");
}

/// Law: two listeners of one market are served independently: one that
/// disconnects ends only its own session, the other keeps its pushes. A
/// listener that does not keep up is never queued a backlog: a burst of
/// changes while it does not read reaches it as the latest state, the frames
/// produced bounded by the burst's coalescing, not by its length.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_listeners_are_independent_and_a_slow_one_gets_the_latest_not_a_backlog() {
    let toy = toy();
    let url = serve_toy(toy.clone()).await;
    let wait = Duration::from_secs(2);
    let (mut first, _) = tokio_tungstenite::connect_async(url.as_str()).await.unwrap();
    let (mut second, _) = tokio_tungstenite::connect_async(url.as_str()).await.unwrap();
    for socket in [&mut first, &mut second] {
        assert_eq!(next(socket, wait).await.as_deref(), Some("hello"));
        socket.send(Client::Text("sub".into())).await.unwrap();
        assert_eq!(next(socket, wait).await.as_deref(), Some("ok"));
        assert_eq!(next(socket, wait).await.as_deref(), Some("v0"));
    }
    drop(first);
    toy.version.send_replace(1);
    assert_eq!(next(&mut second, wait).await.as_deref(), Some("v1"), "the other listener's leaving changed nothing here");
    for version in 2..=200 {
        toy.version.send_replace(version);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut frames = Vec::new();
    while let Some(frame) = next(&mut second, Duration::from_millis(200)).await {
        frames.push(frame);
    }
    assert_eq!(frames.last().map(String::as_str), Some("v200"), "the latest state");
    assert!(frames.len() <= 3, "199 changes, {} frames: coalesced, not queued", frames.len());
}

/// Law: a consumer that never reads is bounded in time. A listener that
/// subscribes to a heavy channel and then reads nothing lets the socket's
/// buffers fill; the write that stalls on them is given the venue's bound
/// and no longer, after which the session ends and releases what it held.
/// Nothing was queued for it meanwhile, and a listener that reads is served
/// through it all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_consumer_that_never_reads_is_dropped_within_the_venues_bound() {
    use std::sync::atomic::Ordering;
    let toy = Arc::new(Toy { version: watch::channel(0).0, padding: 1 << 20, held: Arc::default() });
    let url = serve_toy(toy.clone()).await;
    let wait = Duration::from_secs(2);
    let (mut reader, _) = tokio_tungstenite::connect_async(url.as_str()).await.unwrap();
    let (mut silent, _) = tokio_tungstenite::connect_async(url.as_str()).await.unwrap();
    for socket in [&mut reader, &mut silent] {
        assert_eq!(next(socket, wait).await.as_deref(), Some("hello"));
        socket.send(Client::Text("sub".into())).await.unwrap();
        assert_eq!(next(socket, wait).await.as_deref(), Some("ok"));
    }
    assert_eq!(toy.held.load(Ordering::SeqCst), 2, "both hold a subscription");
    // The silent one reads nothing from here on; a megabyte a change fills
    // its buffers, and the reader drains its own.
    let mut dropped_after = None;
    for version in 1..=400u64 {
        toy.version.send_replace(version);
        while next(&mut reader, Duration::from_millis(25)).await.is_some() {}
        if toy.held.load(Ordering::SeqCst) == 1 {
            dropped_after = Some(version);
            break;
        }
    }
    assert!(dropped_after.is_some(), "the session of the consumer that never reads ended and released its subscription");
    toy.version.send_replace(1_000);
    let mut latest = None;
    while let Some(frame) = next(&mut reader, Duration::from_millis(500)).await {
        latest = Some(frame.trim_end().to_owned());
    }
    assert_eq!(latest.as_deref(), Some("v1000"), "the listener that reads is still served");
    assert_eq!(toy.held.load(Ordering::SeqCst), 1);
    drop(silent);
}

/// Law (ORCH, 22 Dec 2026, from the guard's C11: a socket dropped with its
/// process reaches the client as a reset, and daloc says a lost session where
/// the venue only rolled): a venue's stop closes every client's socket with a
/// Close frame, 1001 going away, and returns once each has ended; a client
/// that connects after it is closed the same way. Mutation: the stop that
/// does not set the flag leaves the client's socket open (no Close in 2 s,
/// and the stop reports it still open).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopping_venue_closes_every_socket_with_1001() {
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    let sessions = Sessions::default();
    let url = serve_toy_in(toy(), sessions.clone()).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(url.clone()).await.unwrap();
    let wait = Duration::from_secs(2);
    assert_eq!(next(&mut socket, wait).await.as_deref(), Some("hello"));
    let closed = tokio::spawn({
        let sessions = sessions.clone();
        async move { sessions.close("toy", Duration::from_secs(3)).await }
    });
    let close = |frame: Option<Result<Client, _>>| match frame {
        Some(Ok(Client::Close(Some(close)))) => close.code,
        other => panic!("not closed with a Close frame: {other:?}"),
    };
    let frame = tokio::time::timeout(wait, socket.next()).await.unwrap_or(None);
    assert_eq!(close(frame), CloseCode::Away, "1001 going away");
    drop(socket);
    assert_eq!(closed.await.unwrap(), (1, 0), "one socket open, none left");
    let (mut late, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    let mut first = tokio::time::timeout(wait, late.next()).await.unwrap_or(None);
    if matches!(first, Some(Ok(Client::Text(_)))) {
        first = tokio::time::timeout(wait, late.next()).await.unwrap_or(None);
    }
    assert_eq!(close(first), CloseCode::Away, "a session opened after the stop is closed at once");
}

/// The toy venue's `/stream`, each session's end reported on `ended`: its URL.
async fn serve_toy_reporting(toy: Arc<Toy>, ended: tokio::sync::mpsc::UnboundedSender<Ended>) -> String {
    let app = axum::Router::new().route(
        "/stream",
        axum::routing::get(move |upgrade: axum::extract::ws::WebSocketUpgrade| {
            let (served, ended) = (toy.clone(), ended.clone());
            async move {
                upgrade.on_upgrade(move |socket| async move {
                    let mut subs = Vec::new();
                    let _ = ended.send(run(&*served, socket, &Sessions::default(), &mut subs).await);
                })
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/stream", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    url
}

/// Law (22 Dec 2026, ROLL-OUTAGE-01: daloc's Lighter streams ended ~4 s in
/// after a restart, and neither side's log said why): a served session's end
/// names its reason. A reader that never reads is a slow reader (the venue's
/// bound, dropped with no Close frame); a client's Close carries its code; a
/// client that drops its socket is gone. Mutation: a write timeout reported
/// as a failed write (the reasons not told apart) fails the first case.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_served_session_names_why_it_ended() {
    let wait = Duration::from_secs(5);
    let (tx, mut ended) = tokio::sync::mpsc::unbounded_channel();
    let heavy = Arc::new(Toy { version: watch::channel(0).0, padding: 1 << 20, held: Arc::default() });
    let url = serve_toy_reporting(heavy.clone(), tx.clone()).await;
    let (mut silent, _) = tokio_tungstenite::connect_async(url.as_str()).await.unwrap();
    assert_eq!(next(&mut silent, wait).await.as_deref(), Some("hello"));
    silent.send(Client::Text("sub".into())).await.unwrap();
    assert_eq!(next(&mut silent, wait).await.as_deref(), Some("ok"));
    let mut why = None;
    for version in 1..=400u64 {
        heavy.version.send_replace(version);
        if let Ok(Some(reason)) = tokio::time::timeout(Duration::from_millis(25), ended.recv()).await {
            why = Some(reason);
            break;
        }
    }
    let ms = toy().send_within().as_millis() as u64;
    assert_eq!(why, Some(Ended::SlowReader(ms)), "a reader that never reads");
    assert!(Ended::SlowReader(ms).named().1.contains("without a Close frame"));
    drop(silent);

    let url = serve_toy_reporting(toy(), tx).await;
    let (mut closing, _) = tokio_tungstenite::connect_async(url.as_str()).await.unwrap();
    assert_eq!(next(&mut closing, wait).await.as_deref(), Some("hello"));
    closing.close(None).await.unwrap();
    let reason = tokio::time::timeout(wait, ended.recv()).await.unwrap().unwrap();
    assert!(matches!(reason, Ended::ClientClosed(_)), "a client's Close: {reason:?}");
    let (mut dropping, _) = tokio_tungstenite::connect_async(url.as_str()).await.unwrap();
    assert_eq!(next(&mut dropping, wait).await.as_deref(), Some("hello"));
    drop(dropping);
    let reason = tokio::time::timeout(wait, ended.recv()).await.unwrap().unwrap();
    assert!(matches!(reason, Ended::ClientGone(_)), "a client that dropped its socket: {reason:?}");
}
