//! The upstream subscription relay: which `l2` book, `activeAssetCtx`,
//! `trades` and `candle` streams the single upstream socket carries.
//!
//! The venue sim mirrors the real venue, so every coin of every perp dex is a
//! first-class market. Three policies decide what the socket carries:
//!
//! - **Contexts (mark/oracle/funding/OI/mid) are permanent**: every live
//!   (non-delisted) coin of the dex registry has an `activeAssetCtx` stream.
//!   Measured on the real venue: about one push per coin per second, ~280 B
//!   each, so the whole set is a few hundred messages per second and ~130
//!   KiB/s: modest, and it makes every coin's mark, funding and OI live
//!   without the REST sweep.
//! - **Books are demand-driven**: the `l2` feed is subscribed for a coin only while
//!   someone needs it. A *lease* (a downstream websocket subscription holds
//!   one until it unsubscribes or disconnects) keeps a coin wanted; a *touch*
//!   (an order placed, a held position or resting order, an `/info` `l2Book`
//!   read) keeps it wanted for the grace window. After the last user left plus
//!   [`GRACE_MS`] the stream is unsubscribed.
//! - **Candles are by listener**: a `candle` stream of one coin and interval
//!   is carried exactly while a downstream session listens to it
//!   (`super::candles`), with no grace: the chart that left does not read it.
//!
//! The venue allows 1000 subscriptions and 2000 sent messages per minute per
//! IP (docs); the shared follower spends both from the upstream IP's meter
//! (`diorama_market::meter`), and the desired set stays below the first here
//! ([`MAX_STREAMS`]). The relay is pure bookkeeping: it computes the desired
//! stream set; the shared follower (`diorama_follow`, driven through
//! `feed::ws`) diffs it against what a socket carries and performs the sends.
use diorama_follow::interest::{Interest, Refusals};
pub(crate) use diorama_follow::interest::Lease;
#[cfg(test)]
pub(crate) use diorama_follow::interest::{GRACE_MS, REFUSAL_COOLDOWN_MS};
use std::collections::BTreeSet;
use std::sync::Arc;

/// The ceiling on the socket's streams (the venue allows 1000 per IP; the
/// allMids stream and other sockets of the same IP share that limit).
pub(crate) const MAX_STREAMS: usize = 850;

/// The most book streams at once (a lease or touch beyond it waits: REST
/// serves its book).
pub(crate) const MAX_BOOKS: usize = 300;

/// One upstream stream. The coin is the venue's name (`BTC`, `xyz:TSLA`).
/// The order is the subscribe order when the venue's limits admit only part
/// of a wave (a reconnect while the old socket is still counted): contexts
/// (every coin's mark and oracle) first, as they win the cap.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stream {
    Ctx(String),
    Book(String),
    /// The public trade tape: new trades only, as the venue serves them. Wanted
    /// exactly while a downstream client subscribes to the coin's `trades`, so
    /// the upstream cost follows the demand (the lease's coin is the same one).
    Trades(String),
    /// A coin's candles at one interval (the venue's `candle` channel),
    /// wanted exactly while a downstream session listens to them.
    Candle(String, String),
}

impl Stream {
    /// The coin the stream is of.
    pub(crate) fn coin(&self) -> &str {
        match self {
            Self::Book(coin) | Self::Ctx(coin) | Self::Trades(coin) | Self::Candle(coin, _) => coin,
        }
    }
}

/// The coins someone needs (`diorama_follow::interest`, shared with the
/// Lighter sim) and the streams the venue refused, with Hyperliquid's own
/// rule for which streams the socket carries ([`Relay::desired`]).
#[derive(Debug, Default)]
pub(crate) struct Relay {
    interest: Arc<Interest>,
    refusals: Refusals<Stream>,
}

impl Relay {
    /// Keep `coin` wanted for the grace window from `now_ms`.
    pub(crate) fn touch(&self, coin: &str, now_ms: u64) {
        self.interest.touch(coin, now_ms);
    }

    /// Hold `coin` wanted until the lease is dropped.
    pub(crate) fn lease(&self, coin: &str, now_ms: u64) -> Lease {
        self.interest.lease(coin, now_ms)
    }

    /// The wanted coins at `now_ms`, most important first, and the ones whose
    /// grace just ran out (their cached book goes with them).
    pub(crate) fn sweep(&self, now_ms: u64) -> (Vec<String>, Vec<String>) {
        self.interest.sweep(now_ms)
    }

    /// The venue refused a stream: keep it out of the desired set for the
    /// cooldown.
    pub(crate) fn refuse(&self, stream: Stream, now_ms: u64) {
        self.refusals.refuse(stream, now_ms);
    }

    /// The streams the socket should carry: a context for every permanent
    /// coin and for every wanted coin, a book and a tape for the wanted
    /// coins in priority order, then the listened `candles` (each a coin and
    /// an interval), all inside [`MAX_STREAMS`] and [`MAX_BOOKS`]. Contexts
    /// win the cap (a book waits for REST before a mark does), and a chart
    /// waits before a book does.
    pub(crate) fn desired(
        &self,
        permanent_ctx: &[String],
        wanted: &[String],
        candles: &[(String, String)],
        now_ms: u64,
    ) -> BTreeSet<Stream> {
        let refused = self.refusals.current(now_ms);
        let mut out: BTreeSet<Stream> = BTreeSet::new();
        for coin in permanent_ctx.iter().chain(wanted) {
            let stream = Stream::Ctx(coin.clone());
            if out.len() < MAX_STREAMS && !refused.contains(&stream) {
                out.insert(stream);
            }
        }
        let mut books = 0usize;
        for coin in wanted {
            let stream = Stream::Book(coin.clone());
            if books >= MAX_BOOKS || out.len() >= MAX_STREAMS {
                break;
            }
            if !refused.contains(&stream) {
                out.insert(stream);
                books += 1;
            }
        }
        // The tape follows the same demand and the same cap: a coin someone
        // watches is a coin whose trades a strategy may read.
        let mut tapes = 0usize;
        for coin in wanted {
            let stream = Stream::Trades(coin.clone());
            if tapes >= MAX_BOOKS || out.len() >= MAX_STREAMS {
                break;
            }
            if !refused.contains(&stream) {
                out.insert(stream);
                tapes += 1;
            }
        }
        for (coin, interval) in candles {
            let stream = Stream::Candle(coin.clone(), interval.clone());
            if out.len() >= MAX_STREAMS {
                break;
            }
            if !refused.contains(&stream) {
                out.insert(stream);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn coins(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| (*n).to_string()).collect()
    }

    #[test]
    fn desired_is_ctx_for_everyone_and_books_for_the_wanted_inside_the_caps() {
        let relay = Relay::default();
        let minute = [("BTC".to_string(), "1m".to_string())];
        let desired = relay.desired(&coins(&["BTC", "ETH"]), &coins(&["xyz:TSLA", "BTC"]), &minute, 0);
        let expected: BTreeSet<Stream> = [
            Stream::Ctx("BTC".into()),
            Stream::Ctx("ETH".into()),
            Stream::Ctx("xyz:TSLA".into()),
            Stream::Book("xyz:TSLA".into()),
            Stream::Book("BTC".into()),
            Stream::Trades("xyz:TSLA".into()),
            Stream::Trades("BTC".into()),
            Stream::Candle("BTC".into(), "1m".into()),
        ]
        .into_iter()
        .collect();
        assert_eq!(desired, expected);

        // The book cap: the wanted list is in priority order, the first
        // MAX_BOOKS get a stream.
        let many: Vec<String> = (0..MAX_BOOKS + 20).map(|i| format!("C{i}")).collect();
        let desired = relay.desired(&[], &many, &[], 0);
        let books: Vec<&Stream> = desired
            .iter()
            .filter(|s| matches!(s, Stream::Book(_)))
            .collect();
        assert_eq!(books.len(), MAX_BOOKS);
        assert!(desired.contains(&Stream::Book("C0".into())));
        assert!(!desired.contains(&Stream::Book(format!("C{}", MAX_BOOKS + 1))));
        // The tape follows the same priority order inside the overall ceiling
        // (every wanted coin also carries its context, so the tapes take what
        // the stream cap leaves).
        assert!(desired.len() <= MAX_STREAMS);
        assert!(desired.contains(&Stream::Trades("C0".into())));
        assert!(!desired.contains(&Stream::Trades(format!("C{}", MAX_BOOKS + 1))));
    }

    /// The subscription cap: contexts keep their slots, books take what is
    /// left, and nothing exceeds the ceiling the venue's 1000 limit leaves.
    #[test]
    fn the_total_never_exceeds_the_subscription_cap() {
        let relay = Relay::default();
        let permanent: Vec<String> = (0..MAX_STREAMS - 10).map(|i| format!("P{i}")).collect();
        let wanted: Vec<String> = (0..50).map(|i| format!("W{i}")).collect();
        let charts: Vec<(String, String)> = (0..50).map(|i| (format!("W{i}"), "1m".to_string())).collect();
        let desired = relay.desired(&permanent, &wanted, &charts, 0);
        assert_eq!(desired.len(), MAX_STREAMS);
        assert!(!desired.iter().any(|s| matches!(s, Stream::Candle(..))), "a chart waits before a context or a book does");
        let ctxs = desired
            .iter()
            .filter(|s| matches!(s, Stream::Ctx(_)))
            .count();
        assert!(ctxs > permanent.len(), "wanted coins keep their ctx too");
        const { assert!(MAX_STREAMS < 1000) }; // well below the venue's limit
    }

    #[test]
    fn a_refused_stream_is_left_out_until_its_cooldown_ends() {
        let relay = Relay::default();
        relay.refuse(Stream::Book("BAD".into()), 1_000);
        let wanted = coins(&["BAD"]);
        assert!(!relay
            .desired(&[], &wanted, &[], 2_000)
            .contains(&Stream::Book("BAD".into())));
        assert!(relay
            .desired(&[], &wanted, &[], 1_000 + REFUSAL_COOLDOWN_MS + 1)
            .contains(&Stream::Book("BAD".into())));
    }
}
