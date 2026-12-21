//! The Lighter venue's market as the engine reads it: one price plane (the
//! followed marks, index prices and books, with the scenario's owned values
//! on top), the registry of every perp Lighter lists, and USDC as the one
//! collateral. A scenario's hold moves a market's mark, index and book
//! together, as Hyperliquid's does; an asset is the market Lighter lists
//! under the asset's symbol.
//!
//! Which books are streamed is by demand (`diorama_follow::interest`, as on
//! Hyperliquid): the unit's `markets` always, and any other listed market
//! while an order, a held position or resting order, or a read needs it. A
//! book needed before its stream delivers is read once over REST
//! ([`LighterMarket::ensure_book`]).
//!
//! The owned values and the scenario journal persist in the venue's own file
//! (the live values never do: a stale file would masquerade as fresh data).
use crate::assets::Assets;
use crate::error::Result;
use crate::follow::RestSource;
use crate::listing::{Listing, USDC, USDC_DECIMALS};
use diorama_follow::interest::{Interest, Lease};
use diorama_market::book::{Book, BookAge, Consumption};
use diorama_devnet::venue_store::PlaneFile;
use diorama_market::hold::Hold;
use diorama_market::instrument::Registry;
use diorama_market::market::{Market, SpotPair, SpotToken};
use diorama_market::plane::{PriceOverride, PricePlane};
use rust_decimal::Decimal;
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};

/// The trades kept per market for the served `trade` channel, of each kind
/// (trades, liquidations): the first frame's [`crate::serve::RECENT`] of each
/// with as many again for the batches between two flushes.
pub const TAPE: usize = 2 * crate::serve::RECENT;

/// One market's tape: the venue's trades as it sent them, numbered in the
/// order they arrived (the venue's `trade_id` is not an arrival order).
#[derive(Debug, Default)]
struct Tape {
    trades: VecDeque<(u64, serde_json::Value)>,
    next: u64,
}

const ARTIFACT: &str = "lighter market overrides";

/// The venue's market (see the module docs).
pub struct LighterMarket {
    plane: PricePlane,
    /// Shared, never copied per read: the listing carries every listed perp
    /// with its verbatim document, and a book push or a served flush reads it.
    listing: RwLock<Option<(Arc<Listing>, Registry)>>,
    /// The source's margin assets as last read, and when (ms), shared as
    /// the listing is ([`crate::assets`]).
    assets: RwLock<Option<(Arc<Assets>, u64)>>,
    /// The books always kept streamed: the unit's `markets`.
    kept: Vec<String>,
    /// Canonical names to Lighter's native symbols, from the unit's adapter
    /// rows ([`diorama_config::adapters::LighterParams::aliases`]).
    aliases: BTreeMap<String, String>,
    /// The markets someone needs now (an order, a position, a read).
    interest: Arc<Interest>,
    /// The venue's REST source, for a book needed before its stream
    /// delivers (attached by the service; a harness runs without one).
    rest: OnceLock<Arc<RestSource>>,
    /// Each market's `market_stats` entry as the venue stated it, field by
    /// field ([`Stats`]).
    stats: RwLock<BTreeMap<u16, Stats>>,
    /// Each streamed market's tape.
    tapes: Mutex<BTreeMap<u16, Tape>>,
    /// Bumped on every live write: the served stream's change signal.
    changes: tokio::sync::watch::Sender<u64>,
    /// The follower's metrics (`diorama_follow::metrics`), counted by it.
    follow: Arc<diorama_follow::metrics::FollowMetrics>,
    /// Where the owned values and the journal persist.
    file: PlaneFile,
}

/// One market's `market_stats` as the venue stated it, field by field: the
/// value each field last had, and when the venue last carried it. An update
/// may carry some fields only (the venue's partial form sends "the fields
/// that changed", its WebSocket page, read 2026-12-13; the sim subscribes
/// the complete form and holds a partial entry to the same rule): a field
/// it omits keeps its old value and its old instant, never the update's.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stats {
    /// The entry: every field the venue ever carried, at its latest value.
    pub entry: serde_json::Map<String, serde_json::Value>,
    /// When (ms, the sim's clock) the venue last carried each field.
    pub seen: BTreeMap<String, u64>,
}

impl Stats {
    /// When the venue last carried `field` (`None`: never).
    #[must_use]
    pub fn seen_at(&self, field: &str) -> Option<u64> {
        self.seen.get(field).copied()
    }
}

impl LighterMarket {
    /// The market resuming the owned values persisted at `path`, keeping the
    /// `kept` books always streamed.
    pub fn load(path: PathBuf, kept: Vec<String>) -> Result<Self> {
        Self::load_with(path, kept, BTreeMap::new())
    }

    /// The market resuming the owned values persisted at `path`, with the
    /// unit's canonical-to-native alias rows.
    pub fn load_with(path: PathBuf, kept: Vec<String>, aliases: BTreeMap<String, String>) -> Result<Self> {
        let file = PlaneFile::new(Some(path), ARTIFACT);
        Ok(Self {
            plane: file.load()?,
            file,
            ..Self::memory_with(kept, aliases)
        })
    }

    /// A market that persists nothing.
    #[must_use]
    pub fn memory(kept: Vec<String>) -> Self {
        Self::memory_with(kept, BTreeMap::new())
    }

    /// A market that persists nothing, with the unit's alias rows.
    #[must_use]
    pub fn memory_with(kept: Vec<String>, aliases: BTreeMap<String, String>) -> Self {
        Self {
            plane: PricePlane::default(),
            listing: RwLock::new(None),
            assets: RwLock::new(None),
            kept,
            aliases,
            interest: Arc::default(),
            rest: OnceLock::new(),
            stats: RwLock::new(BTreeMap::new()),
            tapes: Mutex::new(BTreeMap::new()),
            changes: tokio::sync::watch::channel(0).0,
            follow: Arc::default(),
            file: PlaneFile::new(None, ARTIFACT),
        }
    }

    /// The books always kept streamed (the unit's `markets`).
    #[must_use]
    pub fn kept(&self) -> &[String] {
        &self.kept
    }

    /// The market Lighter lists for `asset`: its own native symbol, or the
    /// native symbol of a canonical name (`XYZ100`, `GOLD`, `OAI`, ...) or
    /// builder-dex market name (`xyz:GOLD`, `io:OAI`), when listed. A scenario
    /// row names one asset by its canonical or reference market and fans the
    /// move out to every venue, so this venue resolves both spellings to the
    /// one book it holds under its own symbol through the unit's alias rows;
    /// a listed native symbol is never rewritten.
    #[must_use]
    pub fn instrument_of(&self, asset: &str) -> Option<String> {
        let listing = self.listing()?;
        if let Some(listed) = listing.by_symbol(asset) {
            return Some(listed.detail.symbol.clone());
        }
        let coin = asset.rsplit_once(':').map_or(asset, |(_, coin)| coin);
        let native = self.aliases.get(coin).map_or(coin, String::as_str);
        listing.by_symbol(native).map(|listed| listed.detail.symbol.clone())
    }

    /// The source's margin assets, read at `now` (ms).
    pub fn put_assets(&self, assets: Assets, now: u64) {
        *self.assets.write().unwrap_or_else(PoisonError::into_inner) = Some((Arc::new(assets), now));
    }

    /// The source's margin assets as last read, if any were.
    pub fn assets(&self) -> Option<Arc<Assets>> {
        self.assets.read().unwrap_or_else(PoisonError::into_inner).as_ref().map(|(assets, _)| Arc::clone(assets))
    }

    /// Whether the assets are older than [`crate::assets::ASSETS_EVERY_MS`]
    /// at `now`, or were never read: the follower's cue to read them again.
    pub fn assets_due(&self, now: u64) -> bool {
        let held = self.assets.read().unwrap_or_else(PoisonError::into_inner);
        held.as_ref().is_none_or(|(_, at)| now.saturating_sub(*at) >= crate::assets::ASSETS_EVERY_MS)
    }

    /// A new listing from the source. A listed market whose fields the
    /// engine cannot use (MKR's margin fractions) is left out of the
    /// registry, and named once when it is newly left out, not at every pass.
    pub fn put_listing(&self, listing: Listing) {
        let registry = listing.registry();
        let mut slot = self.listing.write().unwrap_or_else(PoisonError::into_inner);
        for symbol in newly_left_out(slot.as_ref().map(|(l, r)| (&**l, r)), (&listing, &registry)) {
            tracing::warn!(market = %symbol, "lighter listing: a listed market's fields are unusable; left out of the registry (not tradable here)");
        }
        *slot = Some((Arc::new(listing), registry));
    }

    /// Whether Lighter lists `symbol` (as of the last listing read).
    fn is_listed(&self, symbol: &str) -> bool {
        self.listing
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|(listing, _)| listing.by_symbol(symbol).is_some())
    }

    /// Ask for `symbol`'s book to be kept live from `now_ms` for the grace
    /// window (an order on it, a position or resting order in it, a read).
    /// `false` for a market Lighter does not list (never subscribed).
    pub fn want_book(&self, symbol: &str, now_ms: u64) -> bool {
        if !self.is_listed(symbol) {
            return false;
        }
        self.interest.touch(symbol, now_ms);
        true
    }

    /// [`Self::want_book`] for every market of a held position or resting
    /// order (the tick calls this, so a held market never idles out).
    pub fn want_books<'a>(&self, symbols: impl IntoIterator<Item = &'a str>, now_ms: u64) {
        for symbol in symbols {
            self.want_book(symbol, now_ms);
        }
    }

    /// The markets whose books are wanted at `now_ms`: the kept ones first,
    /// then the ones someone needs, most important first. A market whose
    /// grace ran out (and is not kept) has its cached book evicted: a re-wanted
    /// market starts from a fresh stream.
    pub fn wanted_markets(&self, now_ms: u64) -> Vec<String> {
        let (wanted, expired) = self.interest.sweep(now_ms);
        for symbol in expired.iter().filter(|s| !self.kept.contains(s)) {
            self.plane.evict_book(symbol);
        }
        let mut out = self.kept.clone();
        out.extend(wanted.into_iter().filter(|s| !self.kept.contains(s)));
        out
    }

    /// Hold `symbol`'s book and tape wanted for as long as the lease lives (a
    /// downstream subscription). `None` for a market Lighter does not list.
    pub fn lease(&self, symbol: &str) -> Option<Lease> {
        self.is_listed(symbol).then(|| self.interest.lease(symbol, crate::now_ms()))
    }

    /// A live write landed: the served stream's subscribers look again.
    pub fn changed(&self) {
        self.changes.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// The served stream's change signal.
    #[must_use]
    pub fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// Fold the venue's `market_stats` `entry` for market `id`, received at
    /// `now_ms`, into what is kept for it: each field the entry carries
    /// takes its value and this instant; a field it omits keeps the value
    /// and the instant it had. Returns the market's stats as they now stand.
    pub fn put_stats(&self, id: u16, entry: &serde_json::Value, now_ms: u64) -> Stats {
        let mut stats = self.stats.write().unwrap_or_else(PoisonError::into_inner);
        let kept = stats.entry(id).or_default();
        for (field, value) in entry.as_object().into_iter().flatten() {
            kept.entry.insert(field.clone(), value.clone());
            kept.seen.insert(field.clone(), now_ms);
        }
        kept.clone()
    }

    /// Market `id`'s `market_stats` entry as it stands, if the venue ever
    /// sent one.
    #[must_use]
    pub fn stats(&self, id: u16) -> Option<serde_json::Value> {
        self.stats.read().unwrap_or_else(PoisonError::into_inner).get(&id).map(|kept| serde_json::Value::Object(kept.entry.clone()))
    }

    /// Append the venue's `trades` of market `id` to its tape (one already on
    /// it, by `trade_id`, is skipped), the oldest of its kind past [`TAPE`]
    /// dropped.
    pub fn put_trades(&self, id: u16, trades: &[serde_json::Value]) {
        let mut tapes = self.tapes.lock().unwrap_or_else(PoisonError::into_inner);
        let tape = tapes.entry(id).or_default();
        for trade in trades {
            if tape.trades.iter().any(|(_, kept)| kept["trade_id"] == trade["trade_id"]) {
                continue;
            }
            tape.next = tape.next.wrapping_add(1);
            tape.trades.push_back((tape.next, trade.clone()));
            let kind = |t: &serde_json::Value| t["type"] == "liquidation";
            let same = |(_, t): &(u64, serde_json::Value)| kind(t) == kind(trade);
            if tape.trades.iter().filter(|kept| same(kept)).count() > TAPE {
                if let Some(oldest) = tape.trades.iter().position(same) {
                    tape.trades.remove(oldest);
                }
            }
        }
    }

    /// Market `id`'s trades that arrived after number `after`, in arrival
    /// order, with the newest number (`after` when none).
    #[must_use]
    pub fn trades_after(&self, id: u16, after: u64) -> (Vec<serde_json::Value>, u64) {
        let tapes = self.tapes.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(tape) = tapes.get(&id) else {
            return (Vec::new(), after);
        };
        let trades: Vec<serde_json::Value> = tape.trades.iter().filter(|(n, _)| *n > after).map(|(_, t)| t.clone()).collect();
        (trades, tape.next.max(after))
    }

    /// The follower's metrics, which the follower counts into.
    #[must_use]
    pub fn follow_metrics(&self) -> Arc<diorama_follow::metrics::FollowMetrics> {
        self.follow.clone()
    }

    /// The follower's metrics and the upstream meter's use at `now_ms`, for
    /// the venue's `/metrics` (empty before the REST source is attached).
    #[must_use]
    pub fn render_follow(&self, now_ms: u64) -> String {
        self.rest.get().map_or_else(String::new, |rest| self.follow.render("lighter", rest.meter(), now_ms))
    }

    /// Read back the rates the venue paid at the boundaries a restart missed
    /// for the markets `sim` holds (`diorama_follow::funding`), before the
    /// tick charges them. IO: one metered REST read per market held.
    pub async fn backfill_funding(&self, sim: &diorama_market::engine::Sim) {
        let (Ok(Some((from, coins))), Some(rest), Some(listing)) = (sim.funding_gap(), self.rest.get(), self.listing()) else {
            return;
        };
        let now = crate::now_ms();
        let fetch = |coin: String, from: u64| {
            let id = listing.by_symbol(&coin).map(|l| l.detail.market_id);
            async move {
                match rest.paid_rates(id?, (from, now)).await {
                    Ok(rates) => Some(rates),
                    Err(e) => {
                        tracing::warn!(market = %coin, error = %e, "lighter: the venue's funding history did not answer");
                        None
                    }
                }
            }
        };
        diorama_follow::funding::backfill_paid_rates(&self.plane, &coins, (from, now), fetch).await;
    }

    /// The REST source a book needed before its stream delivers is read from.
    pub fn attach_rest(&self, rest: Arc<RestSource>) {
        let _ = self.rest.set(rest);
    }

    /// `symbol`'s book, wanted from now on and, when its stream has not
    /// delivered it fresh, read once over REST first (the upstream meter
    /// permitting; a refused or failed read serves what the plane holds).
    /// IO: one metered REST read at most.
    pub async fn ensure_book(&self, symbol: &str) -> Option<Book> {
        let now = crate::now_ms();
        self.want_book(symbol, now);
        if matches!(self.plane.book_age(symbol, now, PricePlane::MAX_STALE_MS), BookAge::Fresh | BookAge::Scripted) {
            return self.plane.book(symbol, now);
        }
        let (Some(rest), Some(listing)) = (self.rest.get(), self.listing()) else {
            return self.plane.book(symbol, now);
        };
        if let Some(listed) = listing.by_symbol(symbol) {
            match rest.book(&listed.detail).await {
                Ok(book) if !self.plane.stalled(crate::now_ms()) => {
                    self.plane.put_book(book, crate::now_ms());
                }
                Ok(_) => {}
                Err(e) => tracing::debug!(market = %symbol, error = %e, "lighter: an on-demand book read failed; serving the plane's"),
            }
        }
        self.plane.book(symbol, crate::now_ms())
    }

    /// The listing (`None` until the source has answered).
    #[must_use]
    pub fn listing(&self) -> Option<Arc<Listing>> {
        self.listing
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|(listing, _)| Arc::clone(listing))
    }

    /// Hold `symbol` at `moved`: mark and index held, the book moved by the
    /// same ratio and owned with the hold's posture.
    pub fn hold_moved(&self, symbol: &str, moved: Decimal, hold: Hold) -> Result<()> {
        let now = crate::now_ms();
        let mark = self.plane.mark(symbol);
        let price = PriceOverride {
            mark: moved,
            oracle: moved,
        };
        let entry = self.plane.hold_price(symbol, price, hold, now);
        if let (Some(mark), Some(book)) = (mark, self.plane.book(symbol, now)) {
            self.plane.script_book(&shifted(book, moved / mark, now), true);
        }
        self.plane.record(entry);
        self.persist()
    }

    /// Hand `symbol`'s price and book back to the source.
    pub fn release(&self, symbol: &str) -> Result<()> {
        if let Some(entry) = self.plane.clear_price(symbol, crate::now_ms()) {
            self.plane.record(entry);
        }
        self.plane.clear_book(symbol);
        self.persist()
    }

    /// Write the owned values and the journal.
    fn persist(&self) -> Result<()> {
        Ok(self.file.persist(&self.plane)?)
    }
}

/// The markets `next` lists but leaves out of its registry that `previous`
/// did not already leave out. Pure.
fn newly_left_out(previous: Option<(&Listing, &Registry)>, (listing, registry): (&Listing, &Registry)) -> Vec<String> {
    let left_out = |(listing, registry): (&Listing, &Registry), symbol: &str| listing.by_symbol(symbol).is_some() && registry.instrument(symbol).is_none();
    listing
        .markets
        .iter()
        .map(|m| m.detail.symbol.clone())
        .filter(|symbol| left_out((listing, registry), symbol) && !previous.is_some_and(|(l, r)| left_out((l, r), symbol)))
        .collect()
}

/// The book with every level's price scaled by `ratio`, stamped `now`.
fn shifted(mut book: Book, ratio: Decimal, now: u64) -> Book {
    for side in &mut book.levels {
        for level in side {
            level.px *= ratio;
        }
    }
    book.time = now;
    book
}

impl Market for LighterMarket {
    fn plane(&self) -> &PricePlane {
        &self.plane
    }

    fn now_ms(&self) -> u64 {
        crate::now_ms()
    }

    fn registry_of(&self, scope: &str) -> Option<Registry> {
        if !scope.is_empty() {
            return None;
        }
        self.listing
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|(_, registry)| registry.clone())
    }

    fn collateral_token_of(&self, _scope: &str) -> u32 {
        USDC
    }

    fn collateral_tokens(&self) -> Vec<(String, u32)> {
        vec![(String::new(), USDC)]
    }

    fn token_name(&self, index: u32) -> Option<String> {
        (index == USDC).then(|| "USDC".to_string())
    }

    fn wei_decimals_of(&self, index: u32) -> Option<u32> {
        (index == USDC).then_some(USDC_DECIMALS)
    }

    /// Lighter's open-interest limits are not read: no cap refuses an order.
    fn open_interest_caps_of(&self, _scope: &str) -> Option<Vec<String>> {
        Some(Vec::new())
    }

    fn delisted_coins(&self) -> Vec<String> {
        self.registry_of("")
            .map(|r| r.instruments.into_iter().filter(|i| i.delisted).map(|i| i.name).collect())
            .unwrap_or_default()
    }

    fn all_coins(&self) -> Vec<String> {
        self.listing().map(|listing| listing.markets.iter().map(|m| m.detail.symbol.clone()).collect()).unwrap_or_default()
    }

    fn spot_pair(&self, _coin: &str) -> Option<SpotPair> {
        None
    }

    fn spot_token(&self, _index: u32) -> Option<SpotToken> {
        None
    }

    fn token_of(&self, _coin: &str) -> Option<u32> {
        None
    }

    fn consume(&self, c: Consumption) -> diorama_market::Result<()> {
        self.plane.consume(c)?;
        self.persist().map_err(|e| core(&e))
    }
}

/// A venue fault as the core's.
pub(crate) fn core(fault: &crate::Error) -> diorama_market::Error {
    match fault {
        crate::Error::Market(inner) => inner.clone(),
        other => diorama_market::Error::Venue {
            reason: other.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use diorama_market::book::Level;
    use diorama_market::hold::Hold;
    use diorama_market::plane::Quote;

    /// A market quoting ETH at 100 with a book at 99 / 101.
    pub(crate) fn quoted() -> LighterMarket {
        let market = LighterMarket::memory(vec!["ETH".to_string()]);
        market.put_listing(crate::listing::tests::listing());
        let now = crate::now_ms();
        let px = Decimal::from(100);
        market.plane().put_quote("ETH", Quote { mark: px, oracle: px, funding: Decimal::ZERO }, now);
        let level = |px: i64| Level { px: Decimal::from(px), sz: Decimal::ONE, n: 1 };
        let book = Book { coin: "ETH".into(), time: now, levels: [vec![level(99)], vec![level(101)]], spread: None, clocks: None };
        market.plane().put_book(book, now);
        market
    }

    /// A hold moves the mark, the index and the book by one ratio, and the
    /// hand-back gives all three back; an asset Lighter does not list is not
    /// this venue's to hold.
    #[test]
    fn a_hold_moves_the_whole_market_and_the_hand_back_releases_it() {
        let market = quoted();
        market.hold_moved("ETH", Decimal::from(80), Hold::owned("test", 1)).unwrap();
        assert_eq!(market.mark("ETH"), Some(Decimal::from(80)));
        assert_eq!(market.oracle("ETH"), Some(Decimal::from(80)));
        let book = market.book("ETH", crate::now_ms()).unwrap();
        assert_eq!(book.levels[0][0].px, "79.2".parse::<Decimal>().unwrap());
        assert!(market.plane().market_is_owned("ETH", crate::now_ms()));
        market.release("ETH").unwrap();
        assert_eq!(market.mark("ETH"), Some(Decimal::from(100)));
        assert!(!market.plane().market_is_owned("ETH", crate::now_ms()));
        assert_eq!(market.instrument_of("BTC"), None);
        assert_eq!(market.plane().journal().len(), 2, "the hold and its release are journaled");
    }

    /// Law: a book read (or an order) keeps a market no unit keeps wanted
    /// for the grace window, and after it the market's book is evicted, so a
    /// re-wanted market starts from a fresh stream; a kept market stays
    /// wanted for ever.
    #[tokio::test]
    async fn a_read_keeps_its_market_wanted_for_the_grace_only() {
        let market = LighterMarket::memory(vec!["BTC".to_string()]);
        market.put_listing(crate::listing::tests::listing());
        let now = crate::now_ms();
        assert_eq!(market.wanted_markets(now), ["BTC"], "kept, before anyone asks");
        let _ = market.ensure_book("ETH").await;
        assert_eq!(market.wanted_markets(now), ["BTC", "ETH"]);
        let level = |px: i64| Level { px: Decimal::from(px), sz: Decimal::ONE, n: 1 };
        let book = Book { coin: "ETH".into(), time: now, levels: [vec![level(99)], vec![level(101)]], spread: None, clocks: None };
        market.plane().put_book(book, now);
        let after = crate::now_ms() + diorama_follow::interest::GRACE_MS + 1;
        assert_eq!(market.wanted_markets(after), ["BTC"], "the grace ran out");
        assert!(market.plane().book("ETH", now).is_none(), "its book evicted");
    }

    /// Law: the canonical names a scenario row uses (its canonical symbol or
    /// Hyperliquid's `dex:COIN`) resolve to the one Lighter market holding
    /// that underlying, under Lighter's native symbol; a market Lighter does
    /// not list resolves to none.
    #[test]
    fn canonical_and_prefixed_names_resolve_to_lighters_native_symbols() {
        let body: serde_json::Value = serde_json::from_str(include_str!("../fixtures/mirror-order-book-details.json")).unwrap();
        let unit: toml::Value = toml::from_str(include_str!("../../../config/units/lighter/unit.toml")).unwrap();
        let mut aliases: BTreeMap<String, String> = unit["venue"]["adapter"]["aliases"]
            .as_table()
            .expect("the Lighter unit's alias rows")
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().expect("a native symbol").to_owned()))
            .collect();
        assert_eq!(aliases.len(), 7, "the seven canonical names Lighter spells differently");
        let market = LighterMarket::memory_with(Vec::new(), aliases.clone());
        market.put_listing(Listing::parse(&body).unwrap());
        let table = [
            ("US100", "US100"),
            ("XYZ100", "US100"),
            ("xyz:XYZ100", "US100"),
            ("GOLD", "XAU"),
            ("xyz:GOLD", "XAU"),
            ("XAU", "XAU"),
            ("SILVER", "XAG"),
            ("xyz:SILVER", "XAG"),
            ("CL", "WTI"),
            ("xyz:CL", "WTI"),
            ("SP500", "US500"),
            ("xyz:SP500", "US500"),
            ("SKHX", "SKHYNIXUSD"),
            ("xyz:SKHX", "SKHYNIXUSD"),
            ("io:SKHX", "SKHYNIXUSD"),
            ("OAI", "OPENAI"),
            ("io:OAI", "OPENAI"),
            ("NBIS", "NBIS"),
            ("io:NBIS", "NBIS"),
            ("EWY", "EWY"),
            ("io:EWY", "EWY"),
            ("xyz:TSLA", "TSLA"),
            ("io:AAPL", "AAPL"),
            ("xyz:SKHY", "SKHY"),
        ];
        for (asset, native) in table {
            assert_eq!(market.instrument_of(asset).as_deref(), Some(native), "{asset}");
        }
        assert_eq!(market.instrument_of("xyz:ANTH"), None, "ANTH is not listed on Lighter");
        assert_eq!(market.instrument_of("NOPE"), None);
        // A market Lighter lists under its own symbol keeps it, even if an
        // operator's alias table names that symbol as a canonical source.
        aliases.insert("XAU".into(), "US100".into());
        let shadowed = LighterMarket::memory_with(Vec::new(), aliases);
        shadowed.put_listing(Listing::parse(&body).unwrap());
        assert_eq!(shadowed.instrument_of("XAU").as_deref(), Some("XAU"), "native symbol precedence");
        assert_eq!(shadowed.instrument_of("xyz:GOLD").as_deref(), Some("XAU"), "canonical alias still resolves");
    }

    /// Law: a listed market the engine cannot use is named once, when it is
    /// newly left out, not at every listing pass.
    #[test]
    fn a_market_left_out_is_named_once() {
        let eth = crate::listing::tests::ETH;
        let mkr = eth.replace(r#""symbol":"ETH","market_id":0"#, r#""symbol":"MKR","market_id":1"#).replace(r#""min_initial_margin_fraction":200"#, r#""min_initial_margin_fraction":0"#);
        let body = format!(r#"{{"code":200,"order_book_details":[{eth},{mkr}],"spot_order_book_details":[]}}"#);
        let listing = Listing::parse(&serde_json::from_str(&body).unwrap()).unwrap();
        let registry = listing.registry();
        assert!(registry.instrument("MKR").is_none(), "unusable fractions");
        assert_eq!(newly_left_out(None, (&listing, &registry)), ["MKR"]);
        assert!(newly_left_out(Some((&listing, &registry)), (&listing, &registry)).is_empty(), "named once");
    }

    /// Law: a per-coin lookup tells warming from unknown through the shared
    /// `Market` defaults: before the listing lands there is no registry
    /// (warming); after it, an unlisted coin resolves to the venue's registry
    /// without an instrument (unknown, never warming), and only a listed coin
    /// has a registry that names it.
    #[test]
    fn a_lookup_tells_a_warming_registry_from_an_unknown_coin() {
        let market = LighterMarket::memory(vec!["ETH".to_string()]);
        assert!(market.registry_for_lookup("ETH").is_none(), "warming");
        market.put_listing(crate::listing::tests::listing());
        assert!(market.registry_for_lookup("ETH").and_then(|r| r.instrument("ETH").cloned()).is_some());
        let unknown = market.registry_for_lookup("NOPE").expect("the registry has landed");
        assert!(unknown.instrument("NOPE").is_none(), "unknown, not warming");
        assert!(market.registry_for_coin("NOPE").is_none() && market.registry_for_coin("ETH").is_some());
    }

    /// Law: reading the listing hands out the one stored listing, never a
    /// copy: a book push and a served flush read it per market, and a deep
    /// copy (every listed perp with its verbatim document) per read made the
    /// work per push O(|listing|·doc) and per flush O(|listing|²·doc).
    #[test]
    fn the_listing_is_shared_never_copied() {
        let market = LighterMarket::memory(vec!["ETH".to_string()]);
        market.put_listing(crate::listing::tests::listing());
        let (first, second) = (market.listing().unwrap(), market.listing().unwrap());
        assert!(Arc::ptr_eq(&first, &second));
    }

    /// Law: a tape keeps the newest [`TAPE`] of each kind (trades,
    /// liquidations), so a `trade` subscription's first frame has its
    /// [`crate::serve::RECENT`] of each kind however many of the other kind
    /// arrived since, and a market's tape never holds more than both.
    #[test]
    fn a_tape_keeps_the_recent_trades_of_each_kind() {
        let market = LighterMarket::memory(vec!["ETH".to_string()]);
        let trade = |id: u64, kind: &str| serde_json::json!({ "trade_id": id, "type": kind });
        let liquidations: Vec<_> = (0..60).map(|id| trade(id, "liquidation")).collect();
        market.put_trades(0, &liquidations);
        let trades: Vec<_> = (60..2_000).map(|id| trade(id, "trade")).collect();
        market.put_trades(0, &trades);
        let (kept, _) = market.trades_after(0, 0);
        let liquidations = kept.iter().filter(|t| t["type"] == "liquidation").count();
        assert_eq!((liquidations, kept.len() - liquidations), (60, TAPE));
        assert!(crate::serve::RECENT <= TAPE && kept.last().unwrap()["trade_id"] == 1_999);
    }
}
