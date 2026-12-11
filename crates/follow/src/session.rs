//! The follower's IO: one websocket session at a time to the venue's stream,
//! over the deployment's endpoint pool, every connection, subscription and
//! client message spent from the upstream IP's meter.
//!
//! **Liveness is data, not the handshake.** A socket that accepts, subscribes
//! and then stops pushing is the failure this loop exists to catch: a session
//! is healthy only after its first data frame, and the venue's idle bound
//! ([`Protocol::IDLE`]) fails the endpoint, cools it and rotates to the next
//! one. A session that delivered data and then dropped was served (the drop
//! is the network's); it reconnects after the floor, never in a hot loop. A
//! connection the meter does not admit is neither: nothing is opened, and the
//! follower tries again after the floor.
use crate::error::StreamError;
use crate::metrics::FollowMetrics;
use crate::stream::{Event, Handled, Keepalive, Protocol, Socket};
use diorama_anvil::{now_ms, Backoff, EndpointPool, Progress};
use diorama_market::meter::Meter;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// The handshake's budget (measured on a venue: normally well under a
/// second, once 26 s, a slow accept). An unbounded hang would leave the
/// follower down for ever; 30 s keeps a slow but valid accept and retries a
/// hung one.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// The first-data budget after the handshake: a subscription that never
/// starts pushing is a failed session, not a healthy idle one.
pub const FIRST_DATA_TIMEOUT: Duration = Duration::from_secs(20);

/// The floor between connection attempts, even after a served session: a
/// server that accepts and closes at once must not become a hot loop.
pub const MIN_RECONNECT_DELAY: Duration = Duration::from_secs(1);

/// The sync cadence: the wanted streams are diffed against the socket's this
/// often, and the delivering ones confirmed current.
pub const SYNC_INTERVAL: Duration = Duration::from_secs(1);

/// A stream is confirmed current only while the socket delivered a frame
/// this recently.
pub const CONFIRM_WINDOW: Duration = Duration::from_secs(10);

type Sink = SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>;
type Source = SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>;
type Read = Option<Result<Message, tokio_tungstenite::tungstenite::Error>>;

/// One venue's follower: its protocol, the deployment's endpoints, and the
/// upstream IP's meter (shared with the venue's REST reads and relays).
pub struct Follower<P: Protocol> {
    protocol: P,
    pool: EndpointPool,
    meter: Arc<Meter>,
    metrics: Arc<FollowMetrics>,
}

/// How one session ended.
enum Outcome {
    /// It delivered data: the endpoint is healthy, a later drop is not its
    /// fault.
    Served,
    /// It never became live, went idle, or was refused.
    Failed(StreamError),
    /// The meter admitted no connection: nothing was opened.
    Metered,
}

/// How one round over the admitted endpoints ended.
enum Round {
    Served,
    Failed,
    Metered,
}

/// The endpoint a session is on: its index in the pool and its URL.
#[derive(Clone, Copy)]
struct Endpoint<'a> {
    index: usize,
    url: &'a str,
}

/// The session's two clocks: the deadline that fails it, and its last data.
struct Clock {
    deadline: Instant,
    last_data: Instant,
}

/// The wait before asking an all-cooling pool again: the pool's own earliest
/// cooldown, floored at 1 ms so a zero cannot spin (no ceiling: the
/// deployment's `cooldown_max_ms` is the policy's own bound).
fn cooling_wait(retry_after_ms: u64) -> Duration {
    Duration::from_millis(retry_after_ms.max(1))
}

/// The reconnect sleep: the endpoint policy's backoff, never below the floor.
fn reconnect_delay(backoff: Duration) -> Duration {
    backoff.max(MIN_RECONNECT_DELAY)
}

/// A closed socket: served when it delivered data, a failed attempt
/// otherwise.
fn closed(delivered: bool) -> Outcome {
    if delivered {
        Outcome::Served
    } else {
        Outcome::Failed(StreamError::ClosedBeforeData)
    }
}

impl<P: Protocol> Follower<P> {
    /// A follower of `protocol`'s venue over `pool`, spending from `meter`.
    pub fn new(protocol: P, pool: EndpointPool, meter: Arc<Meter>) -> Self {
        Self {
            protocol,
            pool,
            meter,
            metrics: Arc::default(),
        }
    }

    /// Count into `metrics` (`crate::metrics`): the venue's, which it renders.
    #[must_use]
    pub fn with_metrics(mut self, metrics: Arc<FollowMetrics>) -> Self {
        self.metrics = metrics;
        self
    }

    /// The venue's protocol.
    pub fn protocol(&self) -> &P {
        &self.protocol
    }

    /// Run for ever. IO: the venue's websocket, the clock. Admission is the
    /// pool's: when every endpoint is cooling, one rate-limited emergency
    /// probe is tried, then the loop waits for the earliest cooldown.
    pub async fn run(self) {
        // The reconnect shape is the deployment's endpoint policy: the same
        // cooldown a failed HTTP endpoint gets, not a second copy.
        let policy = self.pool.policy();
        let mut backoff = Backoff::new(policy.cooldown_base(), policy.cooldown_max());
        loop {
            let Some(indices) = self.admitted().await else {
                continue;
            };
            let round = self.round(indices).await;
            if self.metrics.is_live() {
                self.metrics.went_down();
            }
            let delay = match round {
                Round::Metered => MIN_RECONNECT_DELAY,
                Round::Served => {
                    self.protocol.observe(Event::Down);
                    backoff.record(Progress::Progressed);
                    reconnect_delay(backoff.delay())
                }
                Round::Failed => {
                    self.protocol.observe(Event::Down);
                    let delay = reconnect_delay(backoff.delay());
                    backoff.record(Progress::Stalled);
                    delay
                }
            };
            tokio::time::sleep(delay).await;
        }
    }

    /// The endpoints to try now, or `None` after waiting out the pool's
    /// earliest cooldown ([`cooling_wait`]).
    async fn admitted(&self) -> Option<Vec<usize>> {
        let now = now_ms();
        let admission = self.pool.admit(now, &[]);
        if !admission.indices.is_empty() {
            return Some(admission.indices);
        }
        if let Some(index) = self.pool.emergency_probe(now, &[]) {
            return Some(vec![index]);
        }
        tokio::time::sleep(cooling_wait(admission.retry_after_ms)).await;
        None
    }

    /// One session per admitted endpoint until one is served.
    async fn round(&self, indices: Vec<usize>) -> Round {
        for index in indices {
            let url = self.pool.url(index).to_string();
            match self.session(Endpoint { index, url: &url }).await {
                Outcome::Served => {
                    self.pool.record_success(index, now_ms());
                    return Round::Served;
                }
                Outcome::Metered => return Round::Metered,
                Outcome::Failed(error) => {
                    self.pool.record_failure(index, now_ms());
                    tracing::warn!(
                        endpoint = %diorama_anvil::endpoint_label(&url),
                        error = %error,
                        "venue websocket endpoint failed; trying the next endpoint"
                    );
                }
            }
        }
        Round::Failed
    }

    /// One connection, if the meter admits it; its subscriptions and the
    /// connection itself are released when it ends, however it ends.
    async fn session(&self, at: Endpoint<'_>) -> Outcome {
        if !self.meter.try_connect(now_ms()) {
            return Outcome::Metered;
        }
        let mut socket = Socket::<P>::default();
        let outcome = self.connected(at, &mut socket).await;
        self.meter.disconnected(socket.held());
        outcome
    }

    /// Handshake, open, then pump until the socket ends.
    async fn connected(&self, at: Endpoint<'_>, socket: &mut Socket<P>) -> Outcome {
        let stream = match tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(at.url)).await {
            Ok(Ok((stream, _))) => stream,
            Ok(Err(error)) => return Outcome::Failed(StreamError::Connect(error)),
            Err(_) => return Outcome::Failed(StreamError::ConnectTimeout(CONNECT_TIMEOUT)),
        };
        let (mut sink, mut source) = stream.split();
        let frames = match socket.open(&self.protocol, &self.meter, now_ms()) {
            Ok(Some(frames)) => frames,
            Ok(None) => return Outcome::Metered,
            Err(error) => return Outcome::Failed(error),
        };
        if let Some(outcome) = send(&mut sink, frames).await {
            return outcome;
        }
        self.pump(at, socket, &mut sink, &mut source).await
    }

    /// The select loop: the deadline, the keepalive, the sync and the reads.
    async fn pump(&self, at: Endpoint<'_>, socket: &mut Socket<P>, sink: &mut Sink, source: &mut Source) -> Outcome {
        let mut clock = Clock {
            deadline: Instant::now() + FIRST_DATA_TIMEOUT,
            last_data: Instant::now(),
        };
        let mut ping = tokio::time::interval(P::PING_EVERY);
        // The first tick fires at once; the first ping is a cadence away.
        ping.tick().await;
        let mut sync = tokio::time::interval(SYNC_INTERVAL);
        sync.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let ended = tokio::select! {
                () = tokio::time::sleep_until(clock.deadline) => Some(Outcome::Failed(if socket.has_delivered() {
                    StreamError::Idle(P::IDLE)
                } else {
                    StreamError::NoData(FIRST_DATA_TIMEOUT)
                })),
                _ = ping.tick() => self.keepalive(socket, sink).await,
                _ = sync.tick() => self.sync(socket, sink, &mut clock).await,
                read = source.next() => self.read(at, socket, read, &mut clock),
            };
            if let Some(outcome) = ended {
                return outcome;
            }
        }
    }

    /// Send the venue's keepalive, if the meter admits it.
    async fn keepalive(&self, socket: &Socket<P>, sink: &mut Sink) -> Option<Outcome> {
        match socket.ping(&self.protocol, &self.meter, now_ms()) {
            Ok(Some(Keepalive::Message(ping))) => send(sink, vec![ping]).await,
            Ok(Some(Keepalive::Frame)) => match sink.send(Message::Ping(Vec::new().into())).await {
                Ok(()) => None,
                Err(error) => Some(Outcome::Failed(StreamError::Send(error))),
            },
            Ok(None) => None,
            Err(error) => Some(Outcome::Failed(error)),
        }
    }

    /// Bring the live set to the wanted one, and confirm the delivering
    /// streams current while the socket delivers.
    async fn sync(&self, socket: &mut Socket<P>, sink: &mut Sink, clock: &mut Clock) -> Option<Outcome> {
        // Nothing to wait on yet (nothing wanted): the first-data clock
        // starts with the first stream.
        if !socket.has_delivered() && socket.live().is_empty() {
            clock.deadline = Instant::now() + FIRST_DATA_TIMEOUT;
        }
        let now = now_ms();
        let frames = match socket.sync(&self.protocol, &self.meter, now) {
            Ok(frames) => frames,
            Err(error) => return Some(Outcome::Failed(error)),
        };
        self.metrics.set_streams(socket.live().len());
        if let Some(outcome) = send(sink, frames).await {
            return Some(outcome);
        }
        if clock.last_data.elapsed() <= CONFIRM_WINDOW {
            self.protocol.observe(Event::Current(socket.current(), now));
        }
        None
    }

    /// Fold one read: data moves the deadline and the clock; the first data
    /// makes the endpoint healthy; a refused session or a closed socket ends
    /// it.
    fn read(&self, at: Endpoint<'_>, socket: &mut Socket<P>, read: Read, clock: &mut Clock) -> Option<Outcome> {
        let text = match read {
            Some(Ok(Message::Text(text))) => text,
            Some(Ok(Message::Close(_))) | None => return Some(closed(socket.has_delivered())),
            Some(Ok(_)) => return None,
            Some(Err(error)) if socket.has_delivered() => {
                tracing::warn!(endpoint = %diorama_anvil::endpoint_label(at.url), error = %error, "venue websocket read failed; reconnecting");
                return Some(Outcome::Served);
            }
            Some(Err(error)) => return Some(Outcome::Failed(StreamError::Read(error))),
        };
        clock.deadline = Instant::now() + P::IDLE;
        match socket.handle(&self.protocol, &self.meter, &text, now_ms()) {
            Handled::Data { first } => {
                clock.last_data = Instant::now();
                if first {
                    self.pool.record_success(at.index, now_ms());
                    self.metrics.went_live();
                    self.protocol.observe(Event::Live);
                    tracing::info!(endpoint = %diorama_anvil::endpoint_label(at.url), "venue websocket live");
                }
                None
            }
            Handled::Refused(streams) => {
                tracing::warn!(endpoint = %diorama_anvil::endpoint_label(at.url), ?streams, "venue refused streams; keeping the session");
                None
            }
            Handled::Failed(error) => Some(Outcome::Failed(StreamError::Refused(error))),
            Handled::Saturated(dropped) => {
                tracing::warn!(endpoint = %diorama_anvil::endpoint_label(at.url), dropped = dropped.len(), "the venue holds all the subscriptions it allows the IP; the undelivered ones dropped, subscribing paused");
                None
            }
            Handled::Closing => {
                tracing::info!(endpoint = %diorama_anvil::endpoint_label(at.url), "the venue is closing the websocket; reconnecting");
                Some(Outcome::Served)
            }
            Handled::Quiet => None,
        }
    }
}

/// Send `frames` in order; a send fault fails the session.
async fn send(sink: &mut Sink, frames: Vec<String>) -> Option<Outcome> {
    for frame in frames {
        if let Err(error) = sink.send(Message::Text(frame.into())).await {
            return Some(Outcome::Failed(StreamError::Send(error)));
        }
    }
    None
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
