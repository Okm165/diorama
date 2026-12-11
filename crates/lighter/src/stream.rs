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
//! - `trade/{market_id}` with each book wanted: the venue's tape (trades and
//!   liquidation trades), kept for the served `trade` channel
//!   (`crate::serve`); each `market_stats` entry is kept as the venue sent
//!   it, for the served `market_stats` channel.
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
use diorama_market::book::{Book, Level};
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
    BookSnapshot { channel: String, order_book: WireBook },
    #[serde(rename = "update/order_book")]
    BookUpdate { channel: String, order_book: WireBook },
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
}

#[derive(Deserialize)]
struct WireLevel {
    price: Decimal,
    size: Decimal,
}

/// One `order_book` push: its channel, its payload, and whether it is the
/// subscription's snapshot.
struct BookPush<'a> {
    channel: &'a str,
    book: &'a WireBook,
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
}

impl Ladder {
    /// Apply `book`'s levels (a zero size removes one) and take its nonce.
    fn apply(&mut self, book: &WireBook) {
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
    }

    /// The book served: the top `depth` levels a side, best first.
    fn book(&self, symbol: &str, depth: usize, now_ms: u64) -> Book {
        let level = |(px, sz): (&Decimal, &Decimal)| Level { px: *px, sz: *sz, n: 1 };
        Book {
            coin: symbol.to_string(),
            time: now_ms,
            levels: [self.bids.iter().rev().take(depth).map(level).collect(), self.asks.iter().take(depth).map(level).collect()],
            spread: None,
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
            Push::BookSnapshot { channel, order_book } => {
                self.fold_book(&BookPush { channel: &channel, book: &order_book, snapshot: true }, live, ladders, now_ms)
            }
            Push::BookUpdate { channel, order_book } => {
                self.fold_book(&BookPush { channel: &channel, book: &order_book, snapshot: false }, live, ladders, now_ms)
            }
            Push::Stats { market_stats } => {
                self.fold_stats(&market_stats, now_ms);
                Frame::Data
            }
            Push::Trades { channel, trades, liquidation_trades } => {
                let Some(id) = market_id(&channel) else {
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

    fn observe(&self, event: Event<'_, Channel>) {
        match event {
            // The venue pushes a book on change only, so a book that has
            // delivered is current while its stream is healthy.
            Event::Current(channels, now_ms) => {
                let Some(listing) = self.market.listing() else {
                    return;
                };
                let symbols: Vec<&str> = channels
                    .into_iter()
                    .filter_map(|channel| match channel {
                        Channel::Book(id) => listing.by_id(*id),
                        Channel::Trades(_) => None,
                    })
                    .map(|listed| listed.detail.symbol.as_str())
                    .collect();
                if !self.market.plane().stalled(now_ms) {
                    self.market.plane().confirm_books(symbols, now_ms);
                }
            }
            // Lighter's errors name no channel, so no stream is refused; the
            // socket's gauges are the follower's (no Lighter metrics yet).
            Event::Live | Event::Down | Event::Synced(_) | Event::Refused(..) => {}
        }
    }
}

impl MarketStream {
    /// One `order_book` push: a snapshot replaces the socket's book, an
    /// update continues it or is a gap. The rebuilt book lands in the plane.
    fn fold_book(&self, push: &BookPush<'_>, live: &BTreeSet<Channel>, ladders: &mut Ladders, now_ms: u64) -> Frame<Channel> {
        let Some(id) = market_id(push.channel) else {
            return Frame::Control;
        };
        let book = push.book;
        if push.snapshot {
            let mut ladder = Ladder::default();
            ladder.apply(book);
            ladders.books.insert(id, ladder);
        } else {
            // An update before its snapshot is in flight from a dropped
            // subscription: the snapshot follows.
            let Some(ladder) = ladders.books.get_mut(&id) else {
                return Frame::Control;
            };
            if book.begin_nonce != ladder.nonce {
                return if live.contains(&Channel::Book(id)) { Frame::Resync(Channel::Book(id)) } else { Frame::Control };
            }
            ladder.apply(book);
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

    /// One `market_stats` push: each market's mark, index and published rate.
    fn fold_stats(&self, stats: &BTreeMap<String, serde_json::Value>, now_ms: u64) {
        if self.market.plane().stalled(now_ms) {
            return;
        }
        for (id, entry) in stats {
            let Ok(stats) = WireStats::deserialize(entry) else {
                tracing::debug!("lighter stream: a market's stats did not parse; skipped");
                continue;
            };
            if let Ok(id) = id.parse::<u16>() {
                self.market.put_stats(id, entry.clone());
            }
            let quote = Quote {
                mark: stats.mark_price,
                oracle: stats.index_price,
                funding: stats.current_funding_rate / Decimal::ONE_HUNDRED,
            };
            self.market.plane().put_quote(&stats.symbol, quote, now_ms);
        }
        self.market.changed();
    }
}

#[cfg(test)]
#[path = "stream_tests.rs"]
mod tests;
