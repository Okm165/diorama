//! The follower's metrics, one set for every venue sim, labelled by venue:
//! whether its websocket to the real venue is live, how many sessions went
//! live and how many ended, the streams its socket carries, and the upstream
//! IP's meter (the REST minute used and its limit, the weight a venue charged
//! past a bound after an answer, the websocket connections and subscriptions
//! held). The follower keeps the first four itself
//! ([`crate::Follower`]); the meter's are read at scrape time. Rendered in
//! the Prometheus conventions of `diorama_devnet::metrics`.
use diorama_devnet::metrics::{push_counter, push_gauge};
use diorama_market::meter::Meter;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// What the follower counts.
#[derive(Debug, Default)]
pub struct FollowMetrics {
    live: AtomicBool,
    sessions: AtomicU64,
    disconnects: AtomicU64,
    streams: AtomicU64,
}

impl FollowMetrics {
    /// A session delivered its first data.
    pub fn went_live(&self) {
        self.live.store(true, Ordering::Relaxed);
        self.sessions.fetch_add(1, Ordering::Relaxed);
    }

    /// A session ended.
    pub fn went_down(&self) {
        self.live.store(false, Ordering::Relaxed);
        self.disconnects.fetch_add(1, Ordering::Relaxed);
    }

    /// The socket carries `n` streams (after a sync).
    pub fn set_streams(&self, n: usize) {
        self.streams.store(u64::try_from(n).unwrap_or(u64::MAX), Ordering::Relaxed);
    }

    /// Whether a session is live.
    #[must_use]
    pub fn is_live(&self) -> bool {
        self.live.load(Ordering::Relaxed)
    }

    /// The exposition for `venue`, with `meter`'s use at `now_ms`.
    #[must_use]
    pub fn render(&self, venue: &str, meter: &Meter, now_ms: u64) -> String {
        let mut out = String::with_capacity(1_024);
        let labels = [("venue", venue)];
        let (connections, subscriptions) = meter.open();
        push_gauge(&mut out, "venue_follow_ws_up", "the follower's websocket to the real venue is live (1/0)", &labels, u64::from(self.is_live()));
        push_counter(&mut out, "venue_follow_sessions_total", "follower websocket sessions that went live", &labels, self.sessions.load(Ordering::Relaxed));
        push_counter(&mut out, "venue_follow_disconnects_total", "follower websocket sessions that ended", &labels, self.disconnects.load(Ordering::Relaxed));
        push_gauge(&mut out, "venue_follow_streams", "streams the follower's socket carries", &labels, self.streams.load(Ordering::Relaxed));
        push_gauge(&mut out, "venue_follow_rest_used", "the upstream IP's REST weight spent in the last minute", &labels, meter.rest_used(now_ms));
        push_gauge(&mut out, "venue_follow_rest_limit", "the venue's REST weight a minute per IP", &labels, meter.limits().rest_per_minute);
        push_counter(&mut out, "venue_follow_rest_overrun_total", "REST weight the venue charged for an answer's items past the IP's minute or the relays' share", &labels, meter.overrun());
        push_gauge(&mut out, "venue_follow_ws_connections", "websocket connections the upstream IP holds", &labels, u64::from(connections));
        push_gauge(&mut out, "venue_follow_ws_subscriptions", "websocket subscriptions the upstream IP holds", &labels, u64::from(subscriptions));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use diorama_market::meter::UpstreamLimits;

    /// Law: the exposition names the venue and reads what the follower and
    /// the meter hold: live after a session went live, down after it ended,
    /// the meter's spend, and the weight recorded past a bound.
    #[test]
    fn the_exposition_reads_the_follower_and_the_meter() {
        let metrics = FollowMetrics::default();
        let limits = UpstreamLimits { rest_per_minute: 60, ws_connections: 2, ws_connects_per_minute: 0, ws_subscriptions: 10, ws_messages_per_minute: 10 };
        let meter = Meter::new(limits, 50);
        assert!(meter.try_rest(3, diorama_market::meter::Class::Follow, 0));
        assert_eq!(meter.record(9, diorama_market::meter::Class::Relay, 0), 0, "inside the relays' share of 10");
        assert_eq!(meter.record(4, diorama_market::meter::Class::Relay, 0), 3, "13 against a share of 10");
        metrics.went_live();
        metrics.set_streams(14);
        let text = metrics.render("lighter", &meter, 1);
        for line in [
            "venue_follow_ws_up{venue=\"lighter\"} 1",
            "venue_follow_streams{venue=\"lighter\"} 14",
            "venue_follow_rest_used{venue=\"lighter\"} 16",
            "venue_follow_rest_limit{venue=\"lighter\"} 60",
            "venue_follow_rest_overrun_total{venue=\"lighter\"} 3",
        ] {
            assert!(text.contains(line), "{line} in\n{text}");
        }
        metrics.went_down();
        let text = metrics.render("lighter", &meter, 1);
        assert!(text.contains("venue_follow_ws_up{venue=\"lighter\"} 0") && text.contains("venue_follow_disconnects_total{venue=\"lighter\"} 1"), "{text}");
    }
}
