//! The tape's other side: the websocket a venue sim serves its own clients,
//! in its venue's protocol, fed from the same composed market the REST reads
//! serve. One session loop for every venue ([`session`]); a venue supplies
//! only its channels ([`Served`]): how a request is answered, what a live
//! subscription pushes and what it remembers between pushes.
//!
//! The loop: a socket may open with the venue's greeting; each request is
//! answered (an ack, an error, a pong, or nothing, as the venue does), after
//! warming what it names (a book read before admission); a subscription just
//! admitted pushes its first frames at once; a market channel pushes when the
//! market changes, a burst coalesced over the venue's window, and every other
//! channel on the venue's push tick (which also runs the market channels, so
//! a quiet market is still read). A channel that has nothing new sends
//! nothing. The socket ends when the client goes or a send fails. IO: the
//! socket and the clock.
use axum::extract::ws::{Message, WebSocket};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;

/// One venue's served channels.
pub trait Served: Send + Sync + 'static {
    /// One live subscription, with what its next push diffs against.
    type Live: Send;

    /// The frame a socket opens with (Lighter's `connected`), if any.
    fn greeting(&self) -> Option<String>;

    /// The tick every channel pushes on.
    fn push_every(&self) -> Duration;

    /// The window a burst of market changes is coalesced over.
    fn coalesce(&self) -> Duration;

    /// The market's change signal.
    fn changes(&self) -> watch::Receiver<u64>;

    /// Ready what the request `text` names before it is answered (a book
    /// read). IO, the venue's.
    fn warm(&self, text: &str) -> impl Future<Output = ()> + Send;

    /// The answer to the request `text` (`None`: the venue answers nothing);
    /// a subscription admitted is pushed onto `subs`, one removed is taken
    /// off.
    fn request(&self, text: &str, subs: &mut Vec<Self::Live>) -> Option<String>;

    /// The frames `live` pushes at `now_ms` (none when nothing is new).
    fn pushes(&self, live: &mut Self::Live, now_ms: u64) -> Vec<String>;

    /// Whether `live` rides the market's change signal.
    fn is_market(&self, live: &Self::Live) -> bool;
}

/// Serve one client's socket until it goes (see the module docs).
pub async fn session<S: Served>(served: Arc<S>, mut socket: WebSocket) {
    if let Some(greeting) = served.greeting() {
        if socket.send(Message::Text(greeting.into())).await.is_err() {
            return;
        }
    }
    let mut subs: Vec<S::Live> = Vec::new();
    let mut tick = tokio::time::interval(served.push_every());
    // The first tick fires at once, before any subscription exists: consumed
    // here, so the next one is a tick away.
    tick.tick().await;
    let mut changes = served.changes();
    // When the pending market flush is due: set by the first change of a
    // burst, cleared by the flush that composes it.
    let mut flush_at: Option<Instant> = None;
    loop {
        let open = tokio::select! {
            _ = tick.tick() => push(&mut socket, &mut subs, &*served, false).await && push(&mut socket, &mut subs, &*served, true).await,
            signal = changes.changed() => {
                if flush_at.is_none() {
                    flush_at = Some(Instant::now() + served.coalesce());
                }
                signal.is_ok()
            }
            () = flushed(flush_at) => {
                flush_at = None;
                push(&mut socket, &mut subs, &*served, true).await
            }
            read = socket.recv() => match read {
                Some(Ok(Message::Text(text))) => answer(&mut socket, &mut subs, &*served, &text).await,
                Some(Ok(_)) => true,
                None | Some(Err(_)) => false,
            },
        };
        if !open {
            return;
        }
    }
}

/// When the pending flush is due; never when none is.
async fn flushed(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Answer one request, and push a subscription it admitted at once.
/// `false` when the socket is gone.
async fn answer<S: Served>(socket: &mut WebSocket, subs: &mut Vec<S::Live>, served: &S, text: &str) -> bool {
    served.warm(text).await;
    let before = subs.len();
    if let Some(reply) = served.request(text, subs) {
        if socket.send(Message::Text(reply.into())).await.is_err() {
            return false;
        }
    }
    if subs.len() > before {
        if let Some(live) = subs.last_mut() {
            for frame in served.pushes(live, diorama_anvil::now_ms()) {
                if socket.send(Message::Text(frame.into())).await.is_err() {
                    return false;
                }
            }
        }
    }
    true
}

/// Push every live subscription of one kind (market or not) at one instant.
/// `false` when the socket is gone.
async fn push<S: Served>(socket: &mut WebSocket, subs: &mut [S::Live], served: &S, market: bool) -> bool {
    let now = diorama_anvil::now_ms();
    for live in subs.iter_mut() {
        if served.is_market(live) != market {
            continue;
        }
        for frame in served.pushes(live, now) {
            if socket.send(Message::Text(frame.into())).await.is_err() {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
#[path = "serve_tests.rs"]
mod tests;
