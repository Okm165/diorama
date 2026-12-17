use super::*;
use diorama_market::meter::UpstreamLimits;
use std::sync::Mutex;

/// A venue of numbered streams: `want` is what the sim wants, a refused
/// stream is no longer wanted, and every text frame is a word of the test's.
#[derive(Default)]
pub(crate) struct Toy {
    pub(crate) want: Mutex<BTreeSet<u32>>,
    pub(crate) refused: Mutex<Vec<u32>>,
    pub(crate) downs: Mutex<u32>,
    /// Keep alive with websocket ping frames (Lighter's way), not messages.
    pub(crate) frame_ping: bool,
}

impl Protocol for Toy {
    type Stream = u32;
    type Socket = BTreeSet<u32>;
    const PING_EVERY: Duration = Duration::from_secs(30);
    /// Short, so a session law can watch a socket go idle.
    const IDLE: Duration = Duration::from_secs(1);

    fn opening(&self) -> Result<Vec<String>, serde_json::Error> {
        Ok(vec!["open".to_string()])
    }

    fn ping(&self) -> Result<Keepalive, serde_json::Error> {
        Ok(if self.frame_ping { Keepalive::Frame } else { Keepalive::Message("ping".to_string()) })
    }

    fn desired(&self, _now_ms: u64) -> BTreeSet<u32> {
        self.want.lock().unwrap().clone()
    }

    fn request(&self, op: &Op<u32>) -> Result<String, serde_json::Error> {
        Ok(match op {
            Op::Subscribe(n) => format!("sub {n}"),
            Op::Unsubscribe(n) => format!("unsub {n}"),
        })
    }

    fn fold(&self, text: &str, live: &BTreeSet<u32>, socket: &mut BTreeSet<u32>, _now_ms: u64) -> Frame<u32> {
        let (word, n) = text.split_once(' ').unwrap_or((text, "0"));
        let n: u32 = n.parse().unwrap_or(0);
        match word {
            "data" => Frame::Data,
            "of" => {
                if live.contains(&n) {
                    socket.insert(n);
                }
                Frame::Of(n)
            }
            "gap" => Frame::Resync(n),
            "refuse" => Frame::Refused(vec![n]),
            "fail" => Frame::Failed(n.to_string()),
            "closing" => Frame::Closing,
            "full" => Frame::Saturated,
            "held" => Frame::Confirmed(n),
            _ => Frame::Control,
        }
    }

    fn forget(&self, socket: &mut BTreeSet<u32>, stream: &u32) {
        socket.remove(stream);
    }

    fn observe(&self, event: Event<'_, u32>) {
        match event {
            Event::Refused(n, _) => {
                self.want.lock().unwrap().remove(n);
                self.refused.lock().unwrap().push(*n);
            }
            Event::Down => *self.downs.lock().unwrap() += 1,
            Event::Live | Event::Synced(_) => {}
        }
    }
}

pub(crate) fn limits(subscriptions: u32, messages: u32) -> UpstreamLimits {
    UpstreamLimits {
        rest_per_minute: 60,
        ws_connections: 2,
        ws_connects_per_minute: 30,
        ws_subscriptions: subscriptions,
        ws_messages_per_minute: messages,
    }
}

fn toy(want: impl IntoIterator<Item = u32>) -> Toy {
    let toy = Toy::default();
    toy.want.lock().unwrap().extend(want);
    toy
}

/// Law: a sync sends only what the venue's limits admit: no more
/// subscriptions than the IP may hold, no more client messages than the
/// minute allows; the rest waits for a later sync, and nothing it did not
/// send is counted as live.
#[test]
fn a_sync_sends_only_what_the_venues_limits_admit() {
    let toy = toy(0..10);
    let meter = Meter::new(limits(3, 1_000), 0);
    let mut socket = Socket::<Toy>::default();
    assert_eq!(socket.sync(&toy, &meter, 0).unwrap(), ["sub 0", "sub 1", "sub 2"]);
    assert_eq!(socket.held(), 3);
    assert!(socket.sync(&toy, &meter, 1).unwrap().is_empty(), "every slot is held");

    let meter = Meter::new(limits(1_000, 5), 0);
    let mut socket = Socket::<Toy>::default();
    assert_eq!(socket.sync(&toy, &meter, 0).unwrap().len(), 5);
    assert!(socket.sync(&toy, &meter, 1_000).unwrap().is_empty(), "the minute's messages are spent");
    assert!(socket.ping(&toy, &meter, 1_000).unwrap().is_none(), "a ping too");
    assert_eq!(socket.sync(&toy, &meter, 60_000).unwrap().len(), 5, "the window slid");
    assert_eq!(socket.held(), 10);
}

/// Law: a stream whose sequence broke is unsubscribed and subscribed again
/// (the venue sends a fresh snapshot), and what the socket kept for it is
/// forgotten.
#[test]
fn a_broken_stream_is_resubscribed_for_a_fresh_snapshot() {
    let toy = toy([1]);
    let meter = Meter::new(limits(10, 100), 0);
    let mut socket = Socket::<Toy>::default();
    assert_eq!(socket.sync(&toy, &meter, 0).unwrap(), ["sub 1"]);
    assert_eq!(socket.handle(&toy, &meter, "of 1", 0), Handled::Data { first: true });
    assert!(socket.seen().contains(&1));
    assert_eq!(socket.handle(&toy, &meter, "gap 1", 0), Handled::Quiet);
    assert_eq!(socket.sync(&toy, &meter, 0).unwrap(), ["unsub 1", "sub 1"]);
    assert!(socket.pending_resync().is_empty());
    assert!(socket.seen().is_empty(), "not current until it delivers again");
    assert!(socket.venue_mut().is_empty(), "its snapshot is forgotten");
    assert_eq!(socket.held(), 1);
}

/// Law: a stream the venue refused leaves the live set and frees its slot
/// (the venue does not hold it), the protocol is told, and the socket keeps
/// serving the others.
#[test]
fn a_refused_stream_leaves_the_live_set_and_frees_its_slot() {
    let toy = toy([1, 2]);
    let meter = Meter::new(limits(1, 100), 0);
    let mut socket = Socket::<Toy>::default();
    assert_eq!(socket.sync(&toy, &meter, 0).unwrap(), ["sub 1"]);
    assert_eq!(socket.handle(&toy, &meter, "refuse 1", 0), Handled::Refused(vec![1]));
    assert!(socket.live().is_empty());
    assert_eq!(*toy.refused.lock().unwrap(), [1]);
    assert_eq!(socket.sync(&toy, &meter, 0).unwrap(), ["sub 2"], "the freed slot serves the next stream");
    assert_eq!(meter.open().1, 1);
}

/// Law: a fresh socket carries nothing, so a reconnect resubscribes the whole
/// wanted set; the first data is the socket's first only once.
#[test]
fn a_reconnect_resubscribes_the_wanted_set() {
    let toy = toy([1, 2]);
    let meter = Meter::new(limits(10, 100), 0);
    let mut first = Socket::<Toy>::default();
    let before = first.sync(&toy, &meter, 0).unwrap();
    assert_eq!(first.handle(&toy, &meter, "data", 0), Handled::Data { first: true });
    assert_eq!(first.handle(&toy, &meter, "data", 0), Handled::Data { first: false });
    meter.disconnected(first.held());
    let mut second = Socket::<Toy>::default();
    assert_eq!(second.sync(&toy, &meter, 0).unwrap(), before);
    assert_eq!(meter.open().1, 2, "the closed socket's subscriptions were released");
}

/// The diff: unsubscribes first, then subscribes; a fresh socket (empty live
/// set) is a full resubscribe.
#[test]
fn the_plan_diffs_desired_against_live_and_a_reconnect_resubscribes_all() {
    let desired: BTreeSet<&str> = ["a", "b"].into_iter().collect();
    let live: BTreeSet<&str> = ["a", "gone"].into_iter().collect();
    assert_eq!(plan(&desired, &live), [Op::Unsubscribe("gone"), Op::Subscribe("b")]);
    assert!(plan(&desired, &desired).is_empty());
    let reconnected = plan(&desired, &BTreeSet::new());
    assert_eq!(reconnected.len(), 2);
    assert!(reconnected.iter().all(|op| matches!(op, Op::Subscribe(_))));
}

/// Law: a keepalive that is a websocket ping frame is not a counted message
/// (Lighter's docs): it goes out with the minute's messages spent, where a
/// message keepalive waits.
#[test]
fn a_ping_frame_is_not_a_counted_message() {
    let meter = Meter::new(limits(10, 0), 0);
    let socket = Socket::<Toy>::default();
    assert_eq!(socket.ping(&Toy::default(), &meter, 0).unwrap(), None, "a message waits");
    let framed = Toy { frame_ping: true, ..Toy::default() };
    assert_eq!(socket.ping(&framed, &meter, 0).unwrap(), Some(Keepalive::Frame));
}

/// Law: when the venue says the IP holds all the subscriptions it allows,
/// the streams that never delivered are dropped (their slots freed), the
/// delivering ones kept, and no subscription is added for the pause; after
/// it, the wanted set is subscribed again.
#[test]
fn a_full_ip_drops_the_undelivered_and_pauses_subscribing() {
    let toy = toy([1, 2, 3]);
    let meter = Meter::new(limits(10, 100), 0);
    let mut socket = Socket::<Toy>::default();
    assert_eq!(socket.sync(&toy, &meter, 0).unwrap().len(), 3);
    socket.handle(&toy, &meter, "of 1", 0);
    assert_eq!(socket.handle(&toy, &meter, "full", 1_000), Handled::Saturated(vec![2, 3]));
    assert_eq!(socket.live().iter().copied().collect::<Vec<_>>(), [1], "the delivering one kept");
    assert_eq!(meter.open().1, 1, "the dropped ones' slots freed");
    assert!(socket.sync(&toy, &meter, 1_000 + 9_999).unwrap().is_empty(), "paused");
    assert_eq!(socket.sync(&toy, &meter, 1_000 + 10_000).unwrap(), ["sub 2", "sub 3"], "after the pause");
}

/// Law (2026-12-17): a stream the venue says it holds stays live: it is not
/// data (the socket has not delivered), never a refusal, and when the venue
/// next says the IP is full it is kept beside the delivering ones; the word
/// of a stream the socket does not carry changes nothing.
#[test]
fn a_confirmed_stream_stays_live_through_a_full_ip() {
    let toy = toy([1, 2, 3]);
    let meter = Meter::new(limits(10, 100), 0);
    let mut socket = Socket::<Toy>::default();
    assert_eq!(socket.sync(&toy, &meter, 0).unwrap().len(), 3);
    assert_eq!(socket.handle(&toy, &meter, "held 2", 0), Handled::Quiet);
    assert_eq!(socket.handle(&toy, &meter, "held 9", 0), Handled::Quiet);
    assert!(!socket.has_delivered(), "a confirmation is not data");
    assert_eq!(socket.confirmed().iter().copied().collect::<Vec<_>>(), [2]);
    assert!(toy.refused.lock().unwrap().is_empty());
    socket.handle(&toy, &meter, "of 1", 0);
    assert_eq!(socket.handle(&toy, &meter, "full", 0), Handled::Saturated(vec![3]));
    assert_eq!(socket.live().iter().copied().collect::<Vec<_>>(), [1, 2], "the delivering and the confirmed are held by the venue");
    assert_eq!(meter.open().1, 2);
}

/// Law (2026-12-17: 415 subscribes every 11 s, the venue's whole message
/// minute, while it kept saying the IP was full): the refusals of one wave
/// start one pause; each pause that ends in the same answer doubles the
/// next, up to [`SATURATED_PAUSE_MAX`]; a subscribe the venue takes again
/// starts the count over.
#[test]
fn a_full_ip_is_asked_again_less_often_while_it_stays_full() {
    let toy = toy([1, 2]);
    let meter = Meter::new(limits(10, 1_000), 0);
    let mut socket = Socket::<Toy>::default();
    let mut now = 0;
    assert_eq!(socket.sync(&toy, &meter, now).unwrap().len(), 2);
    for pause in [10_000, 20_000, 40_000, 60_000, 60_000] {
        socket.handle(&toy, &meter, "full", now);
        assert_eq!(socket.handle(&toy, &meter, "full", now + 1), Handled::Saturated(vec![]), "the wave's echo");
        assert!(socket.sync(&toy, &meter, now + pause - 1).unwrap().is_empty(), "paused {pause} ms");
        now += pause;
        assert_eq!(socket.sync(&toy, &meter, now).unwrap(), ["sub 1", "sub 2"], "asked again after {pause} ms");
    }
    socket.handle(&toy, &meter, "of 1", now);
    socket.handle(&toy, &meter, "full", now);
    assert!(socket.sync(&toy, &meter, now + 9_999).unwrap().is_empty());
    assert_eq!(socket.sync(&toy, &meter, now + 10_000).unwrap(), ["sub 2"], "the venue took one: back to the first pause");
}

/// D06. Law: only a carried stream's own data is an observation. A pong is
/// the socket alive, never market data; a frame of a stream the socket never
/// subscribed is no data either, and neither makes the socket one that has
/// delivered; one stream's data says nothing of another (a subscribed stream
/// that has not delivered, a quiet symbol, stays unseen while its neighbour
/// delivers); after its unsubscribe, a late frame of the old subscription is
/// no data, brings nothing back, and its slot is released on the meter.
#[test]
fn a_pong_an_unknown_stream_a_quiet_stream_and_a_late_frame_are_no_observation() {
    let toy = toy([1, 2]);
    let meter = Meter::new(limits(10, 100), 0);
    let mut socket = Socket::<Toy>::default();
    assert_eq!(socket.sync(&toy, &meter, 0).unwrap(), ["sub 1", "sub 2"]);
    assert_eq!(socket.handle(&toy, &meter, "pong", 0), Handled::Quiet);
    assert_eq!(socket.handle(&toy, &meter, "of 9", 0), Handled::Quiet, "a stream the socket does not carry");
    assert!(!socket.has_delivered() && socket.seen().is_empty() && socket.venue_mut().is_empty(), "neither is market data, and nothing was folded");
    assert_eq!(socket.handle(&toy, &meter, "of 1", 0), Handled::Data { first: true });
    assert_eq!(socket.handle(&toy, &meter, "of 1", 1), Handled::Data { first: false });
    assert_eq!(socket.seen().iter().copied().collect::<Vec<_>>(), [1], "2 is subscribed but quiet: 1's data is not 2's");
    toy.want.lock().unwrap().remove(&1);
    assert_eq!(socket.sync(&toy, &meter, 0).unwrap(), ["unsub 1"]);
    assert_eq!(meter.open().1, 1, "the unsubscribed slot is released");
    assert_eq!(socket.handle(&toy, &meter, "of 1", 0), Handled::Quiet, "a late frame of the old subscription is no data");
    assert!(socket.seen().is_empty() && !socket.live().contains(&1) && socket.venue_mut().is_empty());
    assert!(socket.sync(&toy, &meter, 0).unwrap().is_empty(), "nor a reason to subscribe again");
}

/// [`Toy`] behind a venue that lets three messages be in flight.
#[derive(Default)]
struct Narrow(Toy);

impl Protocol for Narrow {
    type Stream = u32;
    type Socket = BTreeSet<u32>;
    const PING_EVERY: Duration = Toy::PING_EVERY;
    const IDLE: Duration = Toy::IDLE;
    const MAX_INFLIGHT: usize = 3;

    fn opening(&self) -> Result<Vec<String>, serde_json::Error> {
        Ok(Vec::new())
    }
    fn ping(&self) -> Result<Keepalive, serde_json::Error> {
        self.0.ping()
    }
    fn desired(&self, now_ms: u64) -> BTreeSet<u32> {
        self.0.desired(now_ms)
    }
    fn request(&self, op: &Op<u32>) -> Result<String, serde_json::Error> {
        self.0.request(op)
    }
    fn fold(&self, text: &str, live: &BTreeSet<u32>, socket: &mut BTreeSet<u32>, now_ms: u64) -> Frame<u32> {
        self.0.fold(text, live, socket, now_ms)
    }
    fn forget(&self, socket: &mut BTreeSet<u32>, stream: &u32) {
        self.0.forget(socket, stream);
    }
    fn observe(&self, event: Event<'_, u32>) {
        self.0.observe(event);
    }
}

/// Law: a sync never puts more in flight than the venue allows (Lighter's
/// 50, measured 2026-12-13 13:11Z: a reconnect sent its whole wanted set in
/// one burst, the venue answered `30009 Too Many Websocket Messages!` 21
/// times and closed the socket). A subscription is in flight until its
/// stream's first frame, a refusal, or the window; the rest wait for a later
/// sync, and the whole set is subscribed in waves.
#[test]
fn a_sync_puts_no_more_in_flight_than_the_venue_allows() {
    let narrow = Narrow(toy(0..8));
    let meter = Meter::new(limits(1_000, 1_000), 0);
    let mut socket = Socket::<Narrow>::default();
    assert_eq!(socket.sync(&narrow, &meter, 0).unwrap(), ["sub 0", "sub 1", "sub 2"]);
    assert!(socket.sync(&narrow, &meter, 1_000).unwrap().is_empty(), "three in flight: nothing more");

    socket.handle(&narrow, &meter, "of 0", 1_500);
    socket.handle(&narrow, &meter, "refuse 1", 1_500);
    assert_eq!(socket.sync(&narrow, &meter, 2_000).unwrap(), ["sub 3", "sub 4"], "an answer frees its place");

    let window = u64::try_from(INFLIGHT_WINDOW.as_millis()).unwrap();
    assert!(socket.sync(&narrow, &meter, window - 1).unwrap().is_empty());
    assert_eq!(socket.sync(&narrow, &meter, window).unwrap(), ["sub 5"], "stream 2 never answered: its place lapses");
    assert_eq!(socket.sync(&narrow, &meter, 2_000 + window).unwrap(), ["sub 6", "sub 7"]);
    assert_eq!(socket.live().len(), 7, "every wanted stream subscribed, 1 refused");
}
