//! The relay: a sim's answer to a read it has no tape of its own for (a
//! candle window, recent trades, a market-wide info read) is the real
//! venue's own answer, its body untouched, read under the upstream IP's meter
//! as a relay (only what the follower's reserve leaves: no burst of readers
//! starves the follower or passes the venue's limit) and through one cache.
//!
//! An answer is served from the cache while younger than the venue's period
//! for that read ([`Answer::Hit`]); else it is read from the venue when the
//! meter admits it ([`Answer::Fresh`], whatever status the venue gave: a
//! fresh transport result can be the venue's own error); else the cached
//! answer is served stale with the age of its original read
//! ([`Answer::Stale`]: never a current price or a complete history, only the
//! venue's last word and when it was said); else the venue's own refusal
//! ([`Answer::Refused`], its 429) or a 502 ([`Answer::Unreachable`]). Only a
//! 200 is cached: an error is the venue's answer to that moment, not to the
//! read. Both venues answer through CloudFront, and the age is stated as
//! CloudFront states it (`X-Cache: Hit from cloudfront` and `Age` in seconds
//! on a cached answer, `X-Cache: Miss from cloudfront` on a fresh one;
//! measured on both, 2026-12-11).
//!
//! **Telling a stale answer from a fresh one.** The sim sends the venue's
//! own headers and none of its own, so a stale answer and a hit carry the
//! same `X-Cache: Hit from cloudfront`; what differs is `Age`, the whole
//! seconds since the answer was read from the venue (rounded down). A hit is
//! younger than the read's period and a stale answer at least as old, so a
//! consumer compares `Age` with the period of what it asked (a candle
//! resolution's length on Lighter, a relay's spacing on Hyperliquid, each
//! stated where the venue's relay builds its [`Read`]): `Age` at or past
//! the period is the venue's last word from then, never a current price or
//! a complete history. A miss carries no `Age`.
//!
//! Equal reads at once are one read of the venue: the first a miss finds
//! with no read of its key in flight leads it (the meter charged once); the
//! others join it, at most [`MAX_JOINED`] of them, and are served what it
//! got: its 200 as a hit (they did not read the venue, and the answer is
//! the cache's from then; the venue's charge for what it carried is the
//! leader's to record), anything else as it is (the venue's error stays a
//! fresh, uncached error for each of them, never a hit). Without the join two
//! simultaneous misses were two reads and two charges. A leader whose read is
//! dropped (its client gone) clears its flight, and its readers look again:
//! the next leads. Reads join only on equal keys, and a key is the caller's
//! statement of exactly what it forwards, so a different window or a read
//! the caller refused never joins. The cache holds at most [`MAX_ENTRIES`]
//! answers, the oldest read dropped first. No lock is held across the fetch.
//! Pure but for the fetch the caller hands in.
use axum::body::Bytes;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use diorama_market::meter::{Class, Meter};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Mutex, MutexGuard, PoisonError};
use tokio::sync::watch;

/// The most answers one cache holds.
pub const MAX_ENTRIES: usize = 1_024;

/// The most readers one in-flight read carries besides its leader. A joined
/// reader holds a receiver and, once served, a clone of the answer; bounding
/// it as the cache's answers are bounds what one key can pin to what a full
/// cache holds. Past it a reader is answered as a refused one is (stale, or
/// the venue's 429), never queued.
pub const MAX_JOINED: usize = MAX_ENTRIES;

/// One answer of the venue's: its status, its body, when it was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cached {
    pub status: u16,
    pub body: Bytes,
    pub read_ms: u64,
}

/// How a read was answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// Read from the venue now (whatever the venue's status): by this read,
    /// or, an error, by the read in flight this one joined.
    Fresh(Cached),
    /// From the cache, inside its period, or the 200 of a read in flight
    /// this one joined.
    Hit(Cached),
    /// From the cache, past its period, with its original read time: the
    /// meter admitted no read, or the venue did not answer.
    Stale(Cached),
    /// No answer to serve: the meter admitted no read.
    Refused,
    /// No answer to serve: the venue did not answer.
    Unreachable,
}

/// One read: its cache key, its weight on the venue's REST meter, and how
/// long an answer to it stays fresh.
#[derive(Debug, Clone)]
pub struct Read {
    /// Exactly what the caller forwards (equal keys are equal requests).
    pub key: String,
    pub weight: u64,
    /// Milliseconds of the caller's clock (`now_ms`).
    pub period_ms: u64,
}

/// A read of the venue in flight: who leads it, how many joined, and where
/// its answer lands.
#[derive(Debug)]
struct Flight {
    id: u64,
    joined: usize,
    landed: watch::Receiver<Option<Answer>>,
}

/// The cache's state, under one lock: the answers, the reads in flight, and
/// the flights ever led (each flight's id).
#[derive(Debug, Default)]
struct Shelf {
    entries: HashMap<String, Cached>,
    flights: HashMap<String, Flight>,
    led: u64,
}

impl Shelf {
    fn put(&mut self, key: String, answer: Cached) {
        self.entries.insert(key, answer);
        while self.entries.len() > MAX_ENTRIES {
            let Some(oldest) = self.entries.iter().min_by_key(|(_, c)| c.read_ms).map(|(k, _)| k.clone()) else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }

    /// Clear `key`'s flight if it is still flight `id`'s: a later flight on
    /// the same key is never cleared by an earlier one.
    fn ground(&mut self, key: &str, id: u64) {
        if self.flights.get(key).is_some_and(|f| f.id == id) {
            self.flights.remove(key);
        }
    }
}

/// What a read does, decided under the lock.
enum Step<'a> {
    Done(Answer),
    Join(watch::Receiver<Option<Answer>>),
    Lead(Landing<'a>, Option<Cached>),
}

/// A leader's hold on its flight. Landed, it shelves an eligible answer and
/// hands the answer to its readers; dropped unlanded (the read cancelled),
/// it clears its flight and its readers look again.
struct Landing<'a> {
    cache: &'a Cache,
    key: String,
    id: u64,
    tx: watch::Sender<Option<Answer>>,
}

impl Landing<'_> {
    fn land(self, answer: &Answer) {
        {
            let mut held = self.cache.shelf();
            if let Answer::Fresh(fresh) = answer {
                if fresh.status == 200 {
                    held.put(self.key.clone(), fresh.clone());
                }
            }
            held.ground(&self.key, self.id);
        }
        self.tx.send_replace(Some(answer.clone()));
    }
}

impl Drop for Landing<'_> {
    fn drop(&mut self) {
        self.cache.shelf().ground(&self.key, self.id);
    }
}

/// The relay's cache.
#[derive(Debug, Default)]
pub struct Cache {
    shelf: Mutex<Shelf>,
}

impl Cache {
    fn shelf(&self) -> MutexGuard<'_, Shelf> {
        self.shelf.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    fn get(&self, key: &str) -> Option<Cached> {
        self.shelf().entries.get(key).cloned()
    }

    /// How many answers it holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.shelf().entries.len()
    }

    /// Whether it holds none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Decide `read` at `now_ms` under the lock: a hit, a join, a lead (the
    /// meter charged), or the answer when the meter admits none. No IO.
    fn step(&self, meter: &Meter, read: &Read, now_ms: u64) -> Step<'_> {
        let mut held = self.shelf();
        let cached = held.entries.get(&read.key).cloned();
        if let Some(hit) = cached.as_ref().filter(|c| now_ms.saturating_sub(c.read_ms) < read.period_ms) {
            return Step::Done(Answer::Hit(hit.clone()));
        }
        if let Some(flight) = held.flights.get_mut(&read.key) {
            if flight.joined < MAX_JOINED {
                flight.joined += 1;
                return Step::Join(flight.landed.clone());
            }
            return Step::Done(cached.map_or(Answer::Refused, Answer::Stale));
        }
        if !meter.try_rest(read.weight, Class::Relay, now_ms) {
            return Step::Done(cached.map_or(Answer::Refused, Answer::Stale));
        }
        held.led += 1;
        let (tx, landed) = watch::channel(None);
        let id = held.led;
        held.flights.insert(read.key.clone(), Flight { id, joined: 0, landed });
        Step::Lead(Landing { cache: self, key: read.key.clone(), id, tx }, cached)
    }

    /// Answer `read` at `now_ms` (see the module docs). IO: `fetch`, the
    /// venue's read, at most once and only when this read leads a flight
    /// the meter admitted; it yields the venue's status and body, `None` when
    /// the venue did not answer.
    pub async fn answer<F, Fut>(&self, meter: &Meter, read: Read, now_ms: u64, fetch: F) -> Answer
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Option<(u16, Bytes)>>,
    {
        let (landing, cached) = loop {
            match self.step(meter, &read, now_ms) {
                Step::Done(answer) => return answer,
                Step::Lead(landing, cached) => break (landing, cached),
                Step::Join(mut landed) => {
                    let answer = landed.wait_for(Option::is_some).await.ok().and_then(|answer| answer.clone());
                    if let Some(answer) = answer {
                        return answer.joined();
                    }
                }
            }
        };
        let answer = match fetch().await {
            Some((status, body)) => Answer::Fresh(Cached { status, body, read_ms: now_ms }),
            None => cached.map_or(Answer::Unreachable, Answer::Stale),
        };
        landing.land(&answer);
        answer
    }
}

impl Answer {
    /// The leader's answer as a joined reader is served it: a 200 the leader
    /// read (cached as it landed) is a hit for every reader but the one that
    /// read; an error is served as the error it is, fresh and uncached, and
    /// a stale answer or no answer as the leader had it.
    fn joined(self) -> Self {
        match self {
            Self::Fresh(c) if c.status == 200 => Self::Hit(c),
            other => other,
        }
    }

    /// The answer as the venue serves it: the body untouched under the
    /// venue's `content_type`, its age as CloudFront states it (a hit and a
    /// stale answer alike: `Age` against the read's period tells them
    /// apart, see the module docs); a refusal is the venue's own
    /// (`refused`), an unreachable venue a 502.
    pub fn response(self, now_ms: u64, content_type: &'static str, refused: impl FnOnce() -> Response) -> Response {
        let (cached, hit) = match self {
            Self::Fresh(c) => (c, false),
            Self::Hit(c) | Self::Stale(c) => (c, true),
            Self::Refused => return refused(),
            Self::Unreachable => return (StatusCode::BAD_GATEWAY, "the venue did not answer").into_response(),
        };
        let status = StatusCode::from_u16(cached.status).unwrap_or(StatusCode::BAD_GATEWAY);
        let mut resp = (status, cached.body).into_response();
        let headers = resp.headers_mut();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
        headers.insert("x-cache", HeaderValue::from_static(if hit { "Hit from cloudfront" } else { "Miss from cloudfront" }));
        if hit {
            headers.insert(header::AGE, HeaderValue::from(now_ms.saturating_sub(cached.read_ms) / 1000));
        }
        resp
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use diorama_market::meter::UpstreamLimits;

    fn meter(relay_share: u64) -> Meter {
        let limits = UpstreamLimits { rest_per_minute: 60, ws_connections: 1, ws_connects_per_minute: 0, ws_subscriptions: 1, ws_messages_per_minute: 1 };
        Meter::new(limits, 60 - relay_share)
    }

    fn read(key: &str) -> Read {
        Read { key: key.into(), weight: 1, period_ms: 1_000 }
    }

    async fn ok(body: &'static str) -> Option<(u16, Bytes)> {
        Some((200, Bytes::from_static(body.as_bytes())))
    }

    /// D14. Law: a read is fetched once and served from the cache inside its
    /// period; past it, read again while the relays' share admits it; past
    /// the share, served stale with its age, or the venue's refusal when
    /// nothing is cached; never a fetch the meter did not admit.
    #[tokio::test]
    async fn a_read_is_fetched_once_cached_then_stale_past_the_share() {
        let cache = Cache::default();
        let meter = meter(2);
        let fetches = std::cell::Cell::new(0);
        let fetch = |body: &'static str| {
            fetches.set(fetches.get() + 1);
            ok(body)
        };
        assert!(matches!(cache.answer(&meter, read("a"), 0, || fetch("one")).await, Answer::Fresh(_)));
        assert!(matches!(cache.answer(&meter, read("a"), 999, || fetch("two")).await, Answer::Hit(c) if c.body == "one"));
        assert!(matches!(cache.answer(&meter, read("a"), 1_000, || fetch("three")).await, Answer::Fresh(c) if c.body == "three"));
        assert_eq!(fetches.get(), 2, "the hit fetched nothing");
        assert_eq!(cache.answer(&meter, read("b"), 1_001, || fetch("four")).await, Answer::Refused, "the share is spent");
        let stale = cache.answer(&meter, read("a"), 5_000, || fetch("five")).await;
        assert!(matches!(&stale, Answer::Stale(c) if c.body == "three"));
        assert_eq!(fetches.get(), 2, "no fetch past the share");
        let resp = stale.response(5_000, "application/json", || StatusCode::TOO_MANY_REQUESTS.into_response());
        assert_eq!(resp.headers()["x-cache"], "Hit from cloudfront");
        assert_eq!(resp.headers()["age"], "4", "its true age, in seconds");
    }

    /// Law: a venue that does not answer is served stale when an answer is
    /// cached, and is a 502 when none is; a non-200 is served, never cached.
    #[tokio::test]
    async fn an_unreachable_venue_is_stale_or_a_502_and_an_error_is_never_cached() {
        let cache = Cache::default();
        let meter = meter(10);
        assert_eq!(cache.answer(&meter, read("a"), 0, || async { None }).await, Answer::Unreachable);
        let refused = cache.answer(&meter, read("a"), 0, || async { Some((400, Bytes::from_static(b"no"))) }).await;
        assert!(matches!(refused, Answer::Fresh(c) if c.status == 400));
        assert!(cache.is_empty(), "a 400 is not cached");
        cache.answer(&meter, read("a"), 0, || ok("yes")).await;
        assert!(matches!(cache.answer(&meter, read("a"), 2_000, || async { None }).await, Answer::Stale(c) if c.body == "yes"));
    }

    /// A fetch held at a gate until the law opens it, counting its calls:
    /// the test barrier that makes two reads simultaneous.
    async fn gated(gate: &tokio::sync::Semaphore, fetches: &std::sync::atomic::AtomicUsize, body: &'static str) -> Option<(u16, Bytes)> {
        fetches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        gate.acquire().await.unwrap().forget();
        ok(body).await
    }

    /// Open `gate` for `n` fetches once every read before it has been polled.
    async fn open(gate: &tokio::sync::Semaphore, n: usize) {
        tokio::task::yield_now().await;
        gate.add_permits(n);
    }

    /// D02. Law: two equal misses in flight at once are one read of the venue and
    /// one charge on the meter: the first reads (fresh), the second is
    /// served its answer as a hit; two different keys at once are two reads.
    #[tokio::test]
    async fn simultaneous_equal_misses_are_one_read_and_distinct_keys_are_two() {
        let (cache, meter, gate) = (Cache::default(), meter(10), tokio::sync::Semaphore::new(0));
        let fetches = std::sync::atomic::AtomicUsize::new(0);
        let (first, second, ()) = tokio::join!(
            cache.answer(&meter, read("a"), 0, || gated(&gate, &fetches, "one")),
            cache.answer(&meter, read("a"), 0, || gated(&gate, &fetches, "two")),
            open(&gate, 2),
        );
        assert!(matches!(&first, Answer::Fresh(c) if c.body == "one"));
        assert_eq!(second, first.joined(), "the joined reader is served the leader's answer as a hit");
        assert_eq!((fetches.load(std::sync::atomic::Ordering::SeqCst), meter.rest_used(0)), (1, 1), "one read, one charge");
        let (b, c, ()) = tokio::join!(
            cache.answer(&meter, read("b"), 0, || gated(&gate, &fetches, "b")),
            cache.answer(&meter, read("c"), 0, || gated(&gate, &fetches, "c")),
            open(&gate, 2),
        );
        assert!(matches!((&b, &c), (Answer::Fresh(b), Answer::Fresh(c)) if b.body == "b" && c.body == "c"));
        assert_eq!(fetches.load(std::sync::atomic::Ordering::SeqCst), 3, "different keys never join");
    }

    /// Law: readers that joined a read the venue answered with an error are
    /// served that error as what it is: the venue's status and body, fresh
    /// (`Miss`, no `Age`), never a hit; one read, one charge, nothing cached.
    #[tokio::test]
    async fn a_joined_error_is_served_as_the_error_it_is() {
        let (cache, meter, gate) = (Cache::default(), meter(10), tokio::sync::Semaphore::new(0));
        let fetches = std::sync::atomic::AtomicUsize::new(0);
        let refuse = || async {
            gated(&gate, &fetches, "").await;
            Some((400, Bytes::from_static(b"no such window")))
        };
        let (leader, joined, ()) = tokio::join!(cache.answer(&meter, read("a"), 0, refuse), cache.answer(&meter, read("a"), 0, refuse), open(&gate, 2));
        assert!(matches!(&leader, Answer::Fresh(c) if c.status == 400));
        assert_eq!(joined, leader, "the joined reader is served the error, not a hit");
        assert_eq!((fetches.load(std::sync::atomic::Ordering::SeqCst), meter.rest_used(0)), (1, 1), "one read, one charge");
        assert!(cache.is_empty(), "an error is never cached");
        let resp = joined.response(0, "application/json", || StatusCode::TOO_MANY_REQUESTS.into_response());
        assert_eq!((resp.status(), resp.headers()["x-cache"].to_str().unwrap()), (StatusCode::BAD_REQUEST, "Miss from cloudfront"));
        assert!(!resp.headers().contains_key(header::AGE), "a fresh error has no age");
    }

    /// Law: a hit and a stale answer are served alike but for `Age`: the
    /// whole seconds since the answer was read, below the read's period on a
    /// hit and at or past it on a stale answer.
    #[tokio::test]
    async fn age_against_the_period_tells_a_stale_answer_from_a_hit() {
        let (cache, meter) = (Cache::default(), meter(1));
        let period = Read { key: "a".into(), weight: 1, period_ms: 2_000 };
        cache.answer(&meter, period.clone(), 0, || ok("one")).await;
        let served = |answer: Answer, now| {
            let resp = answer.response(now, "application/json", || StatusCode::TOO_MANY_REQUESTS.into_response());
            (resp.headers()["x-cache"].to_str().unwrap().to_owned(), resp.headers()["age"].to_str().unwrap().to_owned())
        };
        let hit = cache.answer(&meter, period.clone(), 1_999, || ok("two")).await;
        assert!(matches!(hit, Answer::Hit(_)));
        assert_eq!(served(hit, 1_999), ("Hit from cloudfront".to_owned(), "1".to_owned()), "inside the period: below it");
        let stale = cache.answer(&meter, period, 2_000, || ok("three")).await;
        assert!(matches!(stale, Answer::Stale(_)), "the share is spent: the read is not made");
        assert_eq!(served(stale, 2_000), ("Hit from cloudfront".to_owned(), "2".to_owned()), "at the period: stale, its true age");
    }

    /// Law: a leader whose read is dropped (its client gone) leaves no
    /// reader waiting: its flight is cleared and a joined reader looks again
    /// and leads its own read; a venue that does not answer is the joined
    /// reader's answer too, without a second read.
    #[tokio::test]
    async fn a_dropped_leader_hands_the_read_on_and_a_failed_one_fails_its_readers() {
        let (cache, meter) = (Cache::default(), meter(10));
        let mut waiter = std::pin::pin!(cache.answer(&meter, read("a"), 0, || ok("waiter")));
        {
            let leader = cache.answer(&meter, read("a"), 0, std::future::pending::<Option<(u16, Bytes)>>);
            tokio::select! {
                biased;
                _ = leader => unreachable!("the leader's read never lands"),
                _ = &mut waiter => unreachable!("the waiter waits on the leader"),
                () = tokio::task::yield_now() => {}
            }
        }
        assert!(matches!(waiter.await, Answer::Fresh(c) if c.body == "waiter"), "the waiter led the read itself");
        assert_eq!(meter.rest_used(0), 2, "the dropped read was charged; the waiter's own read too");
        let (gate, fetches) = (tokio::sync::Semaphore::new(0), std::sync::atomic::AtomicUsize::new(0));
        let failed = || async {
            gated(&gate, &fetches, "").await;
            None
        };
        let (first, second, ()) = tokio::join!(cache.answer(&meter, read("b"), 0, failed), cache.answer(&meter, read("b"), 0, failed), open(&gate, 2));
        assert_eq!((first, second), (Answer::Unreachable, Answer::Unreachable));
        assert_eq!(fetches.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Law: an in-flight read carries at most `MAX_JOINED` readers; the next
    /// is answered as a refused read is, never queued.
    #[test]
    fn joined_readers_are_bounded() {
        let (cache, meter) = (Cache::default(), meter(10));
        let Step::Lead(_landing, None) = cache.step(&meter, &read("a"), 0) else { panic!("the first read leads") };
        let joined: Vec<_> = (0..MAX_JOINED).map(|_| cache.step(&meter, &read("a"), 0)).collect();
        assert!(joined.iter().all(|step| matches!(step, Step::Join(_))));
        assert!(matches!(cache.step(&meter, &read("a"), 0), Step::Done(Answer::Refused)));
        assert_eq!(meter.rest_used(0), 1, "joined readers are not charged");
    }

    /// Law: a landing clears only its own flight: an earlier leader's late
    /// cleanup never clears a later flight on the same key.
    #[test]
    fn an_earlier_flight_never_clears_a_later_one() {
        let (cache, meter) = (Cache::default(), meter(10));
        let Step::Lead(earlier, _) = cache.step(&meter, &read("a"), 0) else { panic!("leads") };
        cache.shelf().flights.remove("a");
        let Step::Lead(later, _) = cache.step(&meter, &read("a"), 0) else { panic!("leads again") };
        drop(earlier);
        assert_eq!(cache.shelf().flights.get("a").map(|f| f.id), Some(later.id), "the later flight stands");
        drop(later);
        assert!(cache.shelf().flights.is_empty());
    }

    /// Law: the cache holds at most `MAX_ENTRIES` answers, the oldest read
    /// dropped first.
    #[tokio::test]
    async fn the_cache_is_bounded_dropping_the_oldest() {
        let cache = Cache::default();
        let limits = UpstreamLimits { rest_per_minute: 1_000_000, ws_connections: 1, ws_connects_per_minute: 0, ws_subscriptions: 1, ws_messages_per_minute: 1 };
        let meter = Meter::new(limits, 0);
        for n in 0..=MAX_ENTRIES as u64 {
            cache.answer(&meter, read(&n.to_string()), n, || ok("x")).await;
        }
        assert_eq!(cache.len(), MAX_ENTRIES);
        assert!(cache.get("0").is_none(), "the oldest went first");
        assert!(cache.get(&MAX_ENTRIES.to_string()).is_some());
    }
}
