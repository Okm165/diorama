//! The relay: a sim's answer to a read it has no tape of its own for (a
//! candle window, recent trades, a market-wide info read) is the real
//! venue's own answer, its body untouched, read under the upstream IP's meter
//! as a relay (only what the follower's reserve leaves: no burst of readers
//! starves the follower or passes the venue's limit) and through one cache.
//!
//! An answer is served from the cache while younger than the venue's period
//! for that read; else it is read from the venue when the meter admits it
//! (a 200 is cached); else the cached answer is served stale, with its true
//! age; else the venue's own refusal (its 429). Both venues answer through
//! CloudFront, and the age is stated as CloudFront states it
//! (`X-Cache: Hit from cloudfront` and `Age` in seconds on a cached answer,
//! `X-Cache: Miss from cloudfront` on a fresh one; measured on both,
//! 2026-12-11). The cache holds at most [`MAX_ENTRIES`] answers, the oldest
//! read dropped first. Pure but for the fetch the caller hands in.
use axum::body::Bytes;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use diorama_market::meter::{Class, Meter};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Mutex, PoisonError};

/// The most answers one cache holds.
pub const MAX_ENTRIES: usize = 1_024;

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
    /// Read from the venue now.
    Fresh(Cached),
    /// From the cache, inside its period.
    Hit(Cached),
    /// From the cache, past its period: the meter admitted no read, or the
    /// venue did not answer.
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
    pub key: String,
    pub weight: u64,
    pub period_ms: u64,
}

/// The relay's cache.
#[derive(Debug, Default)]
pub struct Cache {
    entries: Mutex<HashMap<String, Cached>>,
}

impl Cache {
    fn get(&self, key: &str) -> Option<Cached> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner).get(key).cloned()
    }

    fn put(&self, key: String, answer: Cached) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.insert(key, answer);
        while entries.len() > MAX_ENTRIES {
            let Some(oldest) = entries.iter().min_by_key(|(_, c)| c.read_ms).map(|(k, _)| k.clone()) else {
                break;
            };
            entries.remove(&oldest);
        }
    }

    /// How many answers it holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner).len()
    }

    /// Whether it holds none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Answer `read` at `now_ms` (see the module docs). IO: `fetch`, the
    /// venue's read, at most once and only when the meter admits it; it
    /// yields the venue's status and body, `None` when the venue did not
    /// answer.
    pub async fn answer<F, Fut>(&self, meter: &Meter, read: Read, now_ms: u64, fetch: F) -> Answer
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Option<(u16, Bytes)>>,
    {
        let cached = self.get(&read.key);
        if let Some(hit) = cached.as_ref().filter(|c| now_ms.saturating_sub(c.read_ms) < read.period_ms) {
            return Answer::Hit(hit.clone());
        }
        if !meter.try_rest(read.weight, Class::Relay, now_ms) {
            return cached.map_or(Answer::Refused, Answer::Stale);
        }
        match fetch().await {
            Some((status, body)) => {
                let fresh = Cached { status, body, read_ms: now_ms };
                if status == 200 {
                    self.put(read.key, fresh.clone());
                }
                Answer::Fresh(fresh)
            }
            None => cached.map_or(Answer::Unreachable, Answer::Stale),
        }
    }
}

impl Answer {
    /// The answer as the venue serves it: the body untouched under the
    /// venue's `content_type`, its age as CloudFront states it; a refusal is
    /// the venue's own (`refused`), an unreachable venue a 502.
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

    /// Law: a read is fetched once and served from the cache inside its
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
