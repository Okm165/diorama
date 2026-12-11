//! One upstream IP's request budget at a venue: the REST weight it may spend a
//! rolling minute and its websocket's limits (open connections, new
//! connections a minute, subscriptions, client messages a minute), from the
//! venue's published rate limits ([`UpstreamLimits`], a fact of each venue's
//! adapter). Every read a venue sim sends its real venue spends from the one
//! [`Meter`] of that upstream: the follower's REST reads and stream, the
//! relays of market data, the incidental reads.
//!
//! Two classes share it, each with its share. The relays ([`Class::Relay`])
//! together spend at most `limit − reserve` a minute, so however many
//! readers ask, the follower's reserve is never theirs; the follower
//! ([`Class::Follow`]) may spend whatever the minute has left, its reserve
//! and any of the relays' share they leave unused. Every spend also keeps
//! the IP's whole minute within the venue's limit. A spend that does not fit
//! is refused, never queued: the caller skips (the follower's next pass
//! retries) or answers the venue's own 429.
//!
//! The relays' share is counted on their own spend, not on the IP's total:
//! counted on the total (as first built, 74ac0bd), a follower spending past
//! its reserve left the relays nothing (measured 2026-12-11 14:1xZ on the
//! Hyperliquid sim: the follower at 644 of 1,200 a minute, the relays' cap
//! 600 on the total, 22 of 35 candle reads answered 429).
//!
//! Pure: no IO and no clock; time is handed in (`now_ms`).
use std::collections::VecDeque;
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
}

impl Meter {
    /// A meter at `limits`, the follower keeping `reserve` of the REST minute
    /// (capped at the limit).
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
    /// `class` and the IP, never refused.
    pub fn record(&self, weight: u64, class: Class, now_ms: u64) {
        if weight == 0 {
            return;
        }
        self.rest.lock().unwrap_or_else(PoisonError::into_inner).0.push_back((now_ms, weight));
        if class == Class::Relay {
            self.relayed.lock().unwrap_or_else(PoisonError::into_inner).0.push_back((now_ms, weight));
        }
    }

    /// The REST weight spent in the minute before `now_ms` (the gauge).
    pub fn rest_used(&self, now_ms: u64) -> u64 {
        self.rest.lock().unwrap_or_else(PoisonError::into_inner).used(now_ms)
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

    /// Hold `n` more subscriptions; `false` past the limit (none taken).
    pub fn try_subscribe(&self, n: u32) -> bool {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if open.1.saturating_add(n) > self.limits.ws_subscriptions {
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

    /// Law: a burst of relays never takes the follower below its reserve:
    /// relays stop at `limit − reserve`, the follower still spends the rest,
    /// and nothing passes the venue's limit; a minute later the window is
    /// free again.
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
        assert!(meter.try_subscribe(3) && !meter.try_subscribe(1), "three subscriptions, no fourth");
        meter.disconnected(2);
        assert_eq!(meter.open(), (1, 1));
        assert!(meter.try_connect(0), "a connection freed");
        assert_eq!(meter.take_messages(4, 0), 4);
        assert_eq!(meter.take_messages(4, 0), 1, "only the minute's rest");
        assert_eq!(meter.take_messages(4, 60_000), 4, "the minute slid");
    }
}
