//! The venue-independent half of a followed websocket: what one socket
//! carries, and the requests that bring it to what the venue's follower
//! wants, inside the venue's limits.
//!
//! A socket starts with an empty live set, so a reconnect resubscribes the
//! whole wanted set with no extra code. Each sync diffs the wanted streams
//! against the live ones ([`plan`]: unsubscribes first, they free slots) and
//! sends only what the upstream IP's meter admits: a subscribe needs a
//! subscription slot and a client message, an unsubscribe a message; the rest
//! waits for the next sync. It also sends no more than the venue lets a
//! client have in flight ([`Protocol::MAX_INFLIGHT`]): a subscription counts
//! from its send until its stream's first frame, a refusal, or
//! [`INFLIGHT_WINDOW`], so a reconnect resubscribes in waves the venue
//! accepts, never one burst it answers with errors and a close. A stream whose sequence broke is unsubscribed and
//! subscribed again for a fresh snapshot; a stream the venue refused leaves
//! the live set and its slot is freed. A stream the venue says it holds (its
//! acknowledgement, its "already subscribed") is live, never refused; when the
//! venue says the IP is full, only the streams that neither delivered nor
//! were confirmed leave the live set, since the venue still holds the others.
//!
//! A frame is a stream's data only while the socket carries that stream: one
//! of a stream it never subscribed, or a late one after its unsubscribe, is
//! alive-but-not-data, exactly as a pong is. And a stream's data says nothing
//! of any other stream: the socket keeps no notion of a stream being current
//! because its neighbours deliver. How fresh a stream's value is belongs to
//! whoever holds the value, stamped by that stream's own frames (a venue
//! sim's price plane, `diorama_market::plane`).
//!
//! Pure: the time is handed in; the only shared state touched is the meter
//! and what the venue's [`Protocol`] folds.
use crate::error::StreamError;
use diorama_market::meter::Meter;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;
use std::time::Duration;

/// One venue's websocket wire, implemented once per venue in its adapter:
/// its frames, how a push decodes and folds into the sim, which streams the
/// sim wants. Everything else about following the venue is the shared
/// [`Socket`] and [`crate::Follower`].
pub trait Protocol: Send + Sync + 'static {
    /// One upstream subscription (a channel of a market), in the venue's
    /// terms.
    type Stream: Ord + Clone + Debug + Send + Sync + 'static;
    /// What one socket of the venue keeps beside its live set (the books its
    /// diffs apply to). A fresh socket starts from the default.
    type Socket: Default + Send;
    /// The venue's keepalive cadence: a ping is sent this often.
    const PING_EVERY: Duration;
    /// The longest a healthy socket of this venue goes without data: its own
    /// bound on the server's sends, with a margin. Past it the socket is
    /// half-open, whatever pongs it still answers.
    const IDLE: Duration;
    /// The most client messages the venue lets a socket have in flight (sent,
    /// not yet answered); a sync sends no more ([`Socket::sync`]). Unbounded
    /// unless the venue states a bound.
    const MAX_INFLIGHT: usize = usize::MAX;
    /// How long the venue keeps counting a closed socket's subscriptions
    /// against the IP: the follower's meter holds them that long
    /// (`Meter::disconnected_until`), so a reconnect asks for no more than
    /// the venue still allows. None unless the venue is known to.
    const RELEASE_AFTER_CLOSE: Duration = Duration::ZERO;

    /// The subscriptions every socket opens with, whatever is wanted (a
    /// venue-wide channel).
    ///
    /// # Errors
    /// A frame that does not encode.
    fn opening(&self) -> Result<Vec<String>, serde_json::Error>;

    /// The venue's keepalive.
    ///
    /// # Errors
    /// A frame that does not encode.
    fn ping(&self) -> Result<Keepalive, serde_json::Error>;

    /// The streams the sim wants carried at `now_ms`.
    fn desired(&self, now_ms: u64) -> BTreeSet<Self::Stream>;

    /// The frame of one change of the live set.
    ///
    /// # Errors
    /// A frame that does not encode.
    fn request(&self, op: &Op<Self::Stream>) -> Result<String, serde_json::Error>;

    /// Decode one text frame, fold its data into the sim, and say what it
    /// was. `live` is what the socket carries: a refusal names one of it,
    /// and a frame of a stream outside it is folded nowhere.
    fn fold(
        &self,
        text: &str,
        live: &BTreeSet<Self::Stream>,
        socket: &mut Self::Socket,
        now_ms: u64,
    ) -> Frame<Self::Stream>;

    /// Forget what the socket kept for `stream`: it left the live set.
    fn forget(&self, socket: &mut Self::Socket, stream: &Self::Stream);

    /// What happened to the socket, for the sim's gauges, freshness and
    /// refusals.
    fn observe(&self, event: Event<'_, Self::Stream>);
}

/// How a venue's socket is kept alive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Keepalive {
    /// An application message (Hyperliquid's `{"method":"ping"}`): a client
    /// message the venue counts against the IP's minute.
    Message(String),
    /// A websocket ping frame (Lighter's docs: a ping frame keeps the socket
    /// alive and is not counted against the message limit).
    Frame,
}

/// One change of a socket's live set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op<S> {
    Subscribe(S),
    Unsubscribe(S),
}

/// What one decoded frame was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame<S> {
    /// Data that updated the sim, of no stream the socket tracks one by one
    /// (a venue-wide channel, a context).
    Data,
    /// Data of this stream: it is delivering. Of a stream the socket does
    /// not carry, it is no data ([`Handled::Quiet`]). Every stream that
    /// delivers its own data says so with this, whatever its channel (a
    /// book, a context, a tape): a stream that delivered is one the venue
    /// holds, which is what [`Frame::Saturated`] keeps.
    Of(S),
    /// The venue holds this stream on the socket, by its own word (its
    /// acknowledgement, or its answer to a repeated subscribe: Hyperliquid's
    /// "Already subscribed"). Not data, never a refusal: the stream stays
    /// live.
    Confirmed(S),
    /// The stream's sequence broke (a diff with no snapshot, a gap): it is
    /// resubscribed for a fresh snapshot.
    Resync(S),
    /// The venue refused these streams; the socket keeps serving the others.
    Refused(Vec<S>),
    /// The venue refused the session itself: the endpoint is rotated.
    Failed(String),
    /// The venue is closing the socket on purpose (a server going down for a
    /// deploy): the session was served, and the follower reconnects at once.
    Closing,
    /// The venue holds as many subscriptions for the IP as it allows (another
    /// socket of the IP still counted: a pod's predecessor in its last
    /// seconds, a reconnect's old socket): the subscriptions neither
    /// delivered nor confirmed are taken as refused, and adding more waits
    /// [`SATURATED_PAUSE`], doubled for each pause that ends in the same
    /// answer up to [`SATURATED_PAUSE_MAX`]; the session is kept.
    Saturated,
    /// A pong, an acknowledgement, an unknown channel: alive, not data.
    Control,
}

/// How long a sent subscription counts as in flight without an answer: a
/// stream that sends nothing on subscribe must not hold the venue's in-flight
/// bound for ever.
pub const INFLIGHT_WINDOW: Duration = Duration::from_secs(5);

/// How long a socket adds no subscription after the venue said the IP holds
/// all it allows.
pub const SATURATED_PAUSE: Duration = Duration::from_secs(10);

/// The longest pause after the venue said the IP is full again and again:
/// each retry wave is a client message per stream (measured 2026-12-17: 415
/// subscribes every 11 s, the whole 2,000-message minute), so the waves
/// thin out while the venue keeps refusing.
pub const SATURATED_PAUSE_MAX: Duration = Duration::from_secs(60);

/// What happened to a socket, told to the venue's [`Protocol::observe`].
#[derive(Debug)]
pub enum Event<'a, S> {
    /// The socket delivered its first data.
    Live,
    /// The socket is gone; the follower reconnects.
    Down,
    /// The live set after a sync.
    Synced(&'a BTreeSet<S>),
    /// The venue refused this stream at the time given.
    Refused(&'a S, u64),
}

/// What one text frame did to the socket.
#[derive(Debug, PartialEq, Eq)]
pub enum Handled<S> {
    /// Data was folded; `first` when it was the socket's first.
    Data { first: bool },
    /// The venue refused these streams (already out of the live set).
    Refused(Vec<S>),
    /// The venue refused the session.
    Failed(String),
    /// The venue is closing the socket on purpose.
    Closing,
    /// The venue holds all the subscriptions it allows the IP: these, never
    /// delivered, were dropped, and subscribing pauses.
    Saturated(Vec<S>),
    /// Alive, but not data.
    Quiet,
}

/// The diff from a socket's live set to the wanted one: unsubscribes first
/// (they free slots), then subscribes, each in the set's order. Pure.
pub fn plan<S: Ord + Clone>(desired: &BTreeSet<S>, live: &BTreeSet<S>) -> Vec<Op<S>> {
    let mut ops: Vec<Op<S>> = live.difference(desired).cloned().map(Op::Unsubscribe).collect();
    ops.extend(desired.difference(live).cloned().map(Op::Subscribe));
    ops
}

/// What one socket carries and has seen. A fresh socket carries nothing.
pub struct Socket<P: Protocol> {
    /// The streams subscribed (as sent).
    live: BTreeSet<P::Stream>,
    /// The live streams that delivered at least one frame.
    seen: BTreeSet<P::Stream>,
    /// The live streams the venue said it holds ([`Frame::Confirmed`]).
    confirmed: BTreeSet<P::Stream>,
    /// Streams whose sequence broke: the next sync resubscribes them.
    resync: BTreeSet<P::Stream>,
    /// The opening subscriptions held.
    opened: u32,
    /// When the opening frames were sent (ms): in flight until the window.
    opened_at: u64,
    /// The subscriptions sent and not yet answered, each with when it was
    /// sent (ms): the in-flight bound counts these.
    inflight: BTreeMap<P::Stream, u64>,
    /// No subscription is added before this (ms): the venue said the IP is
    /// full.
    paused_until: u64,
    /// The pauses in a row that ended in the venue saying the IP is full
    /// again: the next pause is doubled this many times.
    saturations: u32,
    /// Whether the socket delivered data (a healthy endpoint, whatever
    /// happens next).
    delivered: bool,
    /// The venue's own per-socket state.
    venue: P::Socket,
}

impl<P: Protocol> Default for Socket<P> {
    fn default() -> Self {
        Self {
            live: BTreeSet::new(),
            seen: BTreeSet::new(),
            confirmed: BTreeSet::new(),
            resync: BTreeSet::new(),
            opened: 0,
            opened_at: 0,
            inflight: BTreeMap::new(),
            paused_until: 0,
            saturations: 0,
            delivered: false,
            venue: P::Socket::default(),
        }
    }
}

impl<P: Protocol> Socket<P> {
    /// The opening frames, if the meter admits their subscriptions and
    /// messages; `None` when it does not (do not open now).
    ///
    /// # Errors
    /// A frame that does not encode.
    pub fn open(&mut self, protocol: &P, meter: &Meter, now_ms: u64) -> Result<Option<Vec<String>>, StreamError> {
        let frames = protocol.opening().map_err(StreamError::Encode)?;
        let n = u32::try_from(frames.len()).unwrap_or(u32::MAX);
        if !meter.try_subscribe(n, now_ms) {
            return Ok(None);
        }
        if meter.take_messages(n, now_ms) < n {
            meter.unsubscribed(n);
            return Ok(None);
        }
        self.opened = n;
        self.opened_at = now_ms;
        Ok(Some(frames))
    }

    /// The keepalive, if the meter admits it (a ping frame is not a counted
    /// message); `None` skips this ping (the next one is a cadence away).
    ///
    /// # Errors
    /// A frame that does not encode.
    pub fn ping(&self, protocol: &P, meter: &Meter, now_ms: u64) -> Result<Option<Keepalive>, StreamError> {
        let ping = protocol.ping().map_err(StreamError::Encode)?;
        let admitted = matches!(ping, Keepalive::Frame) || meter.take_messages(1, now_ms) == 1;
        Ok(admitted.then_some(ping))
    }

    /// The frames that bring the live set to the wanted one, as far as the
    /// meter and the venue's in-flight bound admit (the rest waits for the
    /// next sync). Updates the live set as if the frames were sent, and tells
    /// the protocol the result.
    ///
    /// # Errors
    /// A frame that does not encode.
    pub fn sync(&mut self, protocol: &P, meter: &Meter, now_ms: u64) -> Result<Vec<String>, StreamError> {
        let mut frames = Vec::new();
        let mut room = P::MAX_INFLIGHT.saturating_sub(self.in_flight(now_ms));
        for stream in std::mem::take(&mut self.resync) {
            if !self.live.contains(&stream) {
                continue;
            }
            if room == 0 {
                // Not sent: the next sync resubscribes it.
                self.resync.insert(stream);
                continue;
            }
            let op = Op::Unsubscribe(stream);
            let frame = protocol.request(&op).map_err(StreamError::Encode)?;
            if !admit(&op, meter, now_ms) {
                break;
            }
            frames.push(frame);
            room -= 1;
            self.apply(protocol, meter, op, now_ms);
        }
        for op in plan(&protocol.desired(now_ms), &self.live) {
            if room == 0 || (matches!(op, Op::Subscribe(_)) && now_ms < self.paused_until) {
                break;
            }
            let frame = protocol.request(&op).map_err(StreamError::Encode)?;
            if !admit(&op, meter, now_ms) {
                break;
            }
            frames.push(frame);
            room -= 1;
            self.apply(protocol, meter, op, now_ms);
        }
        protocol.observe(Event::Synced(&self.live));
        Ok(frames)
    }

    /// The messages in flight at `now_ms`: the opening frames and the
    /// subscriptions sent inside [`INFLIGHT_WINDOW`] and not yet answered.
    fn in_flight(&mut self, now_ms: u64) -> usize {
        let window = u64::try_from(INFLIGHT_WINDOW.as_millis()).unwrap_or(u64::MAX);
        self.inflight.retain(|_, at| now_ms.saturating_sub(*at) < window);
        let opening = if now_ms.saturating_sub(self.opened_at) < window { self.opened as usize } else { 0 };
        self.inflight.len() + opening
    }

    /// One admitted change, applied to the live set.
    fn apply(&mut self, protocol: &P, meter: &Meter, op: Op<P::Stream>, now_ms: u64) {
        match op {
            Op::Subscribe(stream) => {
                self.inflight.insert(stream.clone(), now_ms);
                self.live.insert(stream);
            }
            Op::Unsubscribe(stream) => {
                self.drop_stream(protocol, &stream);
                meter.unsubscribed(1);
            }
        }
    }

    /// The stream leaves the socket: no longer live, seen or kept.
    fn drop_stream(&mut self, protocol: &P, stream: &P::Stream) -> bool {
        self.seen.remove(stream);
        self.confirmed.remove(stream);
        self.inflight.remove(stream);
        protocol.forget(&mut self.venue, stream);
        self.live.remove(stream)
    }

    /// Fold one text frame and keep the socket's books: a delivering stream
    /// is seen, a frame of a stream the socket does not carry is no data, a
    /// broken stream waits for the next sync's resubscribe, a refused one
    /// leaves the live set (its slot freed, the protocol told).
    pub fn handle(&mut self, protocol: &P, meter: &Meter, text: &str, now_ms: u64) -> Handled<P::Stream> {
        match protocol.fold(text, &self.live, &mut self.venue, now_ms) {
            Frame::Of(stream) => {
                if !self.live.contains(&stream) {
                    return Handled::Quiet;
                }
                self.answered(&stream);
                self.seen.insert(stream);
                self.data()
            }
            Frame::Data => self.data(),
            Frame::Confirmed(stream) => {
                if self.live.contains(&stream) {
                    self.answered(&stream);
                    self.confirmed.insert(stream);
                }
                Handled::Quiet
            }
            Frame::Resync(stream) => {
                self.resync.insert(stream);
                Handled::Quiet
            }
            Frame::Refused(streams) => {
                for stream in &streams {
                    if self.drop_stream(protocol, stream) {
                        meter.unsubscribed(1);
                    }
                    protocol.observe(Event::Refused(stream, now_ms));
                }
                Handled::Refused(streams)
            }
            Frame::Failed(error) => Handled::Failed(error),
            Frame::Closing => Handled::Closing,
            Frame::Saturated => {
                // The venue holds what delivered or what it confirmed; only
                // the rest is taken as refused.
                let unheld: Vec<P::Stream> = self.live.iter().filter(|s| !self.seen.contains(*s) && !self.confirmed.contains(*s)).cloned().collect();
                for stream in &unheld {
                    if self.drop_stream(protocol, stream) {
                        meter.unsubscribed(1);
                    }
                }
                // One wave is answered with one refusal per subscribe: only
                // the first of them (no pause running) starts a pause.
                if now_ms >= self.paused_until {
                    self.paused_until = now_ms.saturating_add(saturated_pause(self.saturations));
                    self.saturations = self.saturations.saturating_add(1);
                }
                Handled::Saturated(unheld)
            }
            Frame::Control => Handled::Quiet,
        }
    }

    /// The venue answered a subscribe of `stream` with the stream itself (its
    /// data or its word): it is no longer in flight, and an IP the venue
    /// called full is taking subscriptions again.
    fn answered(&mut self, stream: &P::Stream) {
        if self.inflight.remove(stream).is_some() {
            self.saturations = 0;
        }
    }

    /// Data arrived: whether it was the socket's first.
    fn data(&mut self) -> Handled<P::Stream> {
        let first = !self.delivered;
        self.delivered = true;
        Handled::Data { first }
    }

    /// The subscriptions the socket holds (released when it closes).
    #[must_use]
    pub fn held(&self) -> u32 {
        u32::try_from(self.live.len()).unwrap_or(u32::MAX).saturating_add(self.opened)
    }

    /// The streams subscribed.
    #[must_use]
    pub fn live(&self) -> &BTreeSet<P::Stream> {
        &self.live
    }

    /// The live streams that delivered at least one frame.
    #[must_use]
    pub fn seen(&self) -> &BTreeSet<P::Stream> {
        &self.seen
    }

    /// The live streams the venue said it holds.
    #[must_use]
    pub fn confirmed(&self) -> &BTreeSet<P::Stream> {
        &self.confirmed
    }

    /// The streams the next sync resubscribes.
    #[must_use]
    pub fn pending_resync(&self) -> &BTreeSet<P::Stream> {
        &self.resync
    }

    /// Whether the socket has delivered data.
    #[must_use]
    pub fn has_delivered(&self) -> bool {
        self.delivered
    }

    /// The venue's own per-socket state.
    pub fn venue_mut(&mut self) -> &mut P::Socket {
        &mut self.venue
    }
}

/// The pause after the venue said the IP is full, the `streak`-th time in a
/// row (ms): [`SATURATED_PAUSE`] doubled per earlier one, at most
/// [`SATURATED_PAUSE_MAX`]. Pure.
fn saturated_pause(streak: u32) -> u64 {
    let base = u64::try_from(SATURATED_PAUSE.as_millis()).unwrap_or(u64::MAX);
    let max = u64::try_from(SATURATED_PAUSE_MAX.as_millis()).unwrap_or(u64::MAX);
    base.saturating_mul(1u64 << streak.min(16)).min(max)
}

/// Whether the meter admits `op`: a subscribe takes a subscription slot and a
/// message, an unsubscribe a message; nothing is taken when it does not fit.
fn admit<S>(op: &Op<S>, meter: &Meter, now_ms: u64) -> bool {
    let subscribe = matches!(op, Op::Subscribe(_));
    if subscribe && !meter.try_subscribe(1, now_ms) {
        return false;
    }
    if meter.take_messages(1, now_ms) == 1 {
        return true;
    }
    if subscribe {
        meter.unsubscribed(1);
    }
    false
}

#[cfg(test)]
#[path = "stream_tests.rs"]
pub(crate) mod tests;
