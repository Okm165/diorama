//! What a sim wants streamed from its venue, by demand: a market is wanted
//! while someone needs it, and its streams (a book, a tape) are carried only
//! then. A venue sim mirrors every listed market, but a book nobody reads
//! is upstream load for nothing (Lighter's books push about twenty times a
//! second each).
//!
//! Two kinds of need, as each sim meets them:
//!
//! - a **lease** (a downstream websocket subscription on the market) keeps it
//!   wanted until the lease is dropped;
//! - a **touch** (an order placed, a held position or resting order, a served
//!   book read) keeps it wanted for [`GRACE_MS`].
//!
//! After the last lease is dropped, or the last touch, plus the grace, the
//! market is no longer wanted and the follower unsubscribes it. A stream the
//! venue refused is kept out of the wanted set for [`REFUSAL_COOLDOWN_MS`]
//! ([`Refusals`]), so a refused stream is not asked for again at every sync.
//! Pure but for a lease's drop, which reads the clock.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// How long a market stays wanted after its last user left.
pub const GRACE_MS: u64 = 30_000;

/// How long a refused stream is not asked for again.
pub const REFUSAL_COOLDOWN_MS: u64 = 5 * 60_000;

/// One market's need: its live leases, and its last touch or release (ms).
#[derive(Debug, Default)]
struct Held {
    leases: usize,
    touched_at: u64,
}

impl Held {
    /// Whether the market is wanted at `now_ms`: a lease, or a touch inside
    /// the grace window.
    fn wanted_at(&self, now_ms: u64) -> bool {
        self.leases > 0 || now_ms.saturating_sub(self.touched_at) <= GRACE_MS
    }
}

/// The markets someone needs, keyed by the venue's name for them.
#[derive(Debug, Default)]
pub struct Interest {
    held: Mutex<BTreeMap<String, Held>>,
}

/// A held need of one market (a downstream subscription). Dropping it
/// releases the need and starts the grace window.
#[derive(Debug)]
pub struct Lease {
    interest: Arc<Interest>,
    market: String,
}

impl Drop for Lease {
    /// Release the need at the clock's now.
    fn drop(&mut self) {
        self.interest.release(&self.market, diorama_anvil::now_ms());
    }
}

impl Interest {
    fn held(&self) -> MutexGuard<'_, BTreeMap<String, Held>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keep `market` wanted for the grace window from `now_ms`.
    pub fn touch(&self, market: &str, now_ms: u64) {
        let mut held = self.held();
        let need = held.entry(market.to_string()).or_default();
        need.touched_at = need.touched_at.max(now_ms);
    }

    /// Hold `market` wanted until the lease is dropped.
    pub fn lease(self: &Arc<Self>, market: &str, now_ms: u64) -> Lease {
        let mut held = self.held();
        let need = held.entry(market.to_string()).or_default();
        need.leases += 1;
        need.touched_at = need.touched_at.max(now_ms);
        drop(held);
        Lease {
            interest: Arc::clone(self),
            market: market.to_string(),
        }
    }

    fn release(&self, market: &str, now_ms: u64) {
        if let Some(need) = self.held().get_mut(market) {
            need.leases = need.leases.saturating_sub(1);
            need.touched_at = need.touched_at.max(now_ms);
        }
    }

    /// Whether `market` is wanted at `now_ms`.
    #[must_use]
    pub fn is_wanted(&self, market: &str, now_ms: u64) -> bool {
        self.held().get(market).is_some_and(|need| need.wanted_at(now_ms))
    }

    /// The wanted markets at `now_ms`, most important first (a leased one
    /// before a touched one, then the most recently touched), and the ones
    /// whose grace just ran out (dropped from the table: the caller evicts
    /// what it cached for them).
    pub fn sweep(&self, now_ms: u64) -> (Vec<String>, Vec<String>) {
        let mut held = self.held();
        let mut expired = Vec::new();
        held.retain(|market, need| {
            let keep = need.wanted_at(now_ms);
            if !keep {
                expired.push(market.clone());
            }
            keep
        });
        let mut wanted: Vec<(&String, &Held)> = held.iter().collect();
        wanted.sort_by(|(ma, a), (mb, b)| {
            (b.leases > 0)
                .cmp(&(a.leases > 0))
                .then(b.touched_at.cmp(&a.touched_at))
                .then(ma.cmp(mb))
        });
        let wanted = wanted.into_iter().map(|(market, _)| market.clone()).collect();
        (wanted, expired)
    }
}

/// The streams the venue refused, each kept out until its cooldown ends.
#[derive(Debug)]
pub struct Refusals<S> {
    until: Mutex<BTreeMap<S, u64>>,
}

impl<S> Default for Refusals<S> {
    fn default() -> Self {
        Self {
            until: Mutex::new(BTreeMap::new()),
        }
    }
}

impl<S: Ord + Clone> Refusals<S> {
    /// The venue refused `stream` at `now_ms`.
    pub fn refuse(&self, stream: S, now_ms: u64) {
        self.until
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(stream, now_ms.saturating_add(REFUSAL_COOLDOWN_MS));
    }

    /// The streams still refused at `now_ms` (the expired ones forgotten).
    pub fn current(&self, now_ms: u64) -> BTreeSet<S> {
        let mut until = self.until.lock().unwrap_or_else(PoisonError::into_inner);
        until.retain(|_, end| *end > now_ms);
        until.keys().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Law: a touch keeps a market wanted for the grace window only, and the
    /// sweep reaps it once.
    #[test]
    fn a_touch_keeps_a_market_wanted_for_the_grace_window_only() {
        let interest = Interest::default();
        interest.touch("xyz:TSLA", 1_000);
        assert!(interest.is_wanted("xyz:TSLA", 1_000 + GRACE_MS));
        assert!(!interest.is_wanted("xyz:TSLA", 1_001 + GRACE_MS));
        let (wanted, expired) = interest.sweep(1_001 + GRACE_MS);
        assert!(wanted.is_empty());
        assert_eq!(expired, ["xyz:TSLA"], "what was cached for it goes with it");
        assert!(interest.sweep(2_000 + GRACE_MS).1.is_empty(), "reaped once");
    }

    /// Law: two downstream users of one market refcount: it stays wanted
    /// until the last lease is dropped, then for the grace window.
    #[test]
    fn leases_refcount_and_the_grace_starts_after_the_last_one() {
        let interest = Arc::new(Interest::default());
        let a = interest.lease("BTC", 1_000);
        let b = interest.lease("BTC", 2_000);
        let far = 1_000 + 10 * GRACE_MS;
        assert!(interest.is_wanted("BTC", far), "leased: never idles out");
        drop(a);
        assert!(interest.is_wanted("BTC", far), "one lease left");
        drop(b);
        // The drop stamped the clock; the grace runs from that release.
        let released = diorama_anvil::now_ms();
        assert!(interest.is_wanted("BTC", released + GRACE_MS - 1_000));
        assert!(!interest.is_wanted("BTC", released + GRACE_MS + 1_000));
    }

    #[test]
    fn leased_markets_rank_before_touched_ones_then_by_recency() {
        let interest = Arc::new(Interest::default());
        interest.touch("OLD", 1_000);
        interest.touch("NEW", 5_000);
        let _held = interest.lease("HELD", 100);
        let (wanted, _) = interest.sweep(6_000);
        assert_eq!(wanted, ["HELD", "NEW", "OLD"]);
    }

    /// Law: a refused stream stays out for the cooldown, then is asked for
    /// again.
    #[test]
    fn a_refusal_lasts_its_cooldown_only() {
        let refusals = Refusals::default();
        refusals.refuse("order_book/7", 1_000);
        assert!(refusals.current(1_000 + REFUSAL_COOLDOWN_MS - 1).contains("order_book/7"));
        assert!(refusals.current(1_000 + REFUSAL_COOLDOWN_MS).is_empty());
    }
}
