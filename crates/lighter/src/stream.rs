//! Lighter's websocket wire (`/stream`,
//! <https://docs.lighter.xyz/api/websocket>), as the shared follower drives it
//! (`diorama_follow`): the venue's live market data, the way a client of the
//! venue reads it.
//!
//! - `market_stats/all`, subscribed when a socket opens: every perp's mark,
//!   index and published funding rate, about three pushes a second (measured
//!   2026-12-11: 235 perps, 18 pushes in 6 s, each carrying the markets that
//!   changed). The plane's rate is `current_funding_rate`, the venue's own
//!   estimate of the payment it will make at the hour (`funding_rate` is the
//!   last one paid), in percent an hour: ETH's read `0.0011` when the venue's
//!   `GET /api/v1/funding-rates` gave its 8-hour figure as 9.6e-5, i.e.
//!   0.0012 % an hour; the plane holds fractions, so it is divided by 100.
//! - `order_book/{market_id}` for each book wanted (the unit's kept markets
//!   and the ones someone needs, `LighterMarket::wanted_markets`): a snapshot
//!   of the whole book on subscribe, then the levels that changed every
//!   50 ms, a size of zero removing a level (measured: `"0.00000"`). An update
//!   continues the book when its `begin_nonce` is the previous update's
//!   `nonce`; one that does not is a gap, and the book is resubscribed for a
//!   fresh snapshot. A delta that arrives before its snapshot (in flight from
//!   the subscription just dropped) waits for the snapshot, so one gap never
//!   becomes two. The served book is the top `book_depth` levels a side;
//!   Lighter names no order count per level, so each level reads as one order.
//!   The venue's page (read 2026-12-13): the channel "sends a complete
//!   snapshot on subscription, but only state changes after that", "in
//!   batches, every 50ms". A book that does not change is therefore silent,
//!   exactly as a subscription that died is, and the socket cannot tell
//!   them apart. Nothing here calls a silent book current: a book is
//!   renewed only by a push of its own channel that the socket carries, and
//!   one silent past a poll interval is read again over REST
//!   (`crate::follow`, one of the follower's requests a book a pass);
//!   failing that it ages into stale. Falsifier of the cost: the kept
//!   markets' books read over REST every pass while their channels are
//!   subscribed, which says those books really are quiet that long.
//!   A push states two clocks of the venue's, kept as received with the book
//!   they came with (`diorama_market::book::VenueClocks`): `order_book`'s
//!   `last_updated_at`, when the venue last changed the book, in
//!   microseconds, and the push's own `timestamp`, when the venue sent it,
//!   in milliseconds (the venue's page, read 2026-12-13: its example reads
//!   `1774884082309144` and `1774884082326`). The served stream states them
//!   again (`crate::serve`); the sim's own clock judges only how long ago
//!   the push arrived.
//! - `trade/{market_id}` with each book wanted: the venue's tape (trades and
//!   liquidation trades), kept for the served `trade` channel
//!   (`crate::serve`); each `market_stats` entry is kept field by field as
//!   the venue stated it (`crate::market::Stats`), for the served
//!   `market_stats` channel. An entry that carries some fields only moves
//!   those and renews those: the market's quote takes the carried values,
//!   its rate's sample the instant the rate was last carried, and its clock
//!   the instant of the quote field carried longest ago, so an omitted mark,
//!   index or rate is never made current by the fields beside it.
//!
//! The socket is kept alive with websocket ping frames (the docs: one frame
//! every two minutes; a ping frame is not counted against the 200 messages a
//! minute). A `shutdown` push (a server draining for a deploy) ends the
//! session as served: the follower opens a new socket at once. An error push
//! (`{"error":{"code","message"}}`) names no channel (measured: an unknown
//! market answers `30005 Invalid Channel:  (marketId)`), so no stream can be
//! singled out as refused: it is logged and the socket kept; a socket the
//! venue will not serve is closed by the venue.
use crate::market::LighterMarket;
use diorama_anvil::EndpointPool;
use diorama_follow::{Event, Follower, Frame, Keepalive, Op, Protocol};
use diorama_market::book::{Book, Level, VenueClocks};
use diorama_market::market::Market;
use diorama_market::meter::Meter;
use diorama_market::plane::Quote;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

/// The most book streams at once: the venue allows 1,000 subscriptions an
/// IP; a book beyond this many waits, its reads served over REST.
pub const MAX_BOOKS: usize = 300;

/// The data-idle bound. Lighter documents no bound on its own sends, but
/// `market_stats/all` pushes about three times a second, so 75 s of silence
/// is a dead socket (Hyperliquid's bound, there from its documented 60 s).
const DATA_IDLE_TIMEOUT: Duration = Duration::from_secs(75);

/// One upstream subscription.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Channel {
    /// `order_book/{market_id}`.
    Book(u16),
    /// `trade/{market_id}`.
    Trades(u16),
}

impl Channel {
    /// The channel as a subscription names it (`order_book/0`).
    fn name(&self) -> String {
        match self {
            Self::Book(id) => format!("order_book/{id}"),
            Self::Trades(id) => format!("trade/{id}"),
        }
    }
}

/// One subscription request.
#[derive(Serialize)]
struct Request<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    channel: &'a str,
}

/// One push, by its `type`.
#[derive(Deserialize)]
#[serde(tag = "type")]
enum Push {
    #[serde(rename = "subscribed/order_book")]
    BookSnapshot {
        channel: String,
        order_book: WireBook,
        /// When the venue sent the push (milliseconds).
        timestamp: Option<u64>,
    },
    #[serde(rename = "update/order_book")]
    BookUpdate {
        channel: String,
        order_book: WireBook,
        timestamp: Option<u64>,
    },
    /// `market_stats/all`: the markets keyed by id, each read on its own (a
    /// market that does not parse is skipped, never the whole push).
    #[serde(rename = "subscribed/market_stats", alias = "update/market_stats")]
    Stats { market_stats: BTreeMap<String, serde_json::Value> },
    /// `trade/{id}`: the subscription's recent trades, then each new batch.
    #[serde(rename = "subscribed/trade", alias = "update/trade")]
    Trades {
        channel: String,
        #[serde(default)]
        trades: Vec<serde_json::Value>,
        #[serde(default)]
        liquidation_trades: Vec<serde_json::Value>,
    },
    #[serde(rename = "shutdown")]
    Shutdown,
    #[serde(other)]
    Other,
}

/// An `order_book` payload (the fields read).
#[derive(Deserialize)]
struct WireBook {
    asks: Vec<WireLevel>,
    bids: Vec<WireLevel>,
    nonce: u64,
    begin_nonce: u64,
    /// When the venue last changed the book (microseconds).
    last_updated_at: Option<u64>,
}

#[derive(Deserialize)]
struct WireLevel {
    price: Decimal,
    size: Decimal,
}

/// One `order_book` push: its channel, its payload, when the venue sent it,
/// and whether it is the subscription's snapshot.
struct BookPush<'a> {
    channel: &'a str,
    book: &'a WireBook,
    sent: Option<u64>,
    snapshot: bool,
}

/// One market of `market_stats` (the fields read).
#[derive(Deserialize)]
struct WireStats {
    symbol: String,
    mark_price: Decimal,
    index_price: Decimal,
    /// Percent an hour.
    current_funding_rate: Decimal,
}

/// An error push.
#[derive(Deserialize)]
struct WireError {
    error: WireErrorBody,
}

#[derive(Deserialize)]
struct WireErrorBody {
    code: u32,
    message: String,
}

/// One market's book as one socket rebuilt it.
#[derive(Debug, Default)]
struct Ladder {
    bids: BTreeMap<Decimal, Decimal>,
    asks: BTreeMap<Decimal, Decimal>,
    /// The last update's `nonce`: the next one's `begin_nonce`.
    nonce: u64,
    /// The venue's clocks of the last push applied, when it stated both.
    clocks: Option<VenueClocks>,
}

impl Ladder {
    /// Apply `book`'s levels (a zero size removes one) and take its nonce
    /// and, with the push's `sent`, its clocks.
    fn apply(&mut self, book: &WireBook, sent: Option<u64>) {
        for (side, levels) in [(&mut self.bids, &book.bids), (&mut self.asks, &book.asks)] {
            for level in levels {
                if level.size.is_zero() {
                    side.remove(&level.price);
                } else {
                    side.insert(level.price, level.size);
                }
            }
        }
        self.nonce = book.nonce;
        self.clocks = book.last_updated_at.zip(sent).map(|(updated, sent)| VenueClocks { updated, sent });
    }

    /// The book served: the top `depth` levels a side, best first.
    fn book(&self, symbol: &str, depth: usize, now_ms: u64) -> Book {
        let level = |(px, sz): (&Decimal, &Decimal)| Level { px: *px, sz: *sz, n: 1 };
        Book {
            coin: symbol.to_string(),
            time: now_ms,
            levels: [self.bids.iter().rev().take(depth).map(level).collect(), self.asks.iter().take(depth).map(level).collect()],
            spread: None,
            clocks: self.clocks,
        }
    }
}

/// What one socket keeps: each streamed market's book.
#[derive(Debug, Default)]
pub struct Ladders {
    books: BTreeMap<u16, Ladder>,
}

/// Lighter's stream, as the shared follower drives it: the market it folds
/// into and wants books for.
pub struct MarketStream {
    market: Arc<LighterMarket>,
    /// The levels a side the served book keeps.
    depth: usize,
}

/// The market lane: the shared follower over Lighter's stream.
pub type StreamClient = Follower<MarketStream>;

/// The market lane for `market` over `pool`'s endpoints, spending from the
/// upstream IP's `meter` (the one the REST reads spend from), serving books
/// `depth` levels a side.
pub fn client(market: Arc<LighterMarket>, pool: EndpointPool, meter: Arc<Meter>, depth: usize) -> StreamClient {
    let metrics = market.follow_metrics();
    Follower::new(MarketStream { market, depth }, pool, meter).with_metrics(metrics)
}

/// One subscription frame, encoded. Pure.
fn request(kind: &str, channel: &str) -> Result<String, serde_json::Error> {
    serde_json::to_string(&Request { kind, channel })
}

/// The market id a push's `channel` names (`order_book:0`).
fn market_id(channel: &str) -> Option<u16> {
    channel.split(':').nth(1)?.parse().ok()
}

impl Protocol for MarketStream {
    type Stream = Channel;
    type Socket = Ladders;
    /// Half the docs' two minutes.
    const PING_EVERY: Duration = Duration::from_secs(60);
    const IDLE: Duration = DATA_IDLE_TIMEOUT;
    /// The venue's "Max Inflight Messages: 50" (its rate-limits page, read
    /// 2026-12-13), with ten held back for the messages the count cannot see
    /// answered (an unsubscribe). Past it the venue answers each message
    /// `30009 Too Many Websocket Messages!` and may close the socket
    /// (measured 13:11Z that day: a reconnect's single burst drew 21 and a
    /// close).
    const MAX_INFLIGHT: usize = 40;

    fn opening(&self) -> Result<Vec<String>, serde_json::Error> {
        Ok(vec![request("subscribe", "market_stats/all")?])
    }

    fn ping(&self) -> Result<Keepalive, serde_json::Error> {
        Ok(Keepalive::Frame)
    }

    fn desired(&self, now_ms: u64) -> BTreeSet<Channel> {
        let Some(listing) = self.market.listing() else {
            return BTreeSet::new();
        };
        self.market
            .wanted_markets(now_ms)
            .iter()
            .filter_map(|symbol| listing.by_symbol(symbol))
            .take(MAX_BOOKS)
            .flat_map(|listed| [Channel::Book(listed.detail.market_id), Channel::Trades(listed.detail.market_id)])
            .collect()
    }

    fn request(&self, op: &Op<Channel>) -> Result<String, serde_json::Error> {
        match op {
            Op::Subscribe(channel) => request("subscribe", &channel.name()),
            Op::Unsubscribe(channel) => request("unsubscribe", &channel.name()),
        }
    }

    fn fold(&self, text: &str, live: &BTreeSet<Channel>, ladders: &mut Ladders, now_ms: u64) -> Frame<Channel> {
        let Ok(push) = serde_json::from_str::<Push>(text) else {
            match serde_json::from_str::<WireError>(text) {
                Ok(e) => tracing::warn!(code = e.error.code, message = %e.error.message, "lighter stream: the venue answered an error; keeping the socket"),
                Err(e) => tracing::debug!(error = %e, "lighter stream: a push not read"),
            }
            return Frame::Control;
        };
        match push {
            Push::BookSnapshot { channel, order_book, timestamp } => {
                self.fold_book(&BookPush { channel: &channel, book: &order_book, sent: timestamp, snapshot: true }, live, ladders, now_ms)
            }
            Push::BookUpdate { channel, order_book, timestamp } => {
                self.fold_book(&BookPush { channel: &channel, book: &order_book, sent: timestamp, snapshot: false }, live, ladders, now_ms)
            }
            Push::Stats { market_stats } => {
                self.fold_stats(&market_stats, now_ms);
                Frame::Data
            }
            Push::Trades { channel, trades, liquidation_trades } => {
                let Some(id) = market_id(&channel).filter(|id| live.contains(&Channel::Trades(*id))) else {
                    return Frame::Control;
                };
                self.market.put_trades(id, &trades);
                self.market.put_trades(id, &liquidation_trades);
                self.market.changed();
                Frame::Of(Channel::Trades(id))
            }
            Push::Shutdown => Frame::Closing,
            Push::Other => Frame::Control,
        }
    }

    fn forget(&self, ladders: &mut Ladders, channel: &Channel) {
        match channel {
            Channel::Book(id) => {
                ladders.books.remove(id);
            }
            Channel::Trades(_) => {}
        }
    }

    /// Nothing to keep: Lighter's errors name no channel, so no stream is
    /// refused, and the socket's gauges are the follower's.
    fn observe(&self, _event: Event<'_, Channel>) {}
}

impl MarketStream {
    /// One `order_book` push: a snapshot replaces the socket's book, an
    /// update continues it or is a gap. The rebuilt book lands in the plane.
    /// A push of a channel the socket does not carry (never subscribed, or a
    /// late one after its unsubscribe) is folded nowhere.
    fn fold_book(&self, push: &BookPush<'_>, live: &BTreeSet<Channel>, ladders: &mut Ladders, now_ms: u64) -> Frame<Channel> {
        let Some(id) = market_id(push.channel).filter(|id| live.contains(&Channel::Book(*id))) else {
            return Frame::Control;
        };
        let book = push.book;
        if push.snapshot {
            let mut ladder = Ladder::default();
            ladder.apply(book, push.sent);
            ladders.books.insert(id, ladder);
        } else {
            // An update before its snapshot is in flight from a dropped
            // subscription: the snapshot follows.
            let Some(ladder) = ladders.books.get_mut(&id) else {
                return Frame::Control;
            };
            if book.begin_nonce != ladder.nonce {
                return Frame::Resync(Channel::Book(id));
            }
            ladder.apply(book, push.sent);
        }
        let listed = self.market.listing().and_then(|listing| listing.by_id(id).map(|l| l.detail.symbol.clone()));
        if let (Some(symbol), Some(ladder)) = (listed, ladders.books.get(&id)) {
            if !self.market.plane().stalled(now_ms) {
                self.market.plane().put_book(ladder.book(&symbol, self.depth, now_ms), now_ms);
                self.market.changed();
            }
        }
        Frame::Of(Channel::Book(id))
    }

    /// One `market_stats` push: each market's entry folded field by field
    /// into what is kept for it, and its quote (mark, index, published rate)
    /// set from the entry as it then stands, each of the three at its own
    /// clock ([`quote_clocks`]). A market whose kept entry does not yet hold
    /// the three (it was never sent whole) stays unquoted.
    fn fold_stats(&self, stats: &BTreeMap<String, serde_json::Value>, now_ms: u64) {
        if self.market.plane().stalled(now_ms) {
            return;
        }
        for (id, entry) in stats {
            let Ok(id) = id.parse::<u16>() else {
                continue;
            };
            let kept = self.market.put_stats(id, entry, now_ms);
            let whole = serde_json::Value::Object(kept.entry.clone());
            let (Ok(stats), Some(clocks)) = (WireStats::deserialize(&whole), quote_clocks(&kept)) else {
                tracing::debug!(market = id, "lighter stream: a market's stats hold no whole quote yet; unquoted");
                continue;
            };
            let quote = Quote {
                mark: stats.mark_price,
                oracle: stats.index_price,
                funding: stats.current_funding_rate / Decimal::ONE_HUNDRED,
            };
            self.market.plane().put_quote_seen(&stats.symbol, quote, clocks);
        }
        self.market.changed();
    }
}

/// A kept entry's quote clocks: when its rate was last carried, and when
/// the stalest of its mark, index and rate was (`None` until the venue has
/// carried all three). Pure.
fn quote_clocks(kept: &crate::market::Stats) -> Option<(u64, u64)> {
    let [mark, index, rate] = ["mark_price", "index_price", "current_funding_rate"].map(|field| kept.seen_at(field));
    Some((rate?, mark?.min(index?).min(rate?)))
}

#[cfg(test)]
#[path = "stream_tests.rs"]
mod tests;
