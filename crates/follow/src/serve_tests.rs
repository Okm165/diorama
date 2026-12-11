use super::*;
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message as Client;

/// A venue of one versioned market: `sub` subscribes (answered `ok`), `bye`
/// unsubscribes (answered with nothing); a live subscription pushes the
/// market's version when it moved.
struct Toy {
    version: watch::Sender<u64>,
}

struct Live {
    last: Option<u64>,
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

    fn changes(&self) -> watch::Receiver<u64> {
        self.version.subscribe()
    }

    async fn warm(&self, _text: &str) {}

    fn request(&self, text: &str, subs: &mut Vec<Live>) -> Option<String> {
        match text {
            "sub" => {
                subs.push(Live { last: None });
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
        vec![format!("v{version}")]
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

/// Law: the served session greets, answers a request and pushes the
/// subscription it admitted at once, pushes a market change after the
/// venue's window (and nothing when nothing moved), and nothing once the
/// client unsubscribed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_served_session_greets_answers_and_pushes_what_moved() {
    let toy = Arc::new(Toy { version: watch::channel(0).0 });
    let served = toy.clone();
    let app = axum::Router::new().route(
        "/stream",
        axum::routing::get(move |upgrade: axum::extract::ws::WebSocketUpgrade| {
            let served = served.clone();
            async move { upgrade.on_upgrade(move |socket| session(served, socket)) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/stream", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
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
