//! One upstream IP's request budget at a venue: the REST weight it may spend a
//! rolling minute and its websocket's limits (open connections, new
//! connections a minute, subscriptions, client messages a minute), from the
//! venue's published rate limits ([`UpstreamLimits`], a fact of each venue's
//! adapter). Every read a venue sim sends its real venue spends from the one
//! [`Meter`] of that upstream: the follower's REST reads and stream, the
//! relays of market data, the incidental reads.
//!
//! Two classes share it, each with its share. The relays ([`Class::Relay`])
//! are admitted at most `limit − reserve` a minute together; the follower
//! ([`Class::Follow`]) may be admitted whatever the minute has left, its
//! reserve and any of the relays' share they leave unused. A spend that does
//! not fit is refused, never queued: the caller skips (the follower's next
//! pass retries) or answers the venue's own 429.
//!
//! **What is bounded, and what is not.** The bounds are on *admission*
//! ([`Meter::try_rest`]): a spend is admitted only if the weight already in
//! the IP's rolling minute plus its own stays within the venue's limit, and
//! a relay's only if the relays' own minute plus it stays within their
//! share. So what was admitted never passes the limit, and admitted relay
//! weight never passes `limit − reserve`: however many readers ask, the
//! relays' admissions leave the follower its reserve.
//!
//! A venue also charges some reads by what the answer carried, a cost known
//! only once the answer is in ([`Meter::record`]). That weight is added to
//! the IP's minute and to its class's unconditionally, since the venue has
//! already charged it. It is therefore **not** bounded here: recorded after
//! a relay's read it can carry the relays past their share and the IP past
//! the venue's limit, and until it leaves the minute the follower is admitted
//! less than its reserve by exactly the weight recorded past the share
//! (law `a_relays_surcharge_past_its_share_is_taken_from_the_followers_reserve`).
//! Every unit of weight recorded past a bound is counted
//! ([`Meter::overrun`], served as `venue_follow_rest_overrun_total`); the
//! next admission of that class waits until the minute slides. A caller that
//! can bound an answer from its request closes the gap itself by admitting
//! the read at its worst weight, leaving nothing to record (Hyperliquid's
//! pass-through does, for a windowed history). Falsifier of the admission
//! bound: `venue_follow_rest_used` above `venue_follow_rest_limit` with
//! `venue_follow_rest_overrun_total` unchanged over that minute.
//!
//! The relays' share is counted on their own spend, not on the IP's total:
//! counted on the total (as first built, 74ac0bd), a follower spending past
//! its reserve left the relays nothing (measured 2026-12-11 14:1xZ on the
//! Hyperliquid sim: the follower at 644 of 1,200 a minute, the relays' cap
//! 600 on the total, 22 of 35 candle reads answered 429).
//!
//! Pure: no IO and no clock; time is handed in (`now_ms`).
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

/// A rolling minute, in milliseconds.
const MINUTE_MS: u64 = 60_000;

/// A venue's published per-IP limits for unauthenticated clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpstreamLimits {
    /// REST weight a rolling minute (a venue whose requests are unweighted
    /// counts each as 1).
    pub rest_per_minute: u64,
    /// Websocket connections open at once.
    pub ws_connections: u32,
    /// New websocket connections a rolling minute (0: the venue states none;
    /// such a venue charges a connection as a REST request instead).
    pub ws_connects_per_minute: u32,
    /// Websocket subscriptions held at once, across every connection.
    pub ws_subscriptions: u32,
    /// Messages a client may send a rolling minute, across every connection.
    pub ws_messages_per_minute: u32,
}

impl UpstreamLimits {
    /// Check a unit's follower `reserve` against this venue's REST minute. A
    /// reserve past the limit promises the follower more than the venue
    /// grants and leaves the relays nothing; it is a unit's mistake, refused
    /// when the venue boots rather than held silently at the limit. A reserve
    /// equal to the limit is legal: no relays. Errors: the reserve and the
    /// limit, worded for the boot error. Pure.
    pub fn check_reserve(&self, reserve: u64) -> Result<(), String> {
        if reserve > self.rest_per_minute {
            return Err(format!("[venue.source] reserve_per_minute = {reserve} exceeds the venue's REST limit of {} a minute", self.rest_per_minute));
        }
        Ok(())
    }
}

/// Who spends: the follower (the whole budget) or a relay (what the
/// follower's reserve leaves).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Follow,
    Relay,
}

/// A rolling minute of spends.
#[derive(Debug, Default)]
struct Window(VecDeque<(u64, u64)>);

impl Window {
    /// The weight spent in the minute before `now_ms`.
    fn used(&mut self, now_ms: u64) -> u64 {
        while self.0.front().is_some_and(|(at, _)| now_ms.saturating_sub(*at) >= MINUTE_MS) {
            self.0.pop_front();
        }
        self.0.iter().map(|(_, weight)| weight).sum()
    }

    /// Spend `weight` at `now_ms` if the minute stays within `cap`.
    fn try_spend(&mut self, now_ms: u64, weight: u64, cap: u64) -> bool {
        if self.used(now_ms).saturating_add(weight) > cap {
            return false;
        }
        self.0.push_back((now_ms, weight));
        true
    }
}

/// The meter of one upstream IP.
#[derive(Debug)]
pub struct Meter {
    limits: UpstreamLimits,
    /// The follower's reserved share of the REST minute.
    reserve: u64,
    rest: Mutex<Window>,
    /// The relays' own spends (their share is counted on these).
    relayed: Mutex<Window>,
    connects: Mutex<Window>,
    messages: Mutex<Window>,
    /// Open connections and held subscriptions.
    open: Mutex<(u32, u32)>,
    /// Closed sockets' subscriptions the venue still counts: (until, n).
    lingering: Mutex<Vec<(u64, u32)>>,
    /// REST weight recorded past a bound since the meter was built.
    overrun: AtomicU64,
}

impl Meter {
    /// A meter at `limits`, the follower keeping `reserve` of the REST minute
    /// (held at the limit; a unit's reserve is checked against it at boot,
    /// [`UpstreamLimits::check_reserve`]).
    #[must_use]
    pub fn new(limits: UpstreamLimits, reserve: u64) -> Self {
        Self {
            limits,
            reserve: reserve.min(limits.rest_per_minute),
            rest: Mutex::default(),
            relayed: Mutex::default(),
            connects: Mutex::default(),
            messages: Mutex::default(),
            open: Mutex::default(),
            lingering: Mutex::default(),
            overrun: AtomicU64::new(0),
        }
    }

    /// The venue's limits this meter holds.
    #[must_use]
    pub fn limits(&self) -> UpstreamLimits {
        self.limits
    }

    /// What relays may spend of the REST minute, together (`limit −
    /// reserve`).
    #[must_use]
    pub fn relay_share(&self) -> u64 {
        self.limits.rest_per_minute - self.reserve
    }

    /// Spend `weight` of REST for `class` at `now_ms`; `false` when it does not
    /// fit (the caller skips or answers the venue's 429). A relay's spend must
    /// fit the relays' share and the IP's minute; the follower's the IP's
    /// minute.
    pub fn try_rest(&self, weight: u64, class: Class, now_ms: u64) -> bool {
        let mut rest = self.rest.lock().unwrap_or_else(PoisonError::into_inner);
        if rest.used(now_ms).saturating_add(weight) > self.limits.rest_per_minute {
            return false;
        }
        if class == Class::Relay && !self.relayed.lock().unwrap_or_else(PoisonError::into_inner).try_spend(now_ms, weight, self.relay_share()) {
            return false;
        }
        rest.0.push_back((now_ms, weight));
        true
    }

    /// Record `weight` the venue charged beyond what was admitted (weight by
    /// the items an answer carried, known only once it arrived): counted for
    /// `class` and the IP, never refused. Returns the part of it that passed
    /// a bound, also added to [`Self::overrun`]: past the venue's limit on
    /// the IP's minute, or (a relay's) past the relays' share, whichever is
    /// more.
    pub fn record(&self, weight: u64, class: Class, now_ms: u64) -> u64 {
        if weight == 0 {
            return 0;
        }
        let mut rest = self.rest.lock().unwrap_or_else(PoisonError::into_inner);
        let mut past = past_cap(&mut rest, now_ms, weight, self.limits.rest_per_minute);
        if class == Class::Relay {
            let mut relayed = self.relayed.lock().unwrap_or_else(PoisonError::into_inner);
            past = past.max(past_cap(&mut relayed, now_ms, weight, self.relay_share()));
        }
        self.overrun.fetch_add(past, Ordering::Relaxed);
        past
    }

    /// The REST weight spent in the minute before `now_ms` (the gauge).
    pub fn rest_used(&self, now_ms: u64) -> u64 {
        self.rest.lock().unwrap_or_else(PoisonError::into_inner).used(now_ms)
    }

    /// The REST weight recorded past a bound since the meter was built (the
    /// counter; see the module docs for what is not bounded).
    pub fn overrun(&self) -> u64 {
        self.overrun.load(Ordering::Relaxed)
    }

    /// Open one websocket connection at `now_ms`: within the open and the
    /// per-minute limits, or (a venue with no per-minute limit) one REST
    /// request of the follower's. `false`: do not connect now.
    pub fn try_connect(&self, now_ms: u64) -> bool {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if open.0 >= self.limits.ws_connections {
            return false;
        }
        let admitted = if self.limits.ws_connects_per_minute == 0 {
            self.try_rest(1, Class::Follow, now_ms)
        } else {
            let cap = u64::from(self.limits.ws_connects_per_minute);
            self.connects.lock().unwrap_or_else(PoisonError::into_inner).try_spend(now_ms, 1, cap)
        };
        if admitted {
            open.0 += 1;
        }
        admitted
    }

    /// A connection closed, with the `subscriptions` it held.
    pub fn disconnected(&self, subscriptions: u32) {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        open.0 = open.0.saturating_sub(1);
        open.1 = open.1.saturating_sub(subscriptions);
    }

    /// A connection closed, its `subscriptions` still counted until
    /// `release_at_ms`: a venue that keeps counting a gone socket's
    /// subscriptions against the IP for a while (Hyperliquid: measured
    /// 2026-12-17, its "Cannot subscribe to more than…" for about 50 s
    /// after a reconnect) is not asked for more than it still allows. The
    /// connection itself is released at once.
    pub fn disconnected_until(&self, subscriptions: u32, release_at_ms: u64) {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        open.0 = open.0.saturating_sub(1);
        open.1 = open.1.saturating_sub(subscriptions);
        if subscriptions > 0 {
            self.lingering.lock().unwrap_or_else(PoisonError::into_inner).push((release_at_ms, subscriptions));
        }
    }

    /// The closed sockets' subscriptions the venue still counts at `now_ms`
    /// ([`Self::disconnected_until`]); the released ones are forgotten.
    pub fn lingering(&self, now_ms: u64) -> u32 {
        let mut lingering = self.lingering.lock().unwrap_or_else(PoisonError::into_inner);
        lingering.retain(|(until, _)| now_ms < *until);
        lingering.iter().fold(0u32, |sum, (_, n)| sum.saturating_add(*n))
    }

    /// Hold `n` more subscriptions at `now_ms`; `false` past the limit, the
    /// closed sockets' still counted ones included (none taken).
    pub fn try_subscribe(&self, n: u32, now_ms: u64) -> bool {
        let lingering = self.lingering(now_ms);
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if open.1.saturating_add(lingering).saturating_add(n) > self.limits.ws_subscriptions {
            return false;
        }
        open.1 += n;
        true
    }

    /// Release `n` subscriptions.
    pub fn unsubscribed(&self, n: u32) {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        open.1 = open.1.saturating_sub(n);
    }

    /// Send up to `want` client messages at `now_ms`: how many fit the
    /// minute (each spent).
    pub fn take_messages(&self, want: u32, now_ms: u64) -> u32 {
        let cap = u64::from(self.limits.ws_messages_per_minute);
        let mut window = self.messages.lock().unwrap_or_else(PoisonError::into_inner);
        let room = cap.saturating_sub(window.used(now_ms));
        let take = u64::from(want).min(room);
        if take > 0 {
            window.0.push_back((now_ms, take));
        }
        u32::try_from(take).unwrap_or(u32::MAX)
    }

    /// Open connections and held subscriptions (the gauges).
    pub fn open(&self) -> (u32, u32) {
        *self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Add `weight` at `now_ms` to `window` whatever its `cap`, and say how much
/// of it lies past the cap.
fn past_cap(window: &mut Window, now_ms: u64, weight: u64, cap: u64) -> u64 {
    let after = window.used(now_ms).saturating_add(weight);
    window.0.push_back((now_ms, weight));
    after.saturating_sub(cap).min(weight)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: UpstreamLimits = UpstreamLimits {
        rest_per_minute: 60,
        ws_connections: 2,
        ws_connects_per_minute: 0,
        ws_subscriptions: 3,
        ws_messages_per_minute: 5,
    };

    /// Law: a burst of relays is never admitted into the follower's reserve:
    /// relays stop at `limit − reserve`, the follower still spends the rest,
    /// and nothing admitted passes the venue's limit; a minute later the
    /// window is free again.
    #[test]
    fn relays_never_spend_the_followers_reserve() {
        let meter = Meter::new(LIMITS, 50);
        let relayed = (0..100).filter(|_| meter.try_rest(1, Class::Relay, 1_000)).count();
        assert_eq!(relayed, 10, "the relays' share");
        let followed = (0..100).filter(|_| meter.try_rest(1, Class::Follow, 1_000)).count();
        assert_eq!(followed, 50, "the follower's reserve, whole");
        assert_eq!(meter.rest_used(1_000), 60, "the venue's limit, never passed");
        assert!(meter.try_rest(1, Class::Relay, 61_000), "a minute later");
    }

    /// Law: the relays keep their share while the follower spends its
    /// reserve: a follower that spent its 50 first leaves the relays their 10
    /// (counted on the total, they had none: the Hyperliquid sim's candles,
    /// 2026-12-11); a follower past its reserve leaves them only what the
    /// venue's limit still holds.
    #[test]
    fn the_relays_keep_their_share_while_the_follower_spends_its_reserve() {
        let meter = Meter::new(LIMITS, 50);
        assert_eq!((0..50).filter(|_| meter.try_rest(1, Class::Follow, 0)).count(), 50);
        assert_eq!((0..100).filter(|_| meter.try_rest(1, Class::Relay, 0)).count(), 10, "the relays' whole share");
        let meter = Meter::new(LIMITS, 50);
        assert_eq!((0..55).filter(|_| meter.try_rest(1, Class::Follow, 0)).count(), 55);
        assert_eq!((0..100).filter(|_| meter.try_rest(1, Class::Relay, 0)).count(), 5, "the venue's limit holds");
    }

    /// Law: the websocket's limits hold across connections: open connections,
    /// subscriptions and client messages each stop at the venue's figure; a
    /// venue with no per-minute connection limit charges a connection as one
    /// of the follower's REST requests.
    #[test]
    fn the_websockets_limits_hold_across_connections() {
        let meter = Meter::new(LIMITS, 50);
        assert!(meter.try_connect(0) && meter.try_connect(0), "two connections");
        assert!(!meter.try_connect(0), "a third is refused");
        assert_eq!(meter.rest_used(0), 2, "each charged as a REST request");
        assert!(meter.try_subscribe(3, 0) && !meter.try_subscribe(1, 0), "three subscriptions, no fourth");
        meter.disconnected(2);
        assert_eq!(meter.open(), (1, 1));
        assert!(meter.try_connect(0), "a connection freed");
        assert_eq!(meter.take_messages(4, 0), 4);
        assert_eq!(meter.take_messages(4, 0), 1, "only the minute's rest");
        assert_eq!(meter.take_messages(4, 60_000), 4, "the minute slid");
    }

    /// Law: a closed socket's subscriptions the venue still counts are
    /// counted here until their release: a new socket is admitted only what
    /// the venue's limit leaves beside them (Hyperliquid's "Cannot subscribe
    /// to more than…" after a reconnect, 2026-12-17 13:29Z), and all of it
    /// once they are released. The connection itself is free at once.
    #[test]
    fn a_closed_sockets_subscriptions_count_until_the_venue_releases_them() {
        let meter = Meter::new(LIMITS, 50);
        assert!(meter.try_connect(0) && meter.try_subscribe(2, 0));
        meter.disconnected_until(2, 10_000);
        assert_eq!(meter.open(), (0, 0));
        assert!(meter.try_connect(1), "the connection is released at once");
        assert_eq!(meter.lingering(9_999), 2);
        assert!(meter.try_subscribe(1, 9_999), "the venue's three, less the two it still counts");
        assert!(!meter.try_subscribe(1, 9_999), "no more until the release");
        assert!(meter.try_subscribe(2, 10_000), "released: the whole limit again");
        assert_eq!(meter.lingering(10_000), 0);
        meter.disconnected_until(0, 20_000);
        assert_eq!(meter.lingering(10_000), 0, "a socket that held nothing leaves nothing");
    }

    /// D21. Law: a spend stays in the rolling minute through 59,999 ms after it
    /// and is gone at 60,000 ms on the caller's clock, for the IP's total
    /// and the relays' own share alike.
    #[test]
    fn a_spend_expires_exactly_one_minute_after_it() {
        let meter = Meter::new(LIMITS, 50);
        assert!(meter.try_rest(10, Class::Relay, 0));
        assert_eq!(meter.rest_used(59_999), 10, "still within the minute");
        assert!(!meter.try_rest(1, Class::Relay, 59_999), "the relays' share is still spent");
        assert_eq!(meter.rest_used(60_000), 0, "a minute after it, gone");
        assert!(meter.try_rest(10, Class::Relay, 60_000), "the share is whole again");
    }

    /// D03. Law: on a total of ten with a follower reserve of six, relays that
    /// spent four are refused their next unit while the follower still has
    /// its six.
    #[test]
    fn relays_at_their_share_leave_the_followers_reserve_whole() {
        let limits = UpstreamLimits { rest_per_minute: 10, ..LIMITS };
        let meter = Meter::new(limits, 6);
        assert_eq!(meter.relay_share(), 4);
        assert_eq!((0..4).filter(|_| meter.try_rest(1, Class::Relay, 0)).count(), 4);
        assert!(!meter.try_rest(1, Class::Relay, 0), "the relays' fifth unit is refused");
        assert_eq!((0..10).filter(|_| meter.try_rest(1, Class::Follow, 0)).count(), 6, "the follower's six remain");
        assert_eq!(meter.rest_used(0), 10);
    }

    /// Law: a charge the venue makes after an answer (its items) is
    /// recorded, never refused, against the relays' share and the IP's
    /// minute; it may carry them past their bound (the cost was unknown when
    /// the read was admitted), the weight past the bound is counted, and the
    /// next admission waits for the minute.
    #[test]
    fn an_answers_surcharge_is_recorded_after_the_fact_and_delays_the_next_read() {
        let meter = Meter::new(LIMITS, 50);
        assert!(meter.try_rest(1, Class::Relay, 0));
        assert_eq!(meter.record(12, Class::Relay, 1), 3, "1 + 12 against the relays' share of 10");
        assert_eq!(meter.rest_used(1), 13, "past the relays' share of 10: recorded, not refused");
        assert_eq!(meter.overrun(), 3);
        assert!(!meter.try_rest(1, Class::Relay, 2), "no relay read until the surcharge leaves the minute");
        assert!(meter.try_rest(1, Class::Relay, 60_001), "a minute after the surcharge");
        assert_eq!(meter.record(0, Class::Relay, 60_001), 0);
        assert_eq!(meter.rest_used(60_001), 1, "a zero surcharge records nothing");
        assert_eq!(meter.overrun(), 3, "a counter: it does not slide with the minute");
    }

    /// D03. Law (the follower's side of an unbounded surcharge): on a total
    /// of ten with a follower reserve of six, relays admitted their four and
    /// then charged three more by the venue leave the follower three of its
    /// six until the surcharge leaves the minute; the three are counted as
    /// overrun. The follower's own surcharge past the venue's limit is
    /// counted too, and a surcharge inside every bound is not.
    #[test]
    fn a_relays_surcharge_past_its_share_is_taken_from_the_followers_reserve() {
        let limits = UpstreamLimits { rest_per_minute: 10, ..LIMITS };
        let meter = Meter::new(limits, 6);
        assert_eq!((0..4).filter(|_| meter.try_rest(1, Class::Relay, 0)).count(), 4, "the relays' share, admitted");
        assert_eq!(meter.record(3, Class::Relay, 1), 3, "all of it is past the share");
        assert_eq!((0..10).filter(|_| meter.try_rest(1, Class::Follow, 2)).count(), 3, "three of the follower's six are left");
        assert_eq!((meter.rest_used(2), meter.overrun()), (10, 3), "the venue's limit held; the overrun counted");
        assert_eq!(meter.record(2, Class::Follow, 3), 2, "the follower's surcharge passes the IP's limit");
        assert_eq!((meter.rest_used(3), meter.overrun()), (12, 5));
        assert_eq!((0..10).filter(|_| meter.try_rest(1, Class::Follow, 60_000)).count(), 2, "the relays' four of 0 ms slid out; the eight after them have not");
        assert_eq!((0..10).filter(|_| meter.try_rest(1, Class::Follow, 60_003)).count(), 8, "the surcharges slid out too");

        let meter = Meter::new(limits, 6);
        assert!(meter.try_rest(1, Class::Relay, 0));
        assert_eq!(meter.record(3, Class::Relay, 0), 0, "1 + 3 is the relays' share exactly");
        assert_eq!(meter.overrun(), 0);
        assert_eq!((0..10).filter(|_| meter.try_rest(1, Class::Follow, 0)).count(), 6, "the reserve is whole");
    }

    /// The reserve's two boundaries: equal to the venue's limit is legal (the
    /// relays get nothing), one past it is a unit's mistake.
    #[test]
    fn a_reserve_is_checked_against_the_venues_limit() {
        assert_eq!(LIMITS.check_reserve(60), Ok(()));
        assert!(LIMITS.check_reserve(61).unwrap_err().contains("exceeds the venue's REST limit of 60"));
        assert_eq!(Meter::new(LIMITS, 60).relay_share(), 0);
    }
}
