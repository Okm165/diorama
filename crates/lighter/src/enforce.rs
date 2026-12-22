//! What the mirror enforces on its own clients: Lighter's published per-IP
//! limits for a Standard client (`[venue.adapter.limits]`, the unit's: the
//! same figures the upstream meter spends from), read strictly, as DALOC
//! assumes them (ORCH, 22 Dec 2026):
//!
//! - ONE rolling minute of `rest_per_minute` requests for every request on
//!   the API port, `sendTx`, account reads, relays and the opening of
//!   `/stream` alike (the venue: "opening /stream counts against the REST
//!   limit"). Past it a request is answered as Lighter answers an IP over its
//!   budget, `429 {"code":429,"message":"Too Many Requests"}`, and not served.
//! - ONE rolling minute of `ws_messages_per_minute` client messages, shared
//!   by every socket (a text frame a client sends: subscribe, unsubscribe,
//!   `{"type":"ping"}`; a websocket ping frame is not one, as the venue
//!   counts). Past it a message is answered `30009 Too Many Websocket
//!   Messages!` (the venue's wording, `crate::stream`) and not acted on.
//!
//! Keyed per mirror, which is per deployment: one mirror serves one
//! deployment, whose production egress is one IP, so every pod of it shares
//! the one budget. Never keyed by a client's pod IP, which would hand each
//! pod its own minute and hide an overrun production would meet. The
//! control port is the sim's, not the venue's, and is never limited.
use diorama_market::meter::UpstreamLimits;
use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

const MINUTE_MS: u64 = 60_000;

/// One rolling minute of admissions, at most `limit`.
#[derive(Debug)]
struct Minute {
    limit: u64,
    admitted: Mutex<VecDeque<u64>>,
}

impl Minute {
    fn new(limit: u64) -> Self {
        Self { limit, admitted: Mutex::new(VecDeque::new()) }
    }

    /// Admit one at `now_ms` if the minute before it holds room, and count it.
    fn admit(&self, now_ms: u64) -> bool {
        let mut admitted = self.admitted.lock().unwrap_or_else(PoisonError::into_inner);
        while admitted.front().is_some_and(|at| now_ms.saturating_sub(*at) >= MINUTE_MS) {
            admitted.pop_front();
        }
        if admitted.len() as u64 >= self.limit {
            return false;
        }
        admitted.push_back(now_ms);
        true
    }
}

/// The deployment's two budgets (see the module docs).
#[derive(Debug)]
pub struct Enforcer {
    requests: Minute,
    messages: Minute,
}

impl Enforcer {
    #[must_use]
    pub fn new(limits: UpstreamLimits) -> Self {
        Self {
            requests: Minute::new(limits.rest_per_minute),
            messages: Minute::new(u64::from(limits.ws_messages_per_minute)),
        }
    }

    /// Whether a request on the API port at `now_ms` is served (counted).
    pub fn request(&self, now_ms: u64) -> bool {
        self.requests.admit(now_ms)
    }

    /// Whether a client's `/stream` message at `now_ms` is acted on (counted).
    pub fn message(&self, now_ms: u64) -> bool {
        self.messages.admit(now_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A rolling minute: the 61st in a minute is refused, and room returns
    /// as the oldest leaves it.
    #[test]
    fn a_minute_holds_its_limit_and_rolls() {
        let minute = Minute::new(60);
        assert!((0..60).all(|i| minute.admit(1_000 + i)));
        assert!(!minute.admit(1_060), "the 61st in the minute");
        assert!(!minute.admit(60_999), "the first is still inside the minute");
        assert!(minute.admit(61_000), "the first left the minute");
    }
}
