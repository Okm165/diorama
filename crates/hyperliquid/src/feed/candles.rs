//! The `candle` channel's source: the venue's own candle stream, carried on
//! the follower's one socket.
//!
//! Candles are market data, and the sim has no trade tape of its own to build
//! them from, so a `candle` subscription is served by the real venue the marks
//! come from. This hub is the interest and the fan-out, nothing else: one
//! upstream stream is wanted per `(coin, interval)` while at least one
//! session listens ([`CandleHub::wanted`]); the follower carries it as
//! [`super::relay::Stream::Candle`] beside the books and contexts, so its
//! subscription slot and its subscribe and unsubscribe messages are spent
//! from the upstream IP's meter like every other stream's
//! (`diorama_follow::stream`), and no connection but the follower's exists.
//! Every listener of one `(coin, interval)` shares that one stream: each
//! gets the latest candle on subscribe and each update after it. When the
//! last one leaves, the stream is no longer wanted and the follower's next
//! sync unsubscribes it.
//!
//! The frame is the venue's own text, handed on untouched. Its shape is the
//! captured one (`api/fixtures/real.json`, `candle`): one candle object a
//! frame, `s` its coin and `i` its interval. The venue's subscription page
//! lists the channel's data as `Candle[]` (read 2026-12-13); a frame that is
//! an array does not decode here and is ignored, which a listener would see
//! as a silent stream. Pure: no IO and no clock.
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use tokio::sync::broadcast;

/// The frames a slow listener may fall behind by before it skips to the
/// newest (they are one candle's successive states; only the latest matters).
const BACKLOG: usize = 64;

/// One upstream candle stream: the venue's coin and interval.
pub(crate) type Key = (String, String);

/// The length in milliseconds of a candle interval the venue lists
/// (`1m` to `1M`, its subscription and info pages, read 2026-12-13); `None`
/// for any other. A month is counted at its shortest, 28 days: the most
/// candles a window can hold is what a caller bounds with it. Pure.
pub(crate) fn interval_ms(interval: &str) -> Option<u64> {
    const MINUTE: u64 = 60_000;
    const DAY: u64 = 1_440 * MINUTE;
    Some(match interval {
        "1m" => MINUTE,
        "3m" => 3 * MINUTE,
        "5m" => 5 * MINUTE,
        "15m" => 15 * MINUTE,
        "30m" => 30 * MINUTE,
        "1h" => 60 * MINUTE,
        "2h" => 120 * MINUTE,
        "4h" => 240 * MINUTE,
        "8h" => 480 * MINUTE,
        "12h" => 720 * MINUTE,
        "1d" => DAY,
        "3d" => 3 * DAY,
        "1w" => 7 * DAY,
        "1M" => 28 * DAY,
        _ => return None,
    })
}

/// One wanted stream: its listeners and the last frame the venue pushed.
struct Carried {
    tx: broadcast::Sender<String>,
    last: Option<String>,
}

/// The candle streams sessions listen to, one per `(coin, interval)`.
#[derive(Default)]
pub(crate) struct CandleHub {
    /// Whether a follower carries the hub's streams. Without one (a sim built
    /// with no market lane) nothing can serve a candle.
    carried: AtomicBool,
    streams: Mutex<BTreeMap<Key, Carried>>,
}

/// One session's view of a stream.
pub(crate) struct CandleSub {
    rx: broadcast::Receiver<String>,
    first: Option<String>,
}

impl CandleSub {
    /// The candle the hub held when this session subscribed, once.
    pub(crate) fn take_first(&mut self) -> Option<String> {
        self.first.take()
    }

    /// The newest candle pushed since the last call (older ones are the same
    /// candle's earlier states; the chart only wants the latest).
    pub(crate) fn latest(&mut self) -> Option<String> {
        let mut newest = None;
        loop {
            match self.rx.try_recv() {
                Ok(frame) => newest = Some(frame),
                Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(_) => return newest,
            }
        }
    }
}

impl CandleHub {
    fn streams(&self) -> MutexGuard<'_, BTreeMap<Key, Carried>> {
        self.streams.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A follower carries the hub's streams from now on (the market lane
    /// says so when it is built).
    pub(crate) fn carry(&self) {
        self.carried.store(true, Ordering::Relaxed);
    }

    /// Listen to one candle stream, sharing it with whoever already does.
    /// `None` when no follower carries the hub (nothing can serve candles).
    pub(crate) fn subscribe(&self, coin: &str, interval: &str) -> Option<CandleSub> {
        if !self.carried.load(Ordering::Relaxed) {
            return None;
        }
        let mut streams = self.streams();
        let carried = streams.entry((coin.to_string(), interval.to_string())).or_insert_with(|| Carried {
            tx: broadcast::channel(BACKLOG).0,
            last: None,
        });
        Some(CandleSub {
            rx: carried.tx.subscribe(),
            first: carried.last.clone(),
        })
    }

    /// The streams someone listens to, in order. A stream whose last
    /// listener left is dropped here, under the lock `subscribe` takes, so a
    /// listener never joins a stream that is being dropped.
    pub(crate) fn wanted(&self) -> Vec<Key> {
        let mut streams = self.streams();
        streams.retain(|_, carried| carried.tx.receiver_count() > 0);
        streams.keys().cloned().collect()
    }

    /// Hand the venue's `frame` for `(coin, interval)` to its listeners and
    /// keep it for the next one to join. A frame for a stream nobody listens
    /// to (a late one, after its unsubscribe) is dropped.
    pub(crate) fn publish(&self, coin: &str, interval: &str, frame: &str) {
        let mut streams = self.streams();
        if let Some(carried) = streams.get_mut(&(coin.to_string(), interval.to_string())) {
            carried.last = Some(frame.to_string());
            // No listener is not an error: the stream is dropped at the next
            // `wanted`.
            let _ = carried.tx.send(frame.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hub() -> CandleHub {
        let hub = CandleHub::default();
        hub.carry();
        hub
    }

    /// Law: every listener of one `(coin, interval)` shares one wanted
    /// stream; a later one gets the latest candle at once; each gets the
    /// updates; the stream stays wanted until the last one leaves, and a
    /// different interval of the same coin is a stream of its own.
    #[test]
    fn listeners_of_one_coin_and_interval_share_one_stream_until_the_last_leaves() {
        let hub = hub();
        let mut first = hub.subscribe("BTC", "1m").unwrap();
        assert_eq!(first.take_first(), None, "nothing pushed yet");
        hub.publish("BTC", "1m", "a");
        let mut second = hub.subscribe("BTC", "1m").unwrap();
        assert_eq!(hub.wanted(), [("BTC".to_string(), "1m".to_string())], "two listeners, one stream");
        assert_eq!(second.take_first().as_deref(), Some("a"), "the latest candle on subscribe");
        hub.publish("BTC", "1m", "b");
        assert_eq!((first.latest().as_deref(), second.latest().as_deref()), (Some("b"), Some("b")));
        let _hour = hub.subscribe("BTC", "1h").unwrap();
        assert_eq!(hub.wanted().len(), 2, "another interval is another stream");
        drop(first);
        assert_eq!(hub.wanted().len(), 2, "one listener still holds it");
        drop(second);
        assert_eq!(hub.wanted(), [("BTC".to_string(), "1h".to_string())], "the last listener left: no longer wanted");
        hub.publish("BTC", "1m", "late");
        assert_eq!(hub.subscribe("BTC", "1m").unwrap().take_first(), None, "a late frame of the dropped stream was not kept");
    }

    #[test]
    fn a_session_gets_the_latest_candle_not_the_backlog() {
        let hub = hub();
        let mut sub = hub.subscribe("BTC", "1m").unwrap();
        hub.publish("BTC", "1m", "a");
        hub.publish("BTC", "1m", "b");
        assert_eq!(sub.latest().as_deref(), Some("b"));
        assert_eq!(sub.latest(), None);
    }

    /// The venue's fourteen intervals, each with its length; nothing else.
    #[test]
    fn the_listed_intervals_have_a_length_and_no_other_does() {
        let listed = ["1m", "3m", "5m", "15m", "30m", "1h", "2h", "4h", "8h", "12h", "1d", "3d", "1w", "1M"];
        let lengths: Vec<u64> = listed.iter().map(|i| interval_ms(i).unwrap()).collect();
        assert!(lengths.windows(2).all(|pair| pair[0] < pair[1]), "in the venue's order, each longer than the last");
        assert_eq!((lengths[0], lengths[5], lengths[10]), (60_000, 3_600_000, 86_400_000));
        for other in ["2m", "1s", "", "1mo", "1H"] {
            assert_eq!(interval_ms(other), None, "{other}");
        }
    }

    #[test]
    fn the_hub_cannot_serve_candles_without_a_follower() {
        let hub = CandleHub::default();
        assert!(hub.subscribe("BTC", "1m").is_none());
        assert!(hub.wanted().is_empty());
    }
}
