//! The Lighter sim's own `/stream`, served to its clients as Lighter serves
//! it (<https://docs.lighter.xyz/api/websocket>), on the session both sims
//! share (`diorama_follow::serve`): the market channels `order_book/{id}`,
//! `market_stats/{id}` or `market_stats/all`, and `trade/{id}`, from the same
//! composed market the REST reads serve (a scenario's held price and the
//! engine's consumed levels included).
//!
//! Measured on the venue (2026-12-11), and answered the same: a socket opens
//! with `{"session_id", "type":"connected"}`; a subscription's first push is
//! its `subscribed/…` frame (no separate ack), each later one `update/…`;
//! `ping` is answered `pong`; an unsubscribe `{"type":"unsubscribed",
//! "channel"}`; a repeat subscribe `30003 Already Subscribed to : {channel}`,
//! a repeat unsubscribe `30002 Not Subscribed to : {channel}`; text that is
//! no JSON `30000 Invalid Json`; an unknown channel `30005 Invalid Channel`
//! and an unknown market `30005 Invalid Channel:  (marketId)`. A request of
//! another `type` is answered `30000 Invalid Json` (not measured).
//!
//! - `order_book`: the whole served book on subscribe (`begin_nonce` 0),
//!   then the levels that changed, a removed one at size zero, each update's
//!   `begin_nonce` the previous one's `nonce` (the venue's continuity rule);
//!   nothing when nothing changed. `last_updated_at` and `timestamp` are the
//!   venue's own for a book its stream delivered, as received
//!   (`crate::stream`): when the venue last changed the book, in
//!   microseconds, and when it sent the push that did, in milliseconds. So a
//!   reader measures the venue's age of the book, the mirror's delay
//!   included, never the instant the sim happened to send its frame. A book
//!   with no clocks of the venue's (read over REST, whose answer states
//!   none, or a scenario's) is stamped with the sim's: the instant it was
//!   read (a scenario's present), and the frame's own send time. The sim's
//!   own consumption of a level changes the served sizes and not the clocks.
//! - `market_stats`: the venue's own entry for each market, its mark, index
//!   and current funding rate the plane's (as `orderBookDetails` is served);
//!   `all` sends every market on subscribe, then the markets that changed.
//! - `trade`: the venue's tape (`crate::stream`), the last [`RECENT`] trades
//!   and liquidation trades on subscribe, then each new batch. The sim's own
//!   executions are its `GET /api/v1/trades`, not this tape.
//!
//! - `account_all/{account}`: one account's state (`crate::account_all`):
//!   a snapshot, then what changed, at the session's tick (not the market's
//!   change signal). Served only where the server holds the venue
//!   ([`StreamServer::with_venue`]); an account the venue does not know is
//!   `30005 Invalid Channel` (not measured).
//!
//! A book or tape subscription leases its market, so the follower streams
//! it while a client watches (`diorama_follow::interest`). Pure but for the
//! socket's session and a book's warm read.
use crate::listing::MarketDetail;
use crate::market::LighterMarket;
use diorama_follow::interest::Lease;
use diorama_follow::serve::Served;
use diorama_market::book::VenueClocks;
use diorama_market::market::Market;
use rust_decimal::Decimal;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

/// The trades a `trade` subscription's first frame carries, of each kind.
pub const RECENT: usize = 50;

/// A burst of market changes is coalesced over this window: the venue's own
/// `order_book` batching (docs: "every 50ms").
const COALESCE: Duration = Duration::from_millis(50);

/// The push tick: a market channel's read of a quiet market, and the account
/// channel's cadence (a change reaches its subscriber within a tick).
const PUSH_EVERY: Duration = Duration::from_secs(1);

/// How long one frame's write may take: the venue's own bound for a reader
/// that does not keep up ("Writes to slow clients time out after 250 ms by
/// default", its WebSocket page, read 2026-12-13). A protocol fact.
const SEND_WITHIN: Duration = Duration::from_millis(250);

/// One channel a client subscribes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sub {
    Book(u16),
    /// One market's, or `all` (`None`).
    Stats(Option<u16>),
    Trades(u16),
    /// One account's `account_all`.
    Account(u64),
}

impl Sub {
    /// The channel as a push names it (`order_book:0`, `market_stats:all`).
    #[must_use]
    pub fn pushed(&self) -> String {
        match self {
            Self::Book(id) => format!("order_book:{id}"),
            Self::Stats(None) => "market_stats:all".into(),
            Self::Stats(Some(id)) => format!("market_stats:{id}"),
            Self::Trades(id) => format!("trade:{id}"),
            Self::Account(account) => crate::account_all::channel(*account),
        }
    }

    /// The market whose book and tape the subscription reads.
    fn market(&self) -> Option<u16> {
        match self {
            Self::Book(id) | Self::Trades(id) | Self::Stats(Some(id)) => Some(*id),
            Self::Stats(None) | Self::Account(_) => None,
        }
    }
}

/// Why a channel cannot be subscribed.
#[derive(Debug, PartialEq, Eq)]
enum Refused {
    /// Not a channel the venue serves.
    Channel,
    /// A served channel of a market the venue does not list.
    Market,
}

/// What a live subscription remembers between pushes.
enum Mem {
    /// The levels last sent (price text to size text, bids and asks) and
    /// that update's nonce; `None` before the snapshot.
    Book(Option<([BTreeMap<String, String>; 2], u64)>),
    /// Each market's entry last sent; `None` before the first frame.
    Stats(Option<BTreeMap<u16, Value>>),
    /// The tape number last sent; `None` before the first frame.
    Trades(Option<u64>),
    /// What the account's channel last sent; `None` before the snapshot.
    Account(Option<crate::account_all::Sent>),
}

/// One live subscription.
pub struct Live {
    sub: Sub,
    mem: Mem,
    /// The market stays streamed while this subscription lives.
    _lease: Option<Lease>,
}

/// The served stream over the venue's market.
pub struct StreamServer {
    market: Arc<LighterMarket>,
    /// The venue, for the account channels (`None`: market channels only).
    venue: Option<Arc<crate::venue::Venue>>,
}

/// Lighter's error frame. Pure.
fn error(code: u32, message: &str) -> String {
    json!({ "error": { "code": code, "message": message } }).to_string()
}

/// A session id in a UUID's shape, from the process's randomness.
fn session_id() -> String {
    let hex = format!("{:032x}", crate::tokens::random());
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

impl StreamServer {
    #[must_use]
    pub fn new(market: Arc<LighterMarket>) -> Self {
        Self { market, venue: None }
    }

    /// The same server, serving the account channels from `venue`.
    #[must_use]
    pub fn with_venue(mut self, venue: Arc<crate::venue::Venue>) -> Self {
        self.venue = Some(venue);
        self
    }

    /// The listed market `id`'s details.
    fn detail(&self, id: u16) -> Option<MarketDetail> {
        Some(self.market.listing()?.by_id(id)?.detail.clone())
    }

    /// A subscribe or unsubscribe request's channel, or why it is refused.
    fn parse(&self, channel: &str) -> Result<Sub, Refused> {
        let (kind, rest) = channel.split_once('/').ok_or(Refused::Channel)?;
        if kind == "market_stats" && rest == "all" {
            return Ok(Sub::Stats(None));
        }
        if kind == "account_all" {
            let venue = self.venue.as_ref().ok_or(Refused::Channel)?;
            let account: u64 = rest.parse().map_err(|_| Refused::Channel)?;
            return crate::account_all::known(venue, account).then_some(Sub::Account(account)).ok_or(Refused::Channel);
        }
        let make: fn(u16) -> Sub = match kind {
            "order_book" => Sub::Book,
            "trade" => Sub::Trades,
            "market_stats" => |id| Sub::Stats(Some(id)),
            _ => return Err(Refused::Channel),
        };
        let id: u16 = rest.parse().map_err(|_| Refused::Market)?;
        self.detail(id).ok_or(Refused::Market)?;
        Ok(make(id))
    }

    fn subscribe(&self, channel: &str, subs: &mut Vec<Live>) -> Option<String> {
        let sub = match self.parse(channel) {
            Ok(sub) => sub,
            Err(Refused::Channel) => return Some(error(30_005, "Invalid Channel")),
            Err(Refused::Market) => return Some(error(30_005, "Invalid Channel:  (marketId)")),
        };
        if subs.iter().any(|live| live.sub == sub) {
            return Some(error(30_003, &format!("Already Subscribed to : {}", sub.pushed())));
        }
        let lease = match sub {
            Sub::Book(id) | Sub::Trades(id) => self.detail(id).and_then(|d| self.market.lease(&d.symbol)),
            Sub::Stats(_) | Sub::Account(_) => None,
        };
        let mem = match sub {
            Sub::Book(_) => Mem::Book(None),
            Sub::Stats(_) => Mem::Stats(None),
            Sub::Trades(_) => Mem::Trades(None),
            Sub::Account(_) => Mem::Account(None),
        };
        subs.push(Live { sub, mem, _lease: lease });
        None
    }

    fn unsubscribe(&self, channel: &str, subs: &mut Vec<Live>) -> String {
        let Ok(sub) = self.parse(channel) else {
            return error(30_005, "Invalid Channel");
        };
        let before = subs.len();
        subs.retain(|live| live.sub != sub);
        if subs.len() == before {
            return error(30_002, &format!("Not Subscribed to : {}", sub.pushed()));
        }
        json!({ "type": "unsubscribed", "channel": sub.pushed() }).to_string()
    }

    /// The served book's levels as text (bids, asks) and its clocks: the
    /// venue's when the book carries them, else the sim's (the book's own
    /// time in microseconds, and `now_ms`).
    fn levels(&self, id: u16, now_ms: u64) -> Option<([BTreeMap<String, String>; 2], VenueClocks)> {
        let detail = self.detail(id)?;
        let book = self.market.book(&detail.symbol, now_ms)?;
        let time = book.clocks.unwrap_or(VenueClocks { updated: book.time.saturating_mul(1_000), sent: now_ms });
        let side = |levels: &[diorama_market::book::Level]| -> BTreeMap<String, String> {
            levels
                .iter()
                .map(|l| (price_text(l.px, detail.price_decimals), size_text(l.sz, detail.size_decimals)))
                .collect()
        };
        Some(([side(&book.levels[0]), side(&book.levels[1])], time))
    }

    fn book_frames(&self, id: u16, mem: &mut Option<([BTreeMap<String, String>; 2], u64)>, now_ms: u64) -> Vec<String> {
        let Some((next, clocks)) = self.levels(id, now_ms) else {
            return Vec::new();
        };
        let zero = self.detail(id).map_or_else(|| "0".to_string(), |d| size_text(Decimal::ZERO, d.size_decimals));
        let (kind, begin, nonce, changed) = match mem.as_ref() {
            None => ("subscribed/order_book", 0, now_ms.saturating_mul(1_000), next.clone()),
            Some((last, nonce)) => {
                let changed = [diff(&last[0], &next[0], &zero), diff(&last[1], &next[1], &zero)];
                if changed.iter().all(BTreeMap::is_empty) {
                    return Vec::new();
                }
                ("update/order_book", *nonce, nonce.saturating_add(1), changed)
            }
        };
        let side = |levels: &BTreeMap<String, String>, best_high: bool| -> Vec<Value> {
            let mut out: Vec<(Decimal, Value)> = levels
                .iter()
                .map(|(px, sz)| (px.parse().unwrap_or_default(), json!({ "price": px, "size": sz })))
                .collect();
            out.sort_by(|a, b| if best_high { b.0.cmp(&a.0) } else { a.0.cmp(&b.0) });
            out.into_iter().map(|(_, v)| v).collect()
        };
        let frame = json!({
            "channel": Sub::Book(id).pushed(),
            "last_updated_at": clocks.updated,
            "offset": nonce,
            "order_book": {
                "code": 0, "asks": side(&changed[1], false), "bids": side(&changed[0], true),
                "offset": nonce, "nonce": nonce, "last_updated_at": clocks.updated, "begin_nonce": begin,
            },
            "timestamp": clocks.sent,
            "type": kind,
        });
        *mem = Some((next, nonce));
        vec![frame.to_string()]
    }

    /// Market `id`'s `market_stats` entry: the venue's own, the plane's mark,
    /// index and current rate over it (`None` before either exists).
    fn stats_entry(&self, id: u16, now_ms: u64) -> Option<Value> {
        let detail = self.detail(id)?;
        let mut entry = self.market.stats(id).unwrap_or_else(|| json!({ "symbol": detail.symbol, "market_id": id }));
        let prices = self.market.required_prices(&detail.symbol);
        let funding = self.market.funding(&detail.symbol, now_ms);
        if prices.is_none() && self.market.stats(id).is_none() {
            return None;
        }
        if let (Some(prices), Some(fields)) = (prices, entry.as_object_mut()) {
            fields.insert("mark_price".into(), json!(price_text(prices.mark, detail.price_decimals)));
            fields.insert("index_price".into(), json!(price_text(prices.oracle, detail.price_decimals)));
            if let Some(rate) = funding {
                fields.insert("current_funding_rate".into(), json!(format!("{:.4}", (rate * Decimal::ONE_HUNDRED).round_dp(4))));
            }
        }
        Some(entry)
    }

    fn stats_frames(&self, scope: Option<u16>, mem: &mut Option<BTreeMap<u16, Value>>, now_ms: u64) -> Vec<String> {
        let ids: Vec<u16> = match scope {
            Some(id) => vec![id],
            None => self.market.listing().map(|l| l.markets.iter().map(|m| m.detail.market_id).collect()).unwrap_or_default(),
        };
        let next: BTreeMap<u16, Value> = ids.into_iter().filter_map(|id| Some((id, self.stats_entry(id, now_ms)?))).collect();
        if next.is_empty() {
            return Vec::new();
        }
        let kind = if mem.is_none() { "subscribed/market_stats" } else { "update/market_stats" };
        let changed: BTreeMap<u16, Value> = next
            .iter()
            .filter(|(id, entry)| mem.as_ref().is_none_or(|last| last.get(id) != Some(entry)))
            .map(|(id, entry)| (*id, entry.clone()))
            .collect();
        if changed.is_empty() {
            return Vec::new();
        }
        let payload = match scope {
            Some(id) => changed.get(&id).cloned().unwrap_or(Value::Null),
            None => Value::Object(changed.iter().map(|(id, e)| (id.to_string(), e.clone())).collect()),
        };
        let channel = Sub::Stats(scope).pushed();
        *mem = Some(next);
        vec![json!({ "channel": channel, "market_stats": payload, "timestamp": now_ms, "type": kind }).to_string()]
    }

    fn trade_frames(&self, id: u16, mem: &mut Option<u64>) -> Vec<String> {
        let (trades, last) = self.market.trades_after(id, mem.unwrap_or(0));
        let first = mem.is_none();
        if trades.is_empty() && !first {
            return Vec::new();
        }
        let (liquidations, trades): (Vec<Value>, Vec<Value>) = trades.into_iter().partition(|t| t["type"] == "liquidation");
        let recent = |list: Vec<Value>| -> Vec<Value> {
            if first {
                let skip = list.len().saturating_sub(RECENT);
                list.into_iter().skip(skip).collect()
            } else {
                list
            }
        };
        let kind = if first { "subscribed/trade" } else { "update/trade" };
        *mem = Some(last);
        vec![json!({
            "channel": Sub::Trades(id).pushed(),
            "liquidation_trades": recent(liquidations),
            "nonce": last,
            "trades": recent(trades),
            "type": kind,
        })
        .to_string()]
    }
}

/// The levels of `next` that are new or resized against `last`, and the
/// ones gone at size `zero`. Pure.
fn diff(last: &BTreeMap<String, String>, next: &BTreeMap<String, String>, zero: &str) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = next.iter().filter(|(px, sz)| last.get(*px) != Some(sz)).map(|(px, sz)| (px.clone(), sz.clone())).collect();
    for px in last.keys().filter(|px| !next.contains_key(*px)) {
        out.insert(px.clone(), zero.to_string());
    }
    out
}

fn price_text(px: Decimal, decimals: u8) -> String {
    format!("{:.*}", usize::from(decimals), px.round_dp(u32::from(decimals)))
}

fn size_text(sz: Decimal, decimals: u8) -> String {
    format!("{:.*}", usize::from(decimals), sz.round_dp(u32::from(decimals)))
}

impl Served for StreamServer {
    type Live = Live;

    fn greeting(&self) -> Option<String> {
        Some(json!({ "session_id": session_id(), "type": "connected" }).to_string())
    }

    fn push_every(&self) -> Duration {
        PUSH_EVERY
    }

    fn coalesce(&self) -> Duration {
        COALESCE
    }

    fn send_within(&self) -> Duration {
        SEND_WITHIN
    }

    fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.market.changes()
    }

    fn warm(&self, text: &str) -> impl Future<Output = ()> + Send {
        let symbol = serde_json::from_str::<Value>(text)
            .ok()
            .filter(|request| request["type"] == "subscribe")
            .and_then(|request| self.parse(request["channel"].as_str()?).ok())
            .and_then(|sub| self.detail(sub.market()?))
            .map(|detail| detail.symbol);
        let market = self.market.clone();
        async move {
            if let Some(symbol) = symbol {
                let _ = market.ensure_book(&symbol).await;
            }
        }
    }

    fn request(&self, text: &str, subs: &mut Vec<Live>) -> Option<String> {
        // Every client message spends from the deployment's minute
        // (`crate::enforce`); past it the venue's 30009, and nothing is done.
        if self.venue.as_ref().is_some_and(|venue| !venue.enforcer.message(crate::now_ms())) {
            return Some(error(30_009, "Too Many Websocket Messages!"));
        }
        let Ok(request) = serde_json::from_str::<Value>(text) else {
            return Some(error(30_000, "Invalid Json"));
        };
        let channel = request["channel"].as_str().unwrap_or_default();
        match request["type"].as_str() {
            Some("ping") => Some(json!({ "type": "pong" }).to_string()),
            Some("subscribe") => self.subscribe(channel, subs),
            Some("unsubscribe") => Some(self.unsubscribe(channel, subs)),
            _ => Some(error(30_000, "Invalid Json")),
        }
    }

    fn pushes(&self, live: &mut Live, now_ms: u64) -> Vec<String> {
        match (&live.sub, &mut live.mem) {
            (Sub::Book(id), Mem::Book(mem)) => self.book_frames(*id, mem, now_ms),
            (Sub::Stats(scope), Mem::Stats(mem)) => self.stats_frames(*scope, mem, now_ms),
            (Sub::Trades(id), Mem::Trades(mem)) => self.trade_frames(*id, mem),
            (Sub::Account(account), Mem::Account(sent)) => match &self.venue {
                Some(venue) => crate::account_all::frames(venue, *account, sent, now_ms),
                None => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    /// The market channels ride the market's change signal; an account's
    /// rides the session's tick.
    fn is_market(&self, live: &Live) -> bool {
        !matches!(live.sub, Sub::Account(_))
    }
}

#[cfg(test)]
#[path = "serve_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "serve_surface_tests.rs"]
mod surface_tests;
