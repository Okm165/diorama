//! Hyperliquid's websocket wire, as the shared follower drives it
//! (`diorama_follow`): `allMids`, `activeAssetCtx`, `l2` and `trades` pushes,
//! the primary freshness source (the REST poller backfills a coin the socket
//! has not updated within one poll interval).
//!
//! One upstream socket carries every stream (see [`crate::feed::relay`]):
//! `allMids` from the open, an `activeAssetCtx` for every live coin of every
//! perp dex, and an `l2` book feed and the tape for each coin someone needs.
//! The venue throttles the plain `l2Book` channel to one 20-level frame every
//! 5 to 12 s, while `l2` is a snapshot plus a diff about every half second
//! (the channel its own app uses), rebuilt into full books by
//! [`crate::feed::l2`]. The session itself (the sync of the wanted set, the
//! deadlines, the endpoint rotation, the upstream IP's meter) is the shared
//! follower's; this module is only what is Hyperliquid's.
//!
//! Protocol facts (docs, §16.3): subscriptions are
//! `{"method":"subscribe","subscription":{"type":…}}`; the server must send a
//! message within 60 s, so the client pings every 30 s
//! (`{"method":"ping"}` → `{"channel":"pong"}`). Every message is a typed
//! [`WsMessage`]; an unknown channel is ignored, never fatal.
use crate::feed::l2;
use crate::feed::relay::Stream;
use crate::feed::MarketFeed;
use crate::wire::{AssetCtx, L2Book};
use diorama_anvil::EndpointPool;
use diorama_follow::{Event, Follower, Frame, Keepalive, Op, Protocol};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

/// The data-idle bound. The venue requires the server to send a message
/// within **60 s** (docs §16.3: "the server must send a message within 60 s,
/// so the client pings every 30 s"); 75 s leaves a 15 s margin beyond it, so
/// a compliant quiet feed is never rotated.
const DATA_IDLE_TIMEOUT: Duration = Duration::from_secs(75);

/// One server push (or ack). `channel` tags the payload.
#[derive(Debug, Deserialize)]
#[serde(tag = "channel")]
pub(crate) enum WsMessage {
    #[serde(rename = "allMids")]
    AllMids { data: WsAllMids },
    #[serde(rename = "activeAssetCtx")]
    ActiveAssetCtx { data: WsAssetCtx },
    /// A full book (the plain `l2Book` channel; the lane subscribes `l2`, but
    /// a book frame is folded whichever channel carries it).
    #[serde(rename = "l2Book")]
    L2Book { data: L2Book },
    /// The `l2` feed: a snapshot, then diffs (see [`crate::feed::l2`]).
    #[serde(rename = "l2")]
    L2 { data: serde_json::Value },
    /// The public tape: a list of new trades (no history; the venue sends only
    /// what happened after the subscribe).
    #[serde(rename = "trades")]
    Trades {
        data: Vec<crate::feed::MarketTrade>,
    },
    #[serde(rename = "pong")]
    Pong,
    #[serde(rename = "error")]
    Error { data: String },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WsAllMids {
    mids: BTreeMap<String, Decimal>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WsAssetCtx {
    coin: String,
    ctx: AssetCtx,
}

/// The two classes of venue subscription error. One unknown coin must not
/// take down the whole market lane, while a refused `allMids` or an
/// unrecognized global refusal really does mean this socket cannot serve.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SubscriptionFailure {
    /// The error names a coin the socket carries: drop that coin's streams,
    /// keep the session and the other coins alive.
    Coin(String),
    /// A session-wide refusal (allMids, rate limit, unknown protocol error).
    Session(String),
}

/// One subscription request.
#[derive(Debug, Serialize)]
struct Subscribe<'a> {
    /// `subscribe` or `unsubscribe`.
    method: &'static str,
    subscription: Subscription<'a>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
enum Subscription<'a> {
    #[serde(rename = "allMids")]
    AllMids,
    #[serde(rename = "activeAssetCtx")]
    ActiveAssetCtx { coin: &'a str },
    /// The venue's `l2` feed (`c` is the coin): the book as a snapshot and
    /// diffs, not the throttled `l2Book`.
    #[serde(rename = "l2")]
    L2 { c: &'a str },
    /// The public tape: new trades for the coin.
    #[serde(rename = "trades")]
    Trades { coin: &'a str },
}

#[derive(Debug, Serialize)]
struct Ping {
    method: &'static str,
}

/// Hyperliquid's stream, as the shared follower drives it: the feed it folds
/// into and wants streams for.
pub struct MarketStream {
    pub(crate) feed: Arc<MarketFeed>,
}

/// The market lane: the shared follower over Hyperliquid's stream.
pub type WsClient = Follower<MarketStream>;

/// The market lane for `feed` over the `pool`'s endpoints, spending from the
/// feed's upstream meter (the one its REST reads spend from).
pub fn client(feed: Arc<MarketFeed>, pool: EndpointPool) -> WsClient {
    let (meter, metrics) = (feed.meter.clone(), feed.follow.clone());
    Follower::new(MarketStream { feed }, pool, meter).with_metrics(metrics)
}

/// One subscription frame, encoded. Pure.
fn encode(method: &'static str, subscription: Subscription<'_>) -> Result<String, serde_json::Error> {
    serde_json::to_string(&Subscribe { method, subscription })
}

impl Protocol for MarketStream {
    type Stream = Stream;
    /// The `l2` snapshots each book diff applies to.
    type Socket = l2::Rebuilder;
    const PING_EVERY: Duration = Duration::from_secs(30);
    const IDLE: Duration = DATA_IDLE_TIMEOUT;

    fn opening(&self) -> Result<Vec<String>, serde_json::Error> {
        Ok(vec![encode("subscribe", Subscription::AllMids)?])
    }

    fn ping(&self) -> Result<Keepalive, serde_json::Error> {
        serde_json::to_string(&Ping { method: "ping" }).map(Keepalive::Message)
    }

    fn desired(&self, now_ms: u64) -> BTreeSet<Stream> {
        self.feed.desired_streams(now_ms)
    }

    fn request(&self, op: &Op<Stream>) -> Result<String, serde_json::Error> {
        let (method, stream) = match op {
            Op::Subscribe(stream) => ("subscribe", stream),
            Op::Unsubscribe(stream) => ("unsubscribe", stream),
        };
        encode(
            method,
            match stream {
                Stream::Book(coin) => Subscription::L2 { c: coin },
                Stream::Ctx(coin) => Subscription::ActiveAssetCtx { coin },
                Stream::Trades(coin) => Subscription::Trades { coin },
            },
        )
    }

    fn fold(&self, text: &str, live: &BTreeSet<Stream>, books: &mut l2::Rebuilder, now_ms: u64) -> Frame<Stream> {
        let msg: WsMessage = match serde_json::from_str(text) {
            Ok(msg) => msg,
            Err(e) => {
                tracing::debug!(error = %e, "unparsable websocket message ignored");
                return Frame::Control;
            }
        };
        match msg {
            WsMessage::AllMids { data } => {
                self.feed.put_mids(data.mids, now_ms);
                Frame::Data
            }
            WsMessage::ActiveAssetCtx { data } => {
                self.feed.put_ctx(data.coin, data.ctx, now_ms);
                Frame::Data
            }
            WsMessage::L2Book { data } => {
                let coin = data.coin.clone();
                self.feed.put_book(data, now_ms);
                Frame::Of(Stream::Book(coin))
            }
            WsMessage::L2 { data } => self.fold_l2(&data, live, books, now_ms),
            WsMessage::Trades { data } => {
                self.feed.put_market_trades(data);
                Frame::Data
            }
            // The venue's per-IP subscription limit (measured 2026-12-11 at
            // a pod's restart, its predecessor's socket still counted).
            WsMessage::Error { data } if data.starts_with("Cannot subscribe to more than") => Frame::Saturated,
            WsMessage::Error { data } => match classify_subscription_error(live.iter().map(Stream::coin), &data) {
                // One refused coin is not the lane's failure: allMids and
                // every other stream stay live, the REST poller backfills the
                // coin, and the relay does not ask for it again for a while.
                SubscriptionFailure::Coin(coin) => {
                    Frame::Refused(vec![Stream::Book(coin.clone()), Stream::Ctx(coin.clone()), Stream::Trades(coin)])
                }
                SubscriptionFailure::Session(error) => Frame::Failed(error),
            },
            WsMessage::Pong | WsMessage::Other => Frame::Control,
        }
    }

    fn forget(&self, books: &mut l2::Rebuilder, stream: &Stream) {
        if let Stream::Book(coin) = stream {
            books.forget(coin);
        }
    }

    fn observe(&self, event: Event<'_, Stream>) {
        let metrics = &self.feed.metrics;
        match event {
            // The follower counts its own sessions (`diorama_follow::metrics`).
            Event::Live | Event::Down => {}
            // The gauge names books and contexts; the tape streams are a third
            // channel and stay out of the context count (they are still capped
            // by the same ceiling, see `relay::desired`).
            Event::Synced(live) => {
                let books = live.iter().filter(|s| matches!(s, Stream::Book(_))).count() as u64;
                let ctxs = live.iter().filter(|s| matches!(s, Stream::Ctx(_))).count() as u64;
                metrics.set_relay_streams(books, ctxs);
            }
            // The venue pushes a book on change only, so a book that has
            // delivered its first frame is current for as long as its stream
            // is healthy.
            Event::Current(streams, now_ms) => self.feed.confirm_books(
                streams.into_iter().filter_map(|stream| match stream {
                    Stream::Book(coin) => Some(coin.as_str()),
                    Stream::Ctx(_) | Stream::Trades(_) => None,
                }),
                now_ms,
            ),
            Event::Refused(stream, now_ms) => self.feed.relay.refuse(stream.clone(), now_ms),
        }
    }
}

impl MarketStream {
    /// An `l2` frame: a snapshot or a diff rebuilt into the book the feed
    /// serves; a diff that cannot apply (no snapshot, a gap) to a live book
    /// asks for a fresh snapshot.
    fn fold_l2(&self, data: &serde_json::Value, live: &BTreeSet<Stream>, books: &mut l2::Rebuilder, now_ms: u64) -> Frame<Stream> {
        if let Some(book) = books.apply(data) {
            let coin = book.coin.clone();
            self.feed.put_book(book, now_ms);
            return Frame::Of(Stream::Book(coin));
        }
        match l2::frame_coin(data) {
            Some(coin) if live.contains(&Stream::Book(coin.clone())) => Frame::Resync(Stream::Book(coin)),
            _ => Frame::Control,
        }
    }
}

/// Classify the venue's error frame. A message that names a coin the socket
/// carries (and is not an allMids refusal) is that coin's subscription
/// failing; anything else is session-level. Matching is by whole token, so a
/// coin like `ETH` does not match inside `METHOD`. A token keeps its `:`
/// (`xyz:tsla` is one token, never `xyz` and `tsla`), so a builder coin
/// matches itself and `xyz:BTC` does not match the plain coin `BTC`; a
/// builder coin also matches as a whole substring, for a name whose
/// punctuation would split a token.
fn classify_subscription_error<'a>(
    coins: impl Iterator<Item = &'a str>,
    data: &str,
) -> SubscriptionFailure {
    let lower = data.to_ascii_lowercase();
    if lower.contains("allmids") {
        return SubscriptionFailure::Session(data.to_string());
    }
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != ':')
        .map(|token| token.trim_matches(':'))
        .filter(|token| !token.is_empty())
        .collect();
    for coin in coins {
        let coin_lower = coin.to_ascii_lowercase();
        if tokens.iter().any(|token| *token == coin_lower)
            || (coin_lower.contains(':') && lower.contains(&coin_lower))
        {
            return SubscriptionFailure::Coin(coin.to_string());
        }
    }
    SubscriptionFailure::Session(data.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feed::relay;
    use futures_util::{SinkExt, StreamExt};
    use std::sync::Mutex;
    use tokio_tungstenite::tungstenite::Message;

    #[test]
    fn messages_parse_typed_and_unknown_ignored() {
        let mids = r#"{"channel":"allMids","data":{"mids":{"BTC":"81271.5","ETH":"3000.0"}}}"#;
        let m: WsMessage = serde_json::from_str(mids).unwrap();
        match m {
            WsMessage::AllMids { data } => {
                assert_eq!(data.mids.get("BTC").unwrap(), &Decimal::new(812_715, 1));
            }
            _ => panic!("allMids expected"),
        }
        let ctx = r#"{"channel":"activeAssetCtx","data":{"coin":"BTC","ctx":{"funding":"0.0000125","openInterest":"1","prevDayPx":"1","dayNtlVlm":"1","premium":null,"oraclePx":"81280.0","markPx":"81271.0","midPx":null,"impactPxs":null,"dayBaseVlm":"1"}}}"#;
        let m: WsMessage = serde_json::from_str(ctx).unwrap();
        assert!(matches!(m, WsMessage::ActiveAssetCtx { .. }));
        let pong: WsMessage = serde_json::from_str(r#"{"channel":"pong"}"#).unwrap();
        assert!(matches!(pong, WsMessage::Pong));
        // The venue's public tape: a list of trades, folded into the feed's
        // per-coin tape (the shape measured on the real venue 2026-11-23).
        let tape = r#"{"channel":"trades","data":[{"coin":"BTC","side":"A","px":"81280.5","sz":"0.0025","time":1795403548842,"hash":"0x759c2c1b785e42db77150449652de30207f60001135161ad1964d76e37521cc6","tid":455934785646454,"users":["0xba5f4f92f396e6de20d3dae5eefa65f4ecca806a","0xed8de5c194aa58df656a915912530f0ce8333e5b"]}]}"#;
        let m: WsMessage = serde_json::from_str(tape).unwrap();
        match m {
            WsMessage::Trades { data } => {
                assert_eq!(data.len(), 1);
                assert_eq!(data[0].coin, "BTC");
                assert_eq!(data[0].side, "A");
                assert_eq!(data[0].tid, 455_934_785_646_454);
                assert_eq!(data[0].users.len(), 2);
            }
            _ => panic!("trades expected"),
        }
        let ack: WsMessage = serde_json::from_str(
            r#"{"channel":"subscriptionResponse","data":{"method":"subscribe"}}"#,
        )
        .unwrap();
        assert!(matches!(ack, WsMessage::Other));
    }

    fn pool() -> EndpointPool {
        EndpointPool::new(
            &["wss://example.invalid/ws".to_string()],
            diorama_anvil::Scheme::Ws,
            diorama_anvil::PoolPolicy::default(),
        )
        .unwrap()
    }

    /// A client over a feed that lists BTC and a delisted OLD on the default
    /// dex and `xyz:TSLA` on a builder dex.
    fn client() -> WsClient {
        let feed = Arc::new(MarketFeed::memory(Vec::new()));
        let mut default = crate::sim::meta_of(&[("BTC", 40), ("OLD", 10)]);
        default.universe[1].is_delisted = Some(true);
        feed.put_meta(default, 1);
        feed.put_dex_meta("xyz".to_string(), crate::sim::meta_of(&[("xyz:TSLA", 10)]), 1);
        super::client(feed, pool())
    }

    /// The lane's stream (its protocol) and the upstream meter it spends.
    fn stream(client: &WsClient) -> &MarketStream {
        client.protocol()
    }

    type SessionState = diorama_follow::Socket<MarketStream>;

    /// Fold one text frame on `state` as the session does.
    fn handle(client: &WsClient, state: &mut SessionState, text: &str) -> diorama_follow::Handled<Stream> {
        let lane = stream(client);
        state.handle(lane, &lane.feed.meter, text, crate::now_ms())
    }

    #[test]
    fn subscriptions_serialize_to_the_documented_shape() {
        let encode = |method, sub| encode(method, sub).unwrap();
        assert_eq!(
            encode("subscribe", Subscription::AllMids),
            r#"{"method":"subscribe","subscription":{"type":"allMids"}}"#
        );
        assert_eq!(
            encode("subscribe", Subscription::ActiveAssetCtx { coin: "BTC" }),
            r#"{"method":"subscribe","subscription":{"type":"activeAssetCtx","coin":"BTC"}}"#
        );
        assert_eq!(
            encode("unsubscribe", Subscription::L2 { c: "xyz:TSLA" }),
            r#"{"method":"unsubscribe","subscription":{"type":"l2","c":"xyz:TSLA"}}"#,
            "a builder coin keeps its colon"
        );
    }

    fn frames(client: &WsClient, state: &mut SessionState, now: u64) -> Vec<String> {
        let lane = stream(client);
        state.sync(lane, &lane.feed.meter, now).unwrap()
    }

    fn sub(coin: &str) -> String {
        format!(r#"{{"method":"subscribe","subscription":{{"type":"l2","c":"{coin}"}}}}"#)
    }

    fn ctx_sub(coin: &str) -> String {
        format!(
            r#"{{"method":"subscribe","subscription":{{"type":"activeAssetCtx","coin":"{coin}"}}}}"#
        )
    }

    fn trade_sub(coin: &str) -> String {
        format!(r#"{{"method":"subscribe","subscription":{{"type":"trades","coin":"{coin}"}}}}"#)
    }

    /// The first sync subscribes a context for every live coin of every dex
    /// (the delisted one waits until it is wanted); a wanted coin adds its
    /// book; a second sync with nothing changed sends nothing.
    #[test]
    fn the_first_sync_subscribes_every_live_context_and_a_wanted_book() {
        let client = client();
        let mut state = SessionState::default();
        let now = crate::now_ms();
        let mut first = frames(&client, &mut state, now);
        first.sort();
        assert_eq!(first, [ctx_sub("BTC"), ctx_sub("xyz:TSLA")]);
        assert!(frames(&client, &mut state, now).is_empty(), "nothing new");

        assert!(stream(&client).feed.want_book("xyz:TSLA"));
        assert_eq!(
            frames(&client, &mut state, now),
            [sub("xyz:TSLA"), trade_sub("xyz:TSLA")],
            "a wanted coin adds its book and its tape"
        );
        assert_eq!(stream(&client).feed.metrics.relay_streams(), (1, 2));
    }

    /// The grace: a coin nobody needs any more is unsubscribed only after the
    /// grace window; a downstream lease holds it for as long as it lives.
    #[test]
    fn a_book_is_unsubscribed_after_the_last_user_left_plus_the_grace() {
        let client = client();
        let mut state = SessionState::default();
        let now = crate::now_ms();
        let _ = frames(&client, &mut state, now);
        let lease = stream(&client).feed.lease_coin("BTC").unwrap();
        assert_eq!(frames(&client, &mut state, now), [sub("BTC"), trade_sub("BTC")]);
        assert!(
            frames(&client, &mut state, now + 10 * relay::GRACE_MS).is_empty(),
            "a lease holds the stream"
        );
        drop(lease);
        let released = crate::now_ms();
        assert!(
            frames(&client, &mut state, released + relay::GRACE_MS - 2_000).is_empty(),
            "still inside the grace"
        );
        assert_eq!(
            frames(&client, &mut state, released + relay::GRACE_MS + 2_000),
            [
                r#"{"method":"unsubscribe","subscription":{"type":"l2","c":"BTC"}}"#,
                r#"{"method":"unsubscribe","subscription":{"type":"trades","coin":"BTC"}}"#,
            ],
            "the book and its tape go after the grace"
        );
    }

    /// A reconnect is a fresh session state: the whole live set is
    /// resubscribed, books included.
    #[test]
    fn a_reconnect_resubscribes_the_live_set() {
        let client = client();
        let now = crate::now_ms();
        assert!(stream(&client).feed.want_book("BTC"));
        let mut first = SessionState::default();
        let mut before = frames(&client, &mut first, now);
        before.sort();
        let mut second = SessionState::default();
        let mut after = frames(&client, &mut second, now);
        after.sort();
        assert_eq!(before, after);
        assert_eq!(after.len(), 4, "two contexts, the wanted book and its tape");
    }

    /// The upstream meter bounds a resubscribe burst: the rest waits for the
    /// next sync instead of exceeding the venue's per-minute message limit
    /// (`feed::limits::LIMITS`, 2,000 a minute across every socket).
    #[test]
    fn a_burst_of_subscribes_is_bounded_by_the_venues_message_limit() {
        let client = client();
        let now = crate::now_ms();
        let limit = crate::feed::limits::LIMITS.ws_messages_per_minute;
        assert_eq!(stream(&client).feed.meter.take_messages(limit - 1, now), limit - 1);
        let mut state = SessionState::default();
        assert_eq!(frames(&client, &mut state, now).len(), 1, "one left");
        assert_eq!(state.live().len(), 1);
        assert!(frames(&client, &mut state, now).is_empty(), "the minute is spent");
    }

    /// A per-coin refusal is isolated; an allMids/global refusal rotates. This
    /// is the classification the session's error arm branches on.
    #[test]
    fn subscription_errors_classify_per_coin_vs_session() {
        let coins = || ["BTC", "ETH"].into_iter();
        assert_eq!(
            classify_subscription_error(coins(), "activeAssetCtx BTC: unknown coin"),
            SubscriptionFailure::Coin("BTC".into())
        );
        assert_eq!(
            classify_subscription_error(coins(), "ETH subscription refused: invalid coin"),
            SubscriptionFailure::Coin("ETH".into())
        );
        assert_eq!(
            classify_subscription_error(coins(), "allMids subscription refused"),
            SubscriptionFailure::Session("allMids subscription refused".into())
        );
        assert_eq!(
            classify_subscription_error(coins(), "rate limited; retry later"),
            SubscriptionFailure::Session("rate limited; retry later".into())
        );
        // Whole-token matching: a coin name inside another word is not it.
        assert!(matches!(
            classify_subscription_error(coins(), "METHOD unsupported"),
            SubscriptionFailure::Session(_)
        ));
    }

    /// A builder coin's refusal names `dex:COIN`: it must isolate that coin
    /// (tokenising on `:` split it into `xyz` and `tsla` and never matched, so
    /// one refused builder coin rotated the whole socket), and must not be
    /// mistaken for the plain coin of the same ticker.
    #[test]
    fn a_builder_coin_refusal_is_isolated_to_that_coin() {
        let coins = || ["BTC", "xyz:TSLA", "xyz:BTC"].into_iter();
        assert_eq!(
            classify_subscription_error(coins(), "Invalid subscription: activeAssetCtx xyz:TSLA"),
            SubscriptionFailure::Coin("xyz:TSLA".into())
        );
        assert_eq!(
            classify_subscription_error(coins(), "xyz:tsla: unknown coin"),
            SubscriptionFailure::Coin("xyz:TSLA".into())
        );
        assert_eq!(
            classify_subscription_error(coins(), "l2Book xyz:BTC refused"),
            SubscriptionFailure::Coin("xyz:BTC".into())
        );
        // The plain ticker is still its own coin.
        assert_eq!(
            classify_subscription_error(coins(), "l2Book BTC refused"),
            SubscriptionFailure::Coin("BTC".into())
        );
        // A dex alone is not a coin.
        assert!(matches!(
            classify_subscription_error(coins(), "unknown dex xyz"),
            SubscriptionFailure::Session(_)
        ));
    }

    /// Law: the venue's per-IP subscription limit (its error at a pod's
    /// restart, the predecessor's socket still counted, 2026-12-11) keeps the
    /// session: the undelivered subscriptions are dropped and subscribing
    /// pauses, where it used to fail and reconnect the whole socket.
    #[test]
    fn the_venues_subscription_limit_pauses_rather_than_fails() {
        let client = client();
        let mut state = SessionState::default();
        let _ = frames(&client, &mut state, crate::now_ms());
        let handled = handle(&client, &mut state, r#"{"channel":"error","data":"Cannot subscribe to more than 1000 channels."}"#);
        assert!(matches!(handled, diorama_follow::Handled::Saturated(_)), "{handled:?}");
        assert!(state.live().is_empty(), "nothing had delivered: every subscription dropped");
    }

    /// A refused coin leaves the live set and the relay does not ask for it
    /// again inside the cooldown.
    #[test]
    fn a_refused_coin_is_dropped_and_not_asked_for_again() {
        let client = client();
        let mut state = SessionState::default();
        let now = crate::now_ms();
        let _ = frames(&client, &mut state, now);
        let handled = handle(&client, &mut state, r#"{"channel":"error","data":"Invalid subscription: activeAssetCtx xyz:TSLA"}"#);
        assert!(matches!(handled, diorama_follow::Handled::Refused(_)), "the session is kept");
        assert!(!state.live().contains(&Stream::Ctx("xyz:TSLA".into())));
        assert!(
            frames(&client, &mut state, now).is_empty(),
            "the refused coin is not resubscribed in the cooldown"
        );
    }

    /// The idle bound is past the venue's own 60 s bound on the server's
    /// sends: a compliant quiet feed is never rotated.
    #[test]
    fn the_idle_bound_is_past_the_venues_own() {
        assert!(<MarketStream as Protocol>::IDLE > Duration::from_secs(60));
        assert!(<MarketStream as Protocol>::PING_EVERY < Duration::from_secs(60));
    }

    /// The book is a WSS channel, not only a REST read: an `l2Book` push is
    /// folded into the same cache the `/info` `l2Book` handler serves, and it
    /// counts as live data (a session that only pushes books is healthy).
    #[test]
    fn an_l2_book_push_is_folded_as_a_live_book() {
        let client = client();
        let feed = Arc::clone(&stream(&client).feed);
        let mut state = SessionState::default();
        let frame = r#"{"channel":"l2Book","data":{"coin":"BTC","time":1700000000000,"levels":[[{"px":"100.5","sz":"1.0","n":2}],[{"px":"101.0","sz":"2.0","n":1}]],"spread":"0.5"}}"#;
        assert_eq!(handle(&client, &mut state, frame), diorama_follow::Handled::Data { first: true });
        let book = feed
            .book("BTC", crate::now_ms())
            .expect("the pushed book is served");
        assert_eq!(book.levels[0][0].px, Decimal::new(1005, 1));
        assert_eq!(book.levels[0][0].n, 2);
        assert_eq!(book.levels[1][0].px, Decimal::new(1010, 1));
    }

    /// The `l2` feed: a snapshot starts the book, each diff lands in the same
    /// cache `/info` serves (so the book moves at the venue's own cadence), and
    /// a diff that cannot apply resubscribes the stream for a fresh snapshot.
    #[test]
    fn the_l2_feed_rebuilds_the_book_and_a_broken_diff_resubscribes() {
        let client = client();
        let now = crate::now_ms();
        assert!(stream(&client).feed.want_book("BTC"));
        let mut state = SessionState::default();
        let _ = frames(&client, &mut state, now);
        let feed = Arc::clone(&stream(&client).feed);
        let feed_frame = |state: &mut SessionState, text: &str| {
            handle(&client, state, text);
        };
        feed_frame(
            &mut state,
            r#"{"channel":"l2","data":{"s":{"coin":"BTC","time":5,"levels":[[{"px":"100","sz":"1","n":2},{"px":"99","sz":"1","n":1}],[{"px":"101","sz":"1","n":1}]]}}}"#,
        );
        assert!(state.seen().contains(&Stream::Book("BTC".into())));
        feed_frame(
            &mut state,
            r#"{"channel":"l2","data":{"u":{"c":"BTC","t":6,"l":[[{"p":"100","s":"7"}],[{"p":"100.5","s":"3"}]],"r":[[1],[]]}}}"#,
        );
        let book = feed.book("BTC", crate::now_ms()).expect("served");
        assert_eq!(book.levels[0].len(), 1);
        assert_eq!(book.levels[0][0].sz, Decimal::from(7));
        assert_eq!(book.levels[1][0].px, Decimal::new(1005, 1));
        assert_eq!(book.levels[1].len(), 2);

        // A diff for a coin the lane has no snapshot of: resubscribe it.
        state.venue_mut().forget("BTC");
        feed_frame(
            &mut state,
            r#"{"channel":"l2","data":{"u":{"c":"BTC","t":7,"l":[[],[]],"r":[[],[]]}}}"#,
        );
        assert!(state.pending_resync().contains(&Stream::Book("BTC".into())));
        assert_eq!(
            frames(&client, &mut state, now),
            [
                r#"{"method":"unsubscribe","subscription":{"type":"l2","c":"BTC"}}"#.to_string(),
                sub("BTC")
            ]
        );
        assert!(state.pending_resync().is_empty());
    }

    /// A book whose first frame arrived is confirmed current while the socket
    /// delivers; one that never delivered is not conjured.
    #[test]
    fn a_delivering_book_stream_is_confirmed_a_silent_one_is_not() {
        let client = client();
        let now = crate::now_ms();
        assert!(stream(&client).feed.want_book("BTC"));
        let mut state = SessionState::default();
        let _ = frames(&client, &mut state, now);
        let frame = r#"{"channel":"l2Book","data":{"coin":"BTC","time":1,"levels":[[{"px":"100","sz":"1","n":1}],[{"px":"101","sz":"1","n":1}]]}}"#;
        handle(&client, &mut state, frame);
        assert!(state.seen().contains(&Stream::Book("BTC".into())));
        // 40 s on, with no new push, the confirmation keeps the quiet book fresh.
        let later = now + 40_000;
        assert!(matches!(
            stream(&client).feed.book_age("BTC", later, MarketFeed::MAX_STALE_MS),
            crate::feed::BookAge::Stale(_)
        ));
        stream(&client).observe(Event::Current(state.current(), later));
        assert_eq!(
            stream(&client).feed.book_age("BTC", later, MarketFeed::MAX_STALE_MS),
            crate::feed::BookAge::Fresh
        );
    }

    /// A fake upstream venue: accepts one websocket at a time, records every
    /// text frame it receives, answers each `activeAssetCtx`/`l2Book`
    /// subscribe with one push, and drops the first connection after a push
    /// to exercise the reconnect. The real lane (the shared follower over
    /// [`MarketStream`]) runs against it end to end.
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one scripted upstream: the sequence is the test
    async fn the_lane_relays_streams_and_resubscribes_after_a_reconnect() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let received: Arc<Mutex<Vec<(usize, String)>>> = Arc::default();
        let connections = Arc::new(AtomicUsize::new(0));
        let (seen, conns) = (received.clone(), connections.clone());
        let server = tokio::spawn(async move {
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let id = conns.fetch_add(1, Ordering::Relaxed);
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
                    while let Some(Ok(Message::Text(text))) = socket.next().await {
                        let text = text.to_string();
                        seen.lock().unwrap().push((id, text.clone()));
                        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                        let sub = &value["subscription"];
                        let reply = match (value["method"].as_str(), sub["type"].as_str()) {
                            (Some("subscribe"), Some("activeAssetCtx")) => Some(format!(
                                r#"{{"channel":"activeAssetCtx","data":{{"coin":"{}","ctx":{{"funding":"0.0000125","openInterest":"1","prevDayPx":"1","dayNtlVlm":"1","premium":null,"oraclePx":"{}","markPx":"{}","midPx":"{}","impactPxs":null,"dayBaseVlm":"1"}}}}}}"#,
                                sub["coin"].as_str().unwrap(),
                                100 + id,
                                100 + id,
                                100 + id,
                            )),
                            (Some("subscribe"), Some("l2")) => Some(format!(
                                r#"{{"channel":"l2","data":{{"s":{{"coin":"{}","time":1,"levels":[[{{"px":"99","sz":"1","n":1}}],[{{"px":"101","sz":"1","n":1}}]]}}}}}}"#,
                                sub["c"].as_str().unwrap()
                            )),
                            _ => None,
                        };
                        if let Some(reply) = reply {
                            if socket.send(Message::Text(reply.into())).await.is_err() {
                                return;
                            }
                        }
                        // The first connection is dropped once it has served
                        // a book: the lane must come back and resubscribe.
                        if id == 0 && text.contains(r#""type":"l2""#) {
                            tokio::time::sleep(Duration::from_millis(300)).await;
                            return;
                        }
                    }
                });
            }
        });

        let feed = Arc::new(MarketFeed::memory(Vec::new()));
        feed.put_meta(crate::sim::meta_of(&[("BTC", 40)]), 1);
        feed.put_dex_meta("xyz".to_string(), crate::sim::meta_of(&[("xyz:TSLA", 10)]), 1);
        let pool = EndpointPool::new(
            &[format!("ws://{addr}")],
            diorama_anvil::Scheme::Ws,
            diorama_anvil::PoolPolicy::default(),
        )
        .unwrap();
        let task = tokio::spawn(super::client(feed.clone(), pool).run());

        // Contexts for every coin of every dex arrive with nobody asking.
        let wait = |feed: Arc<MarketFeed>, coin: &'static str, mark: i64| async move {
            for _ in 0..150 {
                if feed.mark(coin) == Some(Decimal::from(mark)) {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            false
        };
        assert!(wait(feed.clone(), "BTC", 100).await, "BTC ctx relayed");
        assert!(wait(feed.clone(), "xyz:TSLA", 100).await, "builder ctx too");
        // A wanted builder coin gets its book streamed.
        assert!(feed.want_book("xyz:TSLA"));
        let mut book = None;
        for _ in 0..150 {
            book = feed.book("xyz:TSLA", crate::now_ms());
            if book.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(book.is_some(), "the builder book is relayed live");
        // The first connection drops; the second resubscribes the live set
        // (contexts and the wanted book) and its pushes land.
        assert!(
            wait(feed.clone(), "BTC", 101).await,
            "BTC ctx after reconnect"
        );
        let log = received.lock().unwrap().clone();
        let on = |id: usize, needle: &str| {
            log.iter()
                .any(|(conn, text)| *conn == id && text.contains(needle))
        };
        for id in [0, 1] {
            assert!(on(id, r#""type":"allMids""#), "allMids on connection {id}");
            assert!(on(id, r#""coin":"BTC""#) && on(id, r#""coin":"xyz:TSLA""#));
        }
        assert!(
            log.iter()
                .any(|(conn, text)| *conn == 1 && text.contains(r#""type":"l2""#)),
            "the book stream was resubscribed after the reconnect"
        );
        task.abort();
        server.abort();
    }

    /// Read-only against the real venue (`cargo test -- --ignored live_relay`):
    /// the registry from `perpDexs` + `allPerpMetas`, then the real lane over
    /// the real socket. Every live coin of every dex must get a context, and a
    /// wanted builder coin its book, within the budget. Nothing is signed or
    /// placed: only info reads and subscriptions.
    #[tokio::test]
    #[ignore = "network: reads the real venue"]
    #[allow(clippy::too_many_lines)] // one scripted live run
    async fn live_relay_against_the_real_venue() {
        let rest = crate::feed::rest::RestClient::new(&["https://api.hyperliquid.xyz".to_string()])
            .unwrap();
        let listed = rest
            .info::<Vec<serde_json::Value>>(&crate::wire::InfoRequest::PerpDexs)
            .await
            .unwrap();
        let metas = rest
            .info::<Vec<crate::wire::Meta>>(&crate::wire::InfoRequest::AllPerpMetas)
            .await
            .unwrap();
        let names: Vec<String> = listed
            .iter()
            .map(|entry| {
                entry
                    .get("name")
                    .and_then(|n| n.as_str())
                    .unwrap_or_default()
                    .to_string()
            })
            .collect();
        let feed = Arc::new(MarketFeed::memory(Vec::new()));
        feed.put_perp_dexs(
            names
                .iter()
                .map(|name| {
                    if name.is_empty() {
                        None
                    } else {
                        Some(crate::wire::PerpDex {
                            name: name.clone(),
                            full_name: String::new(),
                            deployer: alloy_primitives::Address::ZERO,
                            oracle_updater: None,
                            fee_recipient: None,
                            asset_to_streaming_oi_cap: Vec::new(),
                            asset_to_funding_clamp: Vec::new(),
                            asset_to_funding_interest_rate: Vec::new(),
                            asset_to_funding_multiplier: Vec::new(),
                            sub_deployers: Vec::new(),
                        })
                    }
                })
                .collect(),
        );
        for (name, meta) in names.iter().zip(metas.into_iter()) {
            feed.put_dex_meta(name.clone(), meta, crate::now_ms());
        }
        let live = feed.permanent_ctx_coins();
        let pool = EndpointPool::new(
            &["wss://api.hyperliquid.xyz/ws".to_string()],
            diorama_anvil::Scheme::Ws,
            diorama_anvil::PoolPolicy::default(),
        )
        .unwrap();
        let task = tokio::spawn(super::client(feed.clone(), pool).run());
        assert!(feed.want_book("xyz:TSLA"));
        assert!(feed.want_book("BTC"));
        tokio::time::sleep(Duration::from_secs(25)).await;
        let now = crate::now_ms();
        let missing: Vec<&String> = live
            .iter()
            .filter(|coin| feed.stale_ms(coin, now).is_none_or(|age| age > 10_000))
            .collect();
        println!(
            "live coins {}, without a fresh ctx {}: {:?}",
            live.len(),
            missing.len(),
            &missing[..missing.len().min(10)]
        );
        println!("streams (books, ctxs) {:?}", feed.metrics.relay_streams());
        for coin in ["xyz:TSLA", "BTC"] {
            let book = feed.book(coin, now).expect("book relayed");
            println!(
                "{coin} book levels {}/{}",
                book.levels[0].len(),
                book.levels[1].len()
            );
            assert_eq!(
                feed.book_age(coin, now, MarketFeed::MAX_STALE_MS),
                crate::feed::BookAge::Fresh
            );
        }
        println!(
            "xyz:TSLA mid {:?}",
            feed.all_mids_of("xyz").0.get("xyz:TSLA")
        );
        assert!(missing.len() * 20 < live.len(), "nearly every coin is live");
        // The `l2` feed moves a busy book about twice a second (the plain
        // `l2Book` channel would show one change per 5 to 12 s).
        let mut stamps = std::collections::BTreeSet::new();
        for _ in 0..100 {
            if let Some(book) = feed.book("BTC", crate::now_ms()) {
                stamps.insert(book.time);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        println!("BTC book updates in 10 s: {}", stamps.len());
        assert!(stamps.len() >= 6, "the book follows the l2 feed's cadence");
        task.abort();
    }
}
