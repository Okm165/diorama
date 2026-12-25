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
//! nothing. The socket ends when the client goes, a send fails, or a send
//! does not complete inside the venue's bound for a reader that does not
//! keep up ([`Served::send_within`]). Its end is logged once, at INFO, with
//! why ([`Ended`]): the client sees a dropped socket with no Close frame on
//! a slow read, and only this line says so (22 Dec 2026, ROLL-OUTAGE-01:
//! daloc's streams ended ~4 s in after a restart and nothing said why).
//!
//! **A reader that never reads is bounded in time, and never in memory.**
//! Nothing is queued for a client: a frame is composed when it is due and
//! written at once, so a slow reader holds at most the one frame being
//! written and the socket's own buffers. Once those are full the write
//! stalls; past the bound the session ends and its subscriptions (and the
//! upstream streams they lease) are released, where an unbounded write would
//! hold them for as long as the client kept its socket open. IO: the socket
//! and the clock.
//!
//! **A stopping venue says so.** Every session is counted in its venue's
//! [`Sessions`]; the venue's stop closes each with a Close frame, 1001 going
//! away, and waits for them before its process ends. Decided 22 Dec 2026
//! (ORCH, from the guard's C11: a socket the process dropped with its runtime
//! reached the client as a reset, and daloc said a lost session where the
//! venue had only rolled). Rejected: closing at the listener's end alone (the
//! sockets are upgraded tasks, not the listener's). Wrong if a client must
//! reconnect before the old pod stops: then the Service's endpoints are
//! dropped first, which Kubernetes does on termination already.
use axum::extract::ws::{Message, WebSocket};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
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

    /// The longest one frame's write may take before the reader is given up
    /// on and the session ended.
    fn send_within(&self) -> Duration;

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

    /// Where `live`'s frames go among one instant's pushes: lower first, ties
    /// in subscription order. Default: all alike, so subscription order (a
    /// venue that orders by channel, as Hyperliquid's account tick does, says
    /// so here).
    fn rank(&self, _live: &Self::Live) -> u8 {
        0
    }
}

/// Every session one venue serves, and the flag that closes them
/// ([`Sessions::close`]). Clones share both.
#[derive(Clone, Debug)]
pub struct Sessions {
    closing: watch::Sender<bool>,
    live: Arc<AtomicUsize>,
}

impl Default for Sessions {
    fn default() -> Self {
        Self { closing: watch::channel(false).0, live: Arc::default() }
    }
}

/// One session's place in [`Sessions`], given back when the session ends.
struct Seat(Arc<AtomicUsize>);

impl Drop for Seat {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Sessions {
    /// Close every session with 1001 going away and wait, up to `within`,
    /// until each has ended: how many were open, and how many still are. A
    /// session opened after it is closed at once. One INFO names the sockets
    /// closed; one WARN names any still open at `within`. IO: the clock.
    pub async fn close(&self, venue: &'static str, within: Duration) -> (usize, usize) {
        let open = self.live.load(Ordering::SeqCst);
        self.closing.send_replace(true);
        let deadline = Instant::now() + within;
        while self.live.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let left = self.live.load(Ordering::SeqCst);
        if left == 0 {
            tracing::info!(venue, closed = open, "every websocket closed with 1001 going away");
        } else {
            tracing::warn!(venue, open, left, within_ms = within.as_millis() as u64, "websockets still open at the stop");
        }
        (open, left)
    }

    fn seat(&self) -> Seat {
        self.live.fetch_add(1, Ordering::SeqCst);
        Seat(self.live.clone())
    }
}

/// Close `socket` with 1001 going away, then wait (up to a second) for the
/// client's Close, the closing handshake.
async fn going_away(socket: &mut WebSocket) {
    let away = axum::extract::ws::CloseFrame { code: 1001, reason: "the venue simulator is stopping".into() };
    if socket.send(Message::Close(Some(away))).await.is_err() {
        return;
    }
    let _ = tokio::time::timeout(Duration::from_secs(1), async {
        while let Some(Ok(message)) = socket.recv().await {
            if matches!(message, Message::Close(_)) {
                return;
            }
        }
    })
    .await;
}

/// Serve one client's socket until it goes or the venue stops (see the
/// module docs).
pub async fn session<S: Served>(served: Arc<S>, socket: WebSocket, sessions: Sessions) {
    let _seat = sessions.seat();
    let opened = Instant::now();
    let mut subs: Vec<S::Live> = Vec::new();
    let ended = run(&*served, socket, &sessions, &mut subs).await;
    let (reason, detail) = ended.named();
    tracing::info!(reason, detail, subscriptions = subs.len(), lived_ms = opened.elapsed().as_millis() as u64, "served websocket ended");
}

/// Why a served session ended (logged once by [`session`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    /// The venue is stopping: the client was sent Close 1001.
    Stopping,
    /// The client's Close frame, with its code if it sent one.
    ClientClosed(Option<u16>),
    /// The client's socket ended without a Close frame, or failed to read.
    ClientGone(String),
    /// One frame's write did not complete within the venue's bound (ms):
    /// the socket is dropped with no Close frame, as the venue does.
    SlowReader(u64),
    /// One frame's write failed.
    WriteFailed(String),
    /// The venue's market stopped publishing changes.
    MarketGone,
}

impl Ended {
    /// The reason's name and its detail, for the one line. Pure.
    #[must_use]
    pub fn named(&self) -> (&'static str, String) {
        match self {
            Ended::Stopping => ("stopping", "sent Close 1001".into()),
            Ended::ClientClosed(code) => ("client closed", code.map_or_else(|| "no code".into(), |code| format!("code {code}"))),
            Ended::ClientGone(why) => ("client gone", why.clone()),
            Ended::SlowReader(ms) => ("slow reader", format!("a frame not written within {ms} ms; dropped without a Close frame")),
            Ended::WriteFailed(why) => ("write failed", why.clone()),
            Ended::MarketGone => ("market gone", "the market's change feed ended".into()),
        }
    }
}

/// The session's loop, until it ends: why ([`Ended`]).
pub async fn run<S: Served>(served: &S, mut socket: WebSocket, sessions: &Sessions, subs: &mut Vec<S::Live>) -> Ended {
    let mut closing = sessions.closing.subscribe();
    let stopping = async move {
        let _ = closing.wait_for(|closing| *closing).await;
    };
    tokio::pin!(stopping);
    if let Some(greeting) = served.greeting() {
        if let Err(ended) = send(&mut socket, served, greeting).await {
            return ended;
        }
    }
    let mut tick = tokio::time::interval(served.push_every());
    // The first tick fires at once, before any subscription exists: consumed
    // here, so the next one is a tick away.
    tick.tick().await;
    let mut changes = served.changes();
    // When the pending market flush is due: set by the first change of a
    // burst, cleared by the flush that composes it.
    let mut flush_at: Option<Instant> = None;
    loop {
        let step = tokio::select! {
            () = &mut stopping => {
                going_away(&mut socket).await;
                Err(Ended::Stopping)
            }
            _ = tick.tick() => match push(&mut socket, subs, served, false).await {
                Ok(()) => push(&mut socket, subs, served, true).await,
                ended => ended,
            },
            signal = changes.changed() => {
                if flush_at.is_none() {
                    flush_at = Some(Instant::now() + served.coalesce());
                }
                signal.map_err(|_| Ended::MarketGone)
            }
            () = flushed(flush_at) => {
                flush_at = None;
                push(&mut socket, subs, served, true).await
            }
            read = socket.recv() => match read {
                Some(Ok(Message::Text(text))) => answer(&mut socket, subs, served, &text).await,
                Some(Ok(Message::Close(frame))) => Err(Ended::ClientClosed(frame.map(|frame| frame.code))),
                Some(Ok(_)) => Ok(()),
                Some(Err(e)) => Err(Ended::ClientGone(e.to_string())),
                None => Err(Ended::ClientGone("the socket ended with no Close frame".into())),
            },
        };
        if let Err(ended) = step {
            return ended;
        }
    }
}

/// Write one frame, inside the venue's bound. An error when the socket is
/// gone or the reader let the bound pass: the session ends either way, and
/// the frame is never kept for later.
async fn send<S: Served>(socket: &mut WebSocket, served: &S, frame: String) -> Result<(), Ended> {
    match tokio::time::timeout(served.send_within(), socket.send(Message::Text(frame.into()))).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(Ended::WriteFailed(e.to_string())),
        Err(_) => Err(Ended::SlowReader(served.send_within().as_millis() as u64)),
    }
}

/// When the pending flush is due; never when none is.
async fn flushed(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Answer one request, and push a subscription it admitted at once. An
/// error when the session ends.
async fn answer<S: Served>(socket: &mut WebSocket, subs: &mut Vec<S::Live>, served: &S, text: &str) -> Result<(), Ended> {
    served.warm(text).await;
    let before = subs.len();
    if let Some(reply) = served.request(text, subs) {
        send(socket, served, reply).await?;
    }
    if subs.len() > before {
        if let Some(live) = subs.last_mut() {
            for frame in served.pushes(live, diorama_anvil::now_ms()) {
                send(socket, served, frame).await?;
            }
        }
    }
    Ok(())
}

/// Push every live subscription of one kind (market or not) at one instant,
/// in the venue's order ([`Served::rank`]). An error when the session ends.
async fn push<S: Served>(socket: &mut WebSocket, subs: &mut [S::Live], served: &S, market: bool) -> Result<(), Ended> {
    let now = diorama_anvil::now_ms();
    let mut order: Vec<usize> = (0..subs.len()).filter(|&i| served.is_market(&subs[i]) == market).collect();
    order.sort_by_key(|&i| served.rank(&subs[i]));
    for i in order {
        for frame in served.pushes(&mut subs[i], now) {
            send(socket, served, frame).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "serve_tests.rs"]
mod tests;
