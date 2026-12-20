//! The price plane: one venue's market values as the engine prices from them
//! — the followed (live) values, and the scenario's owned values on top.
//!
//! - **Live**: each instrument's quote (mark, oracle, published funding
//!   rate) and its funding-rate step history, each book with the instant of
//!   its last update, and the mids, by scope (see
//!   [`PricePlane::put_scoped_mids`]). A venue's live source (its `Follow`)
//!   writes these; while the plane is stalled (the staleness drill) the
//!   source drops its writes ([`PricePlane::stalled`]).
//!
//!   **A book's clock is its own.** A book is as fresh as its last update,
//!   an observation of that book (a frame of its own stream, a read of it),
//!   and nothing else renews it: not another coin's frame, not a quote, not
//!   a heartbeat, not the source saying its socket is up. A venue that
//!   pushes a book only when it changes (Lighter's `order_book`) leaves a
//!   quiet book and a dead subscription looking the same on the socket, so
//!   silence proves neither: the book ages, and it is the source's next read
//!   of that book that makes it fresh again, or nothing does and it is
//!   served as stale ([`PricePlane::book_age`]), never as current.
//! - **Owned** ([`Overrides`], persisted by the adapter): held prices with
//!   their provenance ([`crate::hold`]), funding overrides with deadlines,
//!   scripted books, and the engine's own consumed levels; plus the
//!   scenario journal.
//!
//! Every read composes the two: an owned price wins over the live quote, a
//! scripted book over the live book, consumptions are subtracted from
//! whichever book is served — so the engine never prices from a different
//! mark than the one the venue's served documents carry. Nothing here does
//! IO or reads a clock: the caller hands in `now_ms`.
use crate::book::{apply_consumptions, Book, BookAge, Consumption};
use crate::hold::{Hold, JournalEntry, Posture, Scope, JOURNAL_LEN};
use crate::{Error, Result};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use crate::moment::{LiveHold, LiveWrite};
use std::sync::{Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// One funding hour: the grid the rate history is kept over (three hours).
const FUNDING_HOUR_MS: u64 = 3_600_000;

/// The paid rates kept a coin: a week of hourly boundaries.
pub const PAID_KEPT: usize = 7 * 24;

/// An owned mark and oracle.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct PriceOverride {
    pub mark: Decimal,
    pub oracle: Decimal,
}

/// The prices the engine prices a coin from (mark and oracle, overrides
/// applied).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Prices {
    pub mark: Decimal,
    pub oracle: Decimal,
}

/// One instrument's followed quote.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quote {
    pub mark: Decimal,
    pub oracle: Decimal,
    /// The venue's published funding rate (per its funding interval).
    pub funding: Decimal,
}

/// The scenario's owned market values (persisted by the adapter).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Overrides {
    /// Owned mark + oracle per coin.
    #[serde(default)]
    pub prices: BTreeMap<String, PriceOverride>,
    /// Owned funding rate per coin.
    #[serde(default)]
    pub funding: BTreeMap<String, Decimal>,
    /// Absolute epoch-millisecond deadlines for the funding overrides. A
    /// missing entry is an override with no deadline; a present entry past
    /// `now` is inert (the rate falls back to the live one) until the next
    /// write clears it.
    #[serde(default)]
    pub funding_expires_ms: BTreeMap<String, u64>,
    /// Scripted books per coin.
    #[serde(default)]
    pub books: BTreeMap<String, Book>,
    /// The engine's consumed levels.
    #[serde(default)]
    pub consumptions: Vec<Consumption>,
    /// The provenance of each held price: its posture (served owned or as a
    /// market), its scope (every plane or the perp alone) and who asked. A
    /// price with no entry is owned and asset-wide.
    #[serde(default)]
    pub holds: BTreeMap<String, Hold>,
}

impl Overrides {
    /// Whether the scenario owns a **price input** of `coin` as served: an
    /// owned held price, a scripted book that is not a market-posture move's
    /// own, or the stalled live plane. A market-posture hold moves the same
    /// mark, oracle and book and is not counted: that is the controlled-test
    /// posture, and its scenario record is the hold itself.
    #[must_use]
    pub fn control_owns(&self, coin: &str, stalled: bool) -> bool {
        let market = self
            .holds
            .get(coin)
            .filter(|hold| hold.posture == Posture::Market);
        let price = self.prices.contains_key(coin) && market.is_none();
        let book = self.books.contains_key(coin) && !market.is_some_and(|hold| hold.book);
        price || book || stalled
    }

    /// Whether `coin`'s funding override is in force at `now_ms`.
    #[must_use]
    pub fn funding_in_force(&self, coin: &str, now_ms: u64) -> bool {
        self.funding.contains_key(coin)
            && self
                .funding_expires_ms
                .get(coin)
                .is_none_or(|deadline| *deadline > now_ms)
    }
}

/// The followed values (never persisted: a cache, and a stale file would
/// masquerade as fresh data).
#[derive(Default)]
struct Live {
    quotes: BTreeMap<String, Quote>,
    quote_at: BTreeMap<String, u64>,
    /// Each coin's rate the venue **paid** at a boundary, read back from its
    /// own history (Hyperliquid's `fundingHistory`, Lighter's `fundings`) for
    /// the boundaries a sim was down across: the exact charge, where the
    /// samples below are only the estimate in force. The newest
    /// [`PAID_KEPT`] a coin.
    paid: BTreeMap<String, BTreeMap<u64, Decimal>>,
    /// Each coin's published funding-rate **step history** — `(at_ms, rate)`
    /// ascending, the rate in force from `at_ms` until the next sample. A
    /// venue's served rate is the running estimate of the current interval's
    /// charge, so the charge for a boundary is the value **in force at** it,
    /// captured as the value each write introduces. Only the changes are
    /// stored (a write repeating the rate in force adds none), over three
    /// hours plus the sample in force when they begin.
    rate_samples: BTreeMap<String, VecDeque<(u64, Decimal)>>,
    books: BTreeMap<String, Book>,
    /// The instant of the book's last update: its served `time` and the
    /// stamp its freshness is judged from.
    book_at: BTreeMap<String, u64>,
    /// The mids by scope (`""` = the venue's default answer), each scope
    /// replaced only by its own next write and stamped on its own clock.
    mids: BTreeMap<String, BTreeMap<String, Decimal>>,
    mids_at: BTreeMap<String, u64>,
    /// The coins whose live mark is their mid (markets with no quote of
    /// their own: Hyperliquid's spot pairs).
    mid_priced: BTreeSet<String>,
}

impl Live {
    fn note_rate_sample(&mut self, coin: &str, at_ms: u64, rate: Decimal) {
        let keep_from = at_ms.saturating_sub(3 * FUNDING_HOUR_MS);
        let samples = self.rate_samples.entry(coin.to_owned()).or_default();
        // A burst of updates inside one millisecond replaces rather than
        // duplicates (the last write to that instant is what was served).
        // A write that repeats the rate in force changes no step: no sample.
        match samples.back_mut() {
            Some(last) if last.0 == at_ms => last.1 = rate,
            Some(last) if last.1 == rate => {}
            _ => samples.push_back((at_ms, rate)),
        }
        // The sample in force at `keep_from` stays: it is older than the
        // window but holds the step the window opens on.
        while samples.get(1).is_some_and(|(at, _)| *at < keep_from) {
            samples.pop_front();
        }
    }

    /// The rate in force at `at_ms`: the last sample stamped strictly before
    /// it (a quote landing on the boundary millisecond already carries the
    /// next interval's value).
    fn rate_at(&self, coin: &str, at_ms: u64) -> Option<Decimal> {
        self.rate_samples
            .get(coin)?
            .iter()
            .rev()
            .find(|(at, _)| *at < at_ms)
            .map(|(_, rate)| *rate)
    }
}

/// One venue's price plane (see the module docs).
pub struct PricePlane {
    live: RwLock<Live>,
    overrides: RwLock<Overrides>,
    journal: RwLock<VecDeque<JournalEntry>>,
    /// The staleness drill's deadline (0 = not stalled).
    stalled_until_ms: AtomicU64,
    /// The quiet coins and their deadlines (one coin's outage:
    /// [`PricePlane::quiet`]).
    quiet: RwLock<BTreeMap<String, u64>>,
    /// The mirror moment's hold (`None`: live writes land at once, as on a
    /// real venue; [`crate::moment`]).
    held: Mutex<Option<LiveHold>>,
}

impl Default for PricePlane {
    fn default() -> Self {
        Self::new(Overrides::default(), VecDeque::new())
    }
}

impl PricePlane {
    /// The staleness window every consumer shares (readiness, the order
    /// lane): live data older than this is stale — and stale is not
    /// tradable.
    pub const MAX_STALE_MS: u64 = 30_000;

    /// A plane resuming the persisted owned values and journal.
    #[must_use]
    pub fn new(overrides: Overrides, journal: VecDeque<JournalEntry>) -> Self {
        Self {
            live: RwLock::new(Live::default()),
            overrides: RwLock::new(overrides),
            journal: RwLock::new(journal),
            stalled_until_ms: AtomicU64::new(0),
            quiet: RwLock::new(BTreeMap::new()),
            held: Mutex::new(None),
        }
    }

    // ---- the mirror moment ------------------------------------------------

    /// Hold the live writes from now on until [`Self::advance_moment`]
    /// releases them ([`crate::moment`]): set before the source's first
    /// write, so nothing newer than the moment is ever shown.
    pub fn hold_live(&self) {
        let mut held = self.held_mut();
        if held.is_none() {
            *held = Some(LiveHold::default());
        }
    }

    /// Move the mirror moment to `moment_ms` (never back) and land, in their
    /// order, the live writes observed before it, stamped `now_ms` (the
    /// instant they become visible). Returns how many landed; 0 without a
    /// hold.
    pub fn advance_moment(&self, moment_ms: u64, now_ms: u64) -> usize {
        let due = match self.held_mut().as_mut() {
            Some(hold) => hold.release(moment_ms),
            None => return 0,
        };
        let landed = due.len();
        for write in due {
            self.land(write, now_ms);
        }
        landed
    }

    /// The moment in force, and the writes waiting and dropped (`None`
    /// without a hold).
    pub fn moment(&self) -> Option<(Option<u64>, usize, u64)> {
        self.held_mut().as_ref().map(|hold| {
            let (queued, dropped) = hold.backlog();
            (hold.moment_ms(), queued, dropped)
        })
    }

    /// Queue `write` under the hold, if there is one; `Some(write)` back
    /// when it must land now.
    fn held_back(&self, write: LiveWrite, now_ms: u64) -> Option<LiveWrite> {
        match self.held_mut().as_mut() {
            Some(hold) => {
                hold.push(now_ms, write);
                None
            }
            None => Some(write),
        }
    }

    fn land(&self, write: LiveWrite, now_ms: u64) {
        match write {
            LiveWrite::Quote(coin, quote) => self.land_quote(&coin, quote, now_ms),
            LiveWrite::Book(book) => {
                self.land_book(book, now_ms);
            }
            LiveWrite::Mids(scope, mids) => self.land_mids(&scope, mids, now_ms),
            LiveWrite::Evict(coin) => self.land_evict(&coin),
        }
    }

    // ---- the staleness drill ---------------------------------------------

    /// Hold the live plane for `seconds` from `now_ms` (0 clears); returns
    /// the deadline (0 = not stalled).
    pub fn stall(&self, seconds: u64, now_ms: u64) -> u64 {
        let until = if seconds == 0 {
            0
        } else {
            now_ms.saturating_add(seconds.saturating_mul(1_000))
        };
        self.stalled_until_ms.store(until, Ordering::Relaxed);
        until
    }

    /// Whether the live plane is held at `now_ms`: the source drops its
    /// writes; the scenario's own writes are never gated.
    pub fn stalled(&self, now_ms: u64) -> bool {
        let until = self.stalled_until_ms.load(Ordering::Relaxed);
        until != 0 && now_ms < until
    }

    /// The stall's deadline while one is in force (0 = not stalled).
    pub fn stalled_until(&self, now_ms: u64) -> u64 {
        if self.stalled(now_ms) {
            self.stalled_until_ms.load(Ordering::Relaxed)
        } else {
            0
        }
    }

    // ---- one coin's outage ------------------------------------------------

    /// Quiet `coin` for `seconds` from `now_ms` (0 clears): its live quote,
    /// book and mid writes stop landing, so it is served as last observed,
    /// with that observation's own clock, and ages as a coin whose venue
    /// stopped sending it does; every other coin is untouched. The stall's
    /// one-coin form: the scenario's own writes are never gated, and a quiet
    /// coin is not served `controlOwned` (it is an outage, not a scenario
    /// price). Returns the deadline (0 = not quiet).
    pub fn quiet(&self, coin: &str, seconds: u64, now_ms: u64) -> u64 {
        let mut quiet = self.quiet.write().unwrap_or_else(PoisonError::into_inner);
        if seconds == 0 {
            quiet.remove(coin);
            return 0;
        }
        let until = now_ms.saturating_add(seconds.saturating_mul(1_000));
        quiet.insert(coin.to_string(), until);
        until
    }

    /// Whether `coin` is quiet at `now_ms`.
    pub fn is_quiet(&self, coin: &str, now_ms: u64) -> bool {
        self.quiet
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(coin)
            .is_some_and(|until| now_ms < *until)
    }

    /// The coins quiet at `now_ms`, with their deadlines.
    pub fn quiet_coins(&self, now_ms: u64) -> Vec<(String, u64)> {
        self.quiet
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(_, until)| now_ms < **until)
            .map(|(coin, until)| (coin.clone(), *until))
            .collect()
    }

    // ---- live writes (the source) -----------------------------------------

    /// One instrument's quote at `now_ms` (its funding sample with it).
    pub fn put_quote(&self, coin: &str, quote: Quote, now_ms: u64) {
        self.put_quote_seen(coin, quote, (now_ms, now_ms));
    }

    /// One instrument's quote whose fields were not all observed together (a
    /// venue's partial update: some carried now, the rest standing from
    /// earlier). The values land as given; the funding sample is stamped
    /// `rate_ms`, when the rate itself was last observed, and the quote's
    /// clock is `oldest_ms`, its stalest field's: a quote is as fresh as the
    /// field observed longest ago, so a field an update omitted is never
    /// renewed by the ones it carried. Under the mirror moment the write
    /// waits like any quote and is stamped at its release.
    pub fn put_quote_seen(&self, coin: &str, quote: Quote, (rate_ms, oldest_ms): (u64, u64)) {
        if let Some(LiveWrite::Quote(coin, quote)) = self.held_back(LiveWrite::Quote(coin.to_string(), quote), rate_ms.max(oldest_ms)) {
            self.land_quote_seen(&coin, quote, (rate_ms, oldest_ms));
        }
    }

    fn land_quote(&self, coin: &str, quote: Quote, now_ms: u64) {
        self.land_quote_seen(coin, quote, (now_ms, now_ms));
    }

    fn land_quote_seen(&self, coin: &str, quote: Quote, (rate_ms, oldest_ms): (u64, u64)) {
        if self.is_quiet(coin, rate_ms.max(oldest_ms)) {
            return;
        }
        let mut live = self.live_mut();
        live.note_rate_sample(coin, rate_ms, quote.funding);
        live.quote_at.insert(coin.to_string(), oldest_ms);
        live.quotes.insert(coin.to_string(), quote);
    }

    /// A live book at `now_ms`. While the coin serves the live base, its
    /// consumptions are re-scoped against it (records whose price the book
    /// still carries stay, the rest are pruned); a scripted book owns the
    /// coin until its hand-back and is neither refreshed nor pruned by the
    /// live feed. Returns `(owned levels the live book met, pruned)` — zero
    /// when the coin's book is scripted, or while the mirror moment holds it.
    pub fn put_book(&self, book: Book, now_ms: u64) -> (usize, usize) {
        match self.held_back(LiveWrite::Book(book), now_ms) {
            Some(LiveWrite::Book(book)) => self.land_book(book, now_ms),
            _ => (0, 0),
        }
    }

    fn land_book(&self, book: Book, now_ms: u64) -> (usize, usize) {
        if self.is_quiet(&book.coin, now_ms) {
            return (0, 0);
        }
        let pruned = if self.read_overrides().books.contains_key(&book.coin) {
            (0, 0)
        } else {
            self.prune_consumptions(&book)
        };
        let mut live = self.live_mut();
        live.book_at.insert(book.coin.clone(), now_ms);
        live.books.insert(book.coin.clone(), book);
        pruned
    }

    /// The venue's default mids at `now_ms` (the scope `""`).
    pub fn put_mids(&self, mids: BTreeMap<String, Decimal>, now_ms: u64) {
        self.put_scoped_mids("", mids, now_ms);
    }

    /// One scope's mids at `now_ms`: the whole answer of one mids read of
    /// the venue's. **A scope is replaced only by its own next write**: a
    /// venue that answers its mids per partition (Hyperliquid's `allMids`
    /// per perp dex, the default dex's pushed on the socket and each builder
    /// dex's only read) lands each answer in its own scope, so one
    /// partition's refresh never erases another's. Each scope keeps its own
    /// stamp ([`Self::scoped_mids_age_ms`]).
    pub fn put_scoped_mids(&self, scope: &str, mids: BTreeMap<String, Decimal>, now_ms: u64) {
        if let Some(LiveWrite::Mids(scope, mids)) =
            self.held_back(LiveWrite::Mids(scope.to_string(), mids), now_ms)
        {
            self.land_mids(&scope, mids, now_ms);
        }
    }

    fn land_mids(&self, scope: &str, mut mids: BTreeMap<String, Decimal>, now_ms: u64) {
        let quiet: Vec<String> = self.quiet_coins(now_ms).into_iter().map(|(coin, _)| coin).collect();
        let mut live = self.live_mut();
        // A quiet coin keeps the mid it was last observed at (or none): the
        // scope's answer lands whole for every other coin.
        for coin in &quiet {
            match live.mids.get(scope).and_then(|old| old.get(coin)).copied() {
                Some(old) => {
                    mids.insert(coin.clone(), old);
                }
                None => {
                    mids.remove(coin);
                }
            }
        }
        live.mids.insert(scope.to_string(), mids);
        live.mids_at.insert(scope.to_string(), now_ms);
    }

    /// The coins whose live mark is their mid.
    pub fn set_mid_priced(&self, coins: BTreeSet<String>) {
        self.live_mut().mid_priced = coins;
    }

    /// Drop a coin's cached live book (nobody wants it any more). Under the
    /// mirror moment it waits in order with the writes before it, stamped
    /// with the last of them.
    pub fn evict_book(&self, coin: &str) {
        let at = self.held_mut().as_ref().map_or(0, LiveHold::last_observed_ms);
        if let Some(LiveWrite::Evict(coin)) = self.held_back(LiveWrite::Evict(coin.to_string()), at) {
            self.land_evict(&coin);
        }
    }

    fn land_evict(&self, coin: &str) {
        let mut live = self.live_mut();
        live.books.remove(coin);
        live.book_at.remove(coin);
    }

    // ---- owned writes (the scenario) --------------------------------------

    /// Hold `coin`'s mark and oracle with a provenance: the live quote keeps
    /// landing underneath and is never served for the coin until
    /// [`Self::clear_price`]. Returns the journal entry to record once the
    /// owned values are persisted.
    pub fn hold_price(
        &self,
        coin: &str,
        price: PriceOverride,
        hold: Hold,
        now_ms: u64,
    ) -> JournalEntry {
        let entry = JournalEntry::hold(coin, price.mark, &hold, now_ms);
        let mut o = self.write_overrides();
        o.prices.insert(coin.to_string(), price);
        o.holds.insert(coin.to_string(), hold);
        entry
    }

    /// Hand `coin`'s price back to the live quote. The journal entry to
    /// record, when a price was held.
    pub fn clear_price(&self, coin: &str, now_ms: u64) -> Option<JournalEntry> {
        let released = {
            let mut o = self.write_overrides();
            let hold = o.holds.remove(coin);
            o.prices.remove(coin).map(|_| hold)
        };
        released.map(|hold| JournalEntry::release(coin, hold.as_ref(), now_ms))
    }

    /// Own `coin`'s funding rate, until `expires_ms` when given.
    pub fn own_funding(&self, coin: &str, rate: Decimal, expires_ms: Option<u64>) {
        let mut o = self.write_overrides();
        o.funding.insert(coin.to_string(), rate);
        match expires_ms {
            Some(deadline) => {
                o.funding_expires_ms.insert(coin.to_string(), deadline);
            }
            None => {
                o.funding_expires_ms.remove(coin);
            }
        }
    }

    /// Hand `coin`'s funding rate back.
    pub fn clear_funding(&self, coin: &str) {
        let mut o = self.write_overrides();
        o.funding.remove(coin);
        o.funding_expires_ms.remove(coin);
    }

    /// Record one consumed level: sizes at the same (coin, side, price)
    /// accumulate, exactly as a second order takes more of the same level.
    pub fn consume(&self, c: Consumption) -> Result<()> {
        let mut o = self.write_overrides();
        match o
            .consumptions
            .iter_mut()
            .find(|x| x.coin == c.coin && x.side == c.side && x.price == c.price)
        {
            Some(x) => {
                x.size = x.size.checked_add(c.size).ok_or(Error::Overflow {
                    what: "consumed level size",
                })?;
            }
            None => o.consumptions.push(c),
        }
        Ok(())
    }

    /// The engine-owned book level count.
    pub fn owned_levels(&self) -> u64 {
        self.read_overrides().consumptions.len() as u64
    }

    /// Script `book` as the coin's base: a control write
    /// (`moved_with_price` false) or the book a held price moves with it. A
    /// new scripted base re-scopes the coin's consumptions. Returns the
    /// pruned count.
    pub fn script_book(&self, book: &Book, moved_with_price: bool) -> usize {
        {
            let mut o = self.write_overrides();
            o.books.insert(book.coin.clone(), book.clone());
            if let Some(hold) = o.holds.get_mut(&book.coin) {
                hold.book = moved_with_price;
            }
        }
        self.prune_consumptions(book).1
    }

    /// Hand `coin`'s book back to the live feed; its consumed levels drop
    /// with it (they are part of what the scenario owned).
    pub fn clear_book(&self, coin: &str) {
        let mut o = self.write_overrides();
        o.books.remove(coin);
        if let Some(hold) = o.holds.get_mut(coin) {
            hold.book = false;
        }
        o.consumptions.retain(|c| c.coin != coin);
    }

    /// Drop every owned value (the live values stay — they are the venue's,
    /// not the scenario's). Returns the journal entry to record.
    pub fn clear_overrides(&self, now_ms: u64) -> JournalEntry {
        *self.write_overrides() = Overrides::default();
        JournalEntry::reset(now_ms)
    }

    /// Append one journal entry (bounded); returns the journal to persist.
    pub fn record(&self, entry: JournalEntry) -> VecDeque<JournalEntry> {
        let mut journal = self.journal.write().unwrap_or_else(PoisonError::into_inner);
        journal.push_back(entry);
        while journal.len() > JOURNAL_LEN {
            journal.pop_front();
        }
        journal.clone()
    }

    /// Prune the coin's consumptions against the base it will serve: records
    /// whose price the base carries stay, the rest are pruned; returns (owned
    /// levels the base met, pruned records).
    fn prune_consumptions(&self, book: &Book) -> (usize, usize) {
        let mut o = self.write_overrides();
        let before = o.consumptions.len();
        let mut met = 0usize;
        o.consumptions.retain(|c| {
            if c.coin != book.coin {
                return true;
            }
            // Only 0 and 1 are sides. A persisted record outside them is
            // corrupt: it cannot match a level, so it is pruned (fail closed).
            let Some(levels) = book.levels.get(usize::from(c.side)) else {
                return false;
            };
            let live = levels.iter().any(|l| l.px == c.price);
            if live {
                met += 1;
            }
            live
        });
        (met, before - o.consumptions.len())
    }

    // ---- composed reads ---------------------------------------------------

    /// The owned values (a snapshot: the adapter persists and serves from
    /// it).
    pub fn overrides(&self) -> Overrides {
        self.read_overrides().clone()
    }

    /// The scenario journal, oldest first.
    pub fn journal(&self) -> Vec<JournalEntry> {
        self.journal
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    /// The coin's mark: the owned price wins, else the live quote.
    pub fn mark(&self, coin: &str) -> Option<Decimal> {
        if let Some(p) = self.read_overrides().prices.get(coin) {
            return Some(p.mark);
        }
        self.live_mark(coin)
    }

    /// The coin's **live** mark, whatever a scenario holds: its quote's, or
    /// its mid for a mid-priced market (from the default scope, the one
    /// [`Self::mids_age_ms`] dates).
    pub fn live_mark(&self, coin: &str) -> Option<Decimal> {
        let live = self.live();
        if let Some(quote) = live.quotes.get(coin) {
            return Some(quote.mark);
        }
        if live.mid_priced.contains(coin) {
            live.mids.get("").and_then(|mids| mids.get(coin)).copied()
        } else {
            None
        }
    }

    /// The coin's mark, or `fallback` when none has landed.
    pub fn mark_or(&self, coin: &str, fallback: Decimal) -> Decimal {
        self.mark(coin).unwrap_or(fallback)
    }

    /// The coin's oracle (funding and liquidations price from it).
    pub fn oracle(&self, coin: &str) -> Option<Decimal> {
        if let Some(p) = self.read_overrides().prices.get(coin) {
            return Some(p.oracle);
        }
        self.live_oracle(coin)
    }

    /// The coin's **live** oracle, whatever a scenario holds.
    pub fn live_oracle(&self, coin: &str) -> Option<Decimal> {
        self.live().quotes.get(coin).map(|q| q.oracle)
    }

    /// The prices the engine prices a coin from. A coin with no live quote
    /// and no override is a fault at the read that needs it, never a zero (a
    /// zero mark would liquidate every position).
    pub fn required_prices(&self, coin: &str) -> Option<Prices> {
        Some(Prices {
            mark: self.mark(coin)?,
            oracle: self.oracle(coin)?,
        })
    }

    /// The coin's published funding rate: an override in force wins, else
    /// the live quote's.
    pub fn funding(&self, coin: &str, now_ms: u64) -> Option<Decimal> {
        {
            let o = self.read_overrides();
            if o.funding_in_force(coin, now_ms) {
                if let Some(rate) = o.funding.get(coin) {
                    return Some(*rate);
                }
            }
        }
        self.live().quotes.get(coin).map(|q| q.funding)
    }

    /// The coin's **live** funding rate (the venue's published one), whatever
    /// a scenario owns: what a REST backfill of the coin's mark and index keeps
    /// when the venue's REST quote carries no rate.
    pub fn live_funding(&self, coin: &str) -> Option<Decimal> {
        self.live().quotes.get(coin).map(|q| q.funding)
    }

    /// The funding rate charged at `boundary_ms`: the rate the venue paid
    /// there when its history was read back, else the live rate in force at
    /// it (`None` with neither: a boot, a gap whose history was not read).
    pub fn funding_at(&self, coin: &str, boundary_ms: u64) -> Option<Decimal> {
        let live = self.live();
        live.paid.get(coin).and_then(|paid| paid.get(&boundary_ms).copied()).or_else(|| live.rate_at(coin, boundary_ms))
    }

    /// Keep the rates the venue paid for `coin` at each boundary (read back
    /// from its own history), the newest [`PAID_KEPT`] kept.
    pub fn put_paid_rates(&self, coin: &str, rates: impl IntoIterator<Item = (u64, Decimal)>) {
        let mut live = self.live_mut();
        let paid = live.paid.entry(coin.to_owned()).or_default();
        paid.extend(rates);
        while paid.len() > PAID_KEPT {
            paid.pop_first();
        }
    }

    /// Whether `coin`'s funding rate is owned and in force at `now_ms`.
    pub fn funding_is_owned(&self, coin: &str, now_ms: u64) -> bool {
        self.read_overrides().funding_in_force(coin, now_ms)
    }

    /// The coins whose funding rate is owned and in force at `now_ms`.
    pub fn owned_funding(&self, now_ms: u64) -> Vec<String> {
        let o = self.read_overrides();
        o.funding
            .keys()
            .filter(|coin| o.funding_in_force(coin, now_ms))
            .cloned()
            .collect()
    }

    /// Whether a price input of `coin` is scenario-owned at `now_ms` (see
    /// [`Overrides::control_owns`]; a stalled plane owns every coin).
    pub fn market_is_owned(&self, coin: &str, now_ms: u64) -> bool {
        self.read_overrides()
            .control_owns(coin, self.stalled(now_ms))
    }

    /// The held oracle the harness's other planes follow for `coin`: the held
    /// price when its scope is the whole asset, `None` when nothing holds it
    /// or the hold is the perp's alone.
    pub fn asset_hold_oracle(&self, coin: &str) -> Option<Decimal> {
        let o = self.read_overrides();
        let price = o.prices.get(coin)?;
        let scope = o.holds.get(coin).map_or(Scope::Asset, |hold| hold.scope);
        (scope == Scope::Asset).then_some(price.oracle)
    }

    /// The oracle the other planes follow: an asset-wide hold's, else live.
    pub fn asset_oracle(&self, coin: &str) -> Option<Decimal> {
        self.asset_hold_oracle(coin)
            .or_else(|| self.live_oracle(coin))
    }

    /// Every held price with its provenance (a price held without one reads
    /// as an owned, asset-wide hold of unknown age).
    pub fn holds(&self) -> Vec<(String, PriceOverride, Hold)> {
        let o = self.read_overrides();
        o.prices
            .iter()
            .map(|(coin, price)| {
                let hold = o.holds.get(coin).cloned().unwrap_or(Hold {
                    since_ms: 0,
                    ..Hold::owned("", 0)
                });
                (coin.clone(), *price, hold)
            })
            .collect()
    }

    /// The scripted books that are not a held price's own.
    pub fn scripted_books(&self) -> Vec<String> {
        let o = self.read_overrides();
        o.books
            .keys()
            .filter(|coin| !o.holds.get(*coin).is_some_and(|hold| hold.book))
            .cloned()
            .collect()
    }

    /// Whether the served book has a scenario-owned base.
    pub fn scripted_book(&self, coin: &str) -> bool {
        self.read_overrides().books.contains_key(coin)
    }

    /// The number of owned values (held prices, funding overrides in force,
    /// scripted books).
    pub fn owned_count(&self, now_ms: u64) -> u64 {
        let o = self.read_overrides();
        let active_funding = o
            .funding
            .keys()
            .filter(|coin| o.funding_in_force(coin, now_ms))
            .count();
        (o.prices.len() + active_funding + o.books.len()) as u64
    }

    /// The coin's book: the scripted book wins (stamped `now_ms`: it is the
    /// scenario's present), else the live book at its last update; the
    /// consumptions are subtracted from whichever is served.
    pub fn book(&self, coin: &str, now_ms: u64) -> Option<Book> {
        let overrides = self.read_overrides();
        let base = if let Some(b) = overrides.books.get(coin) {
            let mut b = b.clone();
            b.time = now_ms;
            b
        } else {
            let live = self.live();
            let mut b = live.books.get(coin)?.clone();
            if let Some(at) = live.book_at.get(coin) {
                b.time = *at;
            }
            b
        };
        Some(apply_consumptions(base, &overrides.consumptions))
    }

    /// The served book's age: scripted, warming (no live base yet), fresh
    /// within `max_ms`, or stale with its age. The age counts from the
    /// book's own last update and from nothing else (see the module docs).
    pub fn book_age(&self, coin: &str, now_ms: u64, max_ms: u64) -> BookAge {
        if self.read_overrides().books.contains_key(coin) {
            return BookAge::Scripted;
        }
        match self.live().book_at.get(coin).copied() {
            None => BookAge::Warming,
            Some(at) => {
                let age = now_ms.saturating_sub(at);
                if age > max_ms {
                    BookAge::Stale(age)
                } else {
                    BookAge::Fresh
                }
            }
        }
    }

    /// Whether the live plane holds a book for `coin`.
    pub fn has_live_book(&self, coin: &str) -> bool {
        self.live().books.contains_key(coin)
    }

    /// The live mids of every scope in one map (no owned price applied).
    pub fn live_mids(&self) -> BTreeMap<String, Decimal> {
        let live = self.live();
        live.mids
            .values()
            .flat_map(|mids| mids.iter().map(|(coin, mid)| (coin.clone(), *mid)))
            .collect()
    }

    /// Milliseconds since the last default mids update (`None` before the
    /// first).
    pub fn mids_age_ms(&self, now_ms: u64) -> Option<u64> {
        self.scoped_mids_age_ms("", now_ms)
    }

    /// Milliseconds since `scope`'s last mids update (`None` before its
    /// first).
    pub fn scoped_mids_age_ms(&self, scope: &str, now_ms: u64) -> Option<u64> {
        self.live()
            .mids_at
            .get(scope)
            .map(|at| now_ms.saturating_sub(*at))
    }

    /// The instant of the coin's last live quote.
    pub fn last_quote_at(&self, coin: &str) -> Option<u64> {
        self.live().quote_at.get(coin).copied()
    }

    /// Milliseconds since the coin's last live quote (`None` = never seen).
    /// Whether the plane serves `markets` at `now_ms` (a venue sim's
    /// readiness; both sims judge it so). **Readiness is the plane's, a
    /// market's freshness is the market's:** one replica serves every market,
    /// so an unready pod takes them all out at once, and one quiet market (its
    /// context arrives on change; its order lane refuses its stale book) is
    /// that market's fault, not the pod's (measured 2026-11-25 on the
    /// Hyperliquid sim: 23 readiness 503s in 50 minutes with every context
    /// under 1.2 s). The plane does not serve when a market has no live quote
    /// yet (warming), when its freshest quote is older than `max_stale_ms`
    /// (the upstream or the stall drill), or when the plane is unhealthy (it is
    /// stalled or the follower's websocket is down: `follower_live`) while a
    /// market's book is not live. Pure.
    ///
    /// # Errors
    /// The reason, naming the market.
    pub fn serving(&self, markets: &[String], follower_live: bool, now_ms: u64, max_stale_ms: u64) -> Result<(), String> {
        let healthy = !self.stalled(now_ms) && follower_live;
        let mut freshest: Option<u64> = None;
        for coin in markets {
            let Some(stale) = self.stale_ms(coin, now_ms) else {
                return Err(format!("{coin}: no live context"));
            };
            freshest = Some(freshest.map_or(stale, |f| f.min(stale)));
            if !healthy && !matches!(self.book_age(coin, now_ms, max_stale_ms), BookAge::Scripted | BookAge::Fresh) {
                return Err(format!("{coin}: book not ready (the market socket is down)"));
            }
        }
        match freshest.filter(|stale| *stale > max_stale_ms) {
            Some(stale) => Err(format!("market plane stale: the freshest configured context is {stale} ms old")),
            None => Ok(()),
        }
    }

    /// The heartbeat's line of `coins`: each one's mark and the age of its
    /// live quote (`ETH=1459.4@120ms`), `scripted` for a mark only a scenario
    /// holds, `-` for none. Every venue sim's heartbeat reads its plane this
    /// way. Pure.
    pub fn marks_line<'a>(&self, coins: impl IntoIterator<Item = &'a String>, now_ms: u64) -> String {
        coins
            .into_iter()
            .map(|c| match (self.mark(c), self.stale_ms(c, now_ms)) {
                (Some(m), Some(age)) => format!("{c}={m}@{age}ms"),
                (Some(m), None) => format!("{c}={m}@scripted"),
                _ => format!("{c}=-"),
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub fn stale_ms(&self, coin: &str, now_ms: u64) -> Option<u64> {
        self.last_quote_at(coin).map(|at| now_ms.saturating_sub(at))
    }

    fn live(&self) -> RwLockReadGuard<'_, Live> {
        self.live.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn held_mut(&self) -> MutexGuard<'_, Option<LiveHold>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn live_mut(&self) -> RwLockWriteGuard<'_, Live> {
        self.live.write().unwrap_or_else(PoisonError::into_inner)
    }

    fn read_overrides(&self) -> RwLockReadGuard<'_, Overrides> {
        self.overrides
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn write_overrides(&self) -> RwLockWriteGuard<'_, Overrides> {
        self.overrides
            .write()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::book::Level;

    fn quote(mark: i64) -> Quote {
        Quote {
            mark: Decimal::from(mark),
            oracle: Decimal::from(mark),
            funding: Decimal::new(125, 7),
        }
    }

    /// An owned price wins over the live quote and hands back on release; a
    /// funding override is inert past its deadline.
    #[test]
    fn an_owned_value_wins_until_it_is_handed_back() {
        let plane = PricePlane::default();
        plane.put_quote("ETH", quote(100), 1);
        let held = PriceOverride {
            mark: Decimal::from(90),
            oracle: Decimal::from(91),
        };
        let entry = plane.hold_price("ETH", held, Hold::owned("test", 2), 2);
        assert_eq!(entry.at_ms, 2);
        assert_eq!(plane.mark("ETH"), Some(Decimal::from(90)));
        assert!(plane.market_is_owned("ETH", 3));
        assert!(plane.clear_price("ETH", 4).is_some());
        assert_eq!(plane.mark("ETH"), Some(Decimal::from(100)));
        plane.own_funding("ETH", Decimal::ONE, Some(10));
        assert_eq!(plane.funding("ETH", 9), Some(Decimal::ONE));
        assert_eq!(plane.funding("ETH", 10), Some(Decimal::new(125, 7)));
    }

    /// A scripted book is served instead of the live one, and the live feed
    /// does not prune its consumptions.
    #[test]
    fn a_scripted_book_owns_the_coin_until_handed_back() {
        let plane = PricePlane::default();
        let book = |px: i64| Book {
            coin: "ETH".into(),
            time: 0,
            levels: [
                vec![Level {
                    px: Decimal::from(px),
                    sz: Decimal::from(5),
                    n: 1,
                }],
                vec![],
            ],
            spread: None,
            clocks: None,
        };
        plane.script_book(&book(99), false);
        plane
            .consume(Consumption {
                coin: "ETH".into(),
                side: 0,
                price: Decimal::from(99),
                size: Decimal::ONE,
            })
            .unwrap();
        assert_eq!(
            plane.put_book(book(50), 1),
            (0, 0),
            "the scripted base is not pruned"
        );
        let served = plane.book("ETH", 7).unwrap();
        assert_eq!(served.time, 7);
        assert_eq!(served.levels[0][0].sz, Decimal::from(4));
        assert_eq!(plane.book_age("ETH", 7, 1), BookAge::Scripted);
        plane.clear_book("ETH");
        assert_eq!(plane.owned_levels(), 0);
        assert_eq!(
            plane.book("ETH", 7).unwrap().levels[0][0].px,
            Decimal::from(50)
        );
    }

    /// Law: the heartbeat's line names each coin's mark with its live
    /// quote's age, a scenario-held mark as `scripted`, and a coin with no
    /// mark as `-`.
    #[test]
    fn the_heartbeat_line_names_each_mark_and_its_age() {
        let plane = PricePlane::default();
        plane.put_quote("ETH", quote(100), 1_000);
        plane.hold_price("BTC", PriceOverride { mark: Decimal::from(7), oracle: Decimal::from(7) }, crate::hold::Hold::owned("test", 1), 1_000);
        let coins = ["ETH".to_string(), "BTC".to_string(), "SOL".to_string()];
        assert_eq!(plane.marks_line(coins.iter(), 1_250), "ETH=100@250ms BTC=7@scripted SOL=-");
    }

    /// Law: the plane serves its markets while each is quoted live and the
    /// freshest quote is within the window; a market never quoted, a plane
    /// gone stale, or a book not live while the follower is down is not
    /// serving, each named; a quiet book with the follower live is.
    #[test]
    fn the_plane_serves_while_quoted_and_fresh_and_names_why_not() {
        let plane = PricePlane::default();
        let eth = vec!["ETH".to_string()];
        assert_eq!(plane.serving(&eth, true, 1_000, 30_000), Err("ETH: no live context".into()));
        plane.put_quote("ETH", quote(100), 1_000);
        assert_eq!(plane.serving(&eth, true, 2_000, 30_000), Ok(()), "a quiet book, the follower live");
        assert_eq!(plane.serving(&eth, false, 2_000, 30_000), Err("ETH: book not ready (the market socket is down)".into()));
        let book = Book { coin: "ETH".into(), time: 1_000, levels: [vec![Level { px: Decimal::from(99), sz: Decimal::ONE, n: 1 }], vec![]], spread: None, clocks: None };
        plane.put_book(book, 1_000);
        assert_eq!(plane.serving(&eth, false, 2_000, 30_000), Ok(()), "a live book while the follower is down");
        assert!(plane.serving(&eth, true, 40_000, 30_000).unwrap_err().starts_with("market plane stale"));
    }

    /// D06. Law: a book's clock is its own. While another coin's book and
    /// quote keep landing and the mids move, a book that is not updated ages
    /// from its last update, is stale one millisecond past the window, and is
    /// served with the instant of that update; its own next update makes it
    /// fresh again.
    #[test]
    fn a_books_clock_is_renewed_by_its_own_update_only() {
        let plane = PricePlane::default();
        let book = |coin: &str| Book { coin: coin.into(), time: 0, levels: [vec![Level { px: Decimal::from(99), sz: Decimal::ONE, n: 1 }], vec![]], spread: None, clocks: None };
        plane.put_book(book("BTC"), 1_000);
        plane.put_book(book("ETH"), 1_000);
        let window = PricePlane::MAX_STALE_MS;
        for at in (2_000..=1_000 + window + 1).step_by(1_000) {
            plane.put_book(book("ETH"), at);
            plane.put_quote("BTC", quote(100), at);
            plane.put_mids(BTreeMap::from([("BTC".to_string(), Decimal::from(100))]), at);
        }
        assert_eq!(plane.book_age("BTC", 1_000 + window, window), BookAge::Fresh, "at the window, still fresh");
        assert_eq!(plane.book_age("BTC", 1_001 + window, window), BookAge::Stale(window + 1), "its own clock, whatever flowed beside it");
        assert_eq!(plane.book_age("ETH", 1_001 + window, window), BookAge::Fresh);
        assert_eq!(plane.book("BTC", 1_001 + window).unwrap().time, 1_000, "served with its last update's instant, never now");
        plane.put_book(book("BTC"), 1_001 + window);
        assert_eq!(plane.book_age("BTC", 1_001 + window, window), BookAge::Fresh, "its own update renews it");
    }

    /// Law (D2b, the true outage): while a coin is quiet its venue answers
    /// nothing new for it - its live quote, book and mid stay as last
    /// observed, served with that observation's clock, so it ages past the
    /// staleness window - while every other coin keeps landing; the quiet is
    /// not a scenario price (not `controlOwned`), and it ends at its deadline
    /// or when cleared, after which the coin's next writes land again.
    #[test]
    fn a_quiet_coin_answers_nothing_new_and_others_are_untouched() {
        let plane = PricePlane::default();
        let book = |coin: &str, px: i64| Book { coin: coin.into(), time: 0, levels: [vec![Level { px: Decimal::from(px), sz: Decimal::ONE, n: 1 }], vec![]], spread: None, clocks: None };
        let mids = |eth: i64, btc: i64| BTreeMap::from([("ETH".to_string(), Decimal::from(eth)), ("BTC".to_string(), Decimal::from(btc))]);
        for coin in ["ETH", "BTC"] {
            plane.put_quote(coin, quote(100), 1_000);
            plane.put_book(book(coin, 99), 1_000);
        }
        plane.put_mids(mids(100, 100), 1_000);
        assert_eq!(plane.quiet("ETH", 60, 1_000), 61_000);
        assert!(plane.is_quiet("ETH", 1_000) && !plane.is_quiet("BTC", 1_000));
        assert_eq!(plane.quiet_coins(2_000), vec![("ETH".to_string(), 61_000)]);
        let window = PricePlane::MAX_STALE_MS;
        for at in (2_000..=2_000 + window).step_by(1_000) {
            for coin in ["ETH", "BTC"] {
                plane.put_quote(coin, quote(200), at);
                plane.put_book(book(coin, 199), at);
            }
            plane.put_mids(mids(200, 200), at);
        }
        let now = 2_000 + window;
        assert_eq!(plane.mark("ETH"), Some(Decimal::from(100)), "the quiet coin's mark is its last observed");
        assert_eq!(plane.last_quote_at("ETH"), Some(1_000), "its quote keeps its own clock");
        assert!(plane.stale_ms("ETH", now).unwrap() > window, "and ages past the window");
        assert_eq!(plane.book("ETH", now).unwrap().time, 1_000, "its book is served with its last observation");
        assert_eq!(plane.book("ETH", now).unwrap().levels[0][0].px, Decimal::from(99));
        assert_eq!(plane.book_age("ETH", now, window), BookAge::Stale(now - 1_000));
        assert_eq!(plane.live_mids().get("ETH"), Some(&Decimal::from(100)), "its mid is its last observed");
        assert!(!plane.market_is_owned("ETH", now), "an outage, not a scenario price");
        assert_eq!(plane.mark("BTC"), Some(Decimal::from(200)), "another coin is untouched");
        assert_eq!(plane.last_quote_at("BTC"), Some(now));
        assert_eq!(plane.book_age("BTC", now, window), BookAge::Fresh);
        assert_eq!(plane.live_mids().get("BTC"), Some(&Decimal::from(200)));
        assert_eq!(plane.quiet("ETH", 0, now), 0, "cleared");
        plane.put_quote("ETH", quote(300), now + 1);
        assert_eq!(plane.mark("ETH"), Some(Decimal::from(300)), "the next write lands again");
        plane.quiet("BTC", 1, now);
        assert!(!plane.is_quiet("BTC", now + 1_000), "a quiet ends at its deadline");
        plane.put_book(book("BTC", 5), now + 1_000);
        assert_eq!(plane.book("BTC", now + 1_000).unwrap().levels[0][0].px, Decimal::from(5));
        assert!(plane.quiet_coins(now + 1_000).is_empty());
    }

    /// Law: a mids scope is replaced only by its own next write and dated on
    /// its own clock, held or not: the default scope's refresh keeps a
    /// builder scope's mids, and within one held second a scope's newer
    /// write replaces only its own older one.
    #[test]
    fn a_mids_scope_is_replaced_only_by_its_own_write() {
        let mid = |coin: &str, mid: i64| (coin.to_string(), Decimal::from(mid));
        let mids = |coin: &str, m: i64| BTreeMap::from([mid(coin, m)]);
        let plane = PricePlane::default();
        plane.put_scoped_mids("xyz", mids("xyz:TSLA", 300), 1_000);
        plane.put_mids(mids("BTC", 100), 2_000);
        plane.put_mids(mids("BTC", 101), 3_000);
        let both = BTreeMap::from([mid("BTC", 101), mid("xyz:TSLA", 300)]);
        assert_eq!(plane.live_mids(), both);
        assert_eq!(plane.mids_age_ms(5_000), Some(2_000));
        assert_eq!(plane.scoped_mids_age_ms("xyz", 5_000), Some(4_000));
        assert_eq!(plane.scoped_mids_age_ms("flx", 5_000), None);
        plane.put_scoped_mids("xyz", mids("xyz:NVDA", 50), 4_000);
        let whole = BTreeMap::from([mid("BTC", 101), mid("xyz:NVDA", 50)]);
        assert_eq!(plane.live_mids(), whole, "a scope's answer is whole");

        let held = PricePlane::default();
        held.hold_live();
        held.put_scoped_mids("xyz", mids("xyz:TSLA", 300), 7_100);
        held.put_mids(mids("BTC", 100), 7_200);
        held.put_mids(mids("BTC", 102), 7_300);
        held.advance_moment(8_000, 9_000);
        let landed = BTreeMap::from([mid("BTC", 102), mid("xyz:TSLA", 300)]);
        assert_eq!(held.live_mids(), landed);
    }

    /// Law: at a boundary the venue's paid rate (read back) wins over the
    /// sampled estimate; elsewhere the estimate in force stands.
    #[test]
    fn a_paid_rate_wins_at_its_boundary() {
        let plane = PricePlane::default();
        let hour = FUNDING_HOUR_MS;
        plane.put_quote("ETH", quote(100), hour - 10);
        assert_eq!(plane.funding_at("ETH", hour), Some(Decimal::new(125, 7)), "the estimate in force");
        plane.put_paid_rates("ETH", [(hour, Decimal::new(9, 6))]);
        assert_eq!(plane.funding_at("ETH", hour), Some(Decimal::new(9, 6)), "the venue's paid rate");
        assert_eq!(plane.funding_at("ETH", 2 * hour), Some(Decimal::new(125, 7)), "no paid rate there: the estimate");
    }

    fn samples(plane: &PricePlane, coin: &str) -> usize {
        plane.live().rate_samples.get(coin).map_or(0, VecDeque::len)
    }

    /// Law: the rate history is a step function, so a write that repeats the
    /// rate in force adds no sample, and the rate stays in force past the
    /// three-hour window of writes that never changed it.
    #[test]
    fn an_unchanged_rate_adds_no_sample() {
        let plane = PricePlane::default();
        let hour = FUNDING_HOUR_MS;
        for i in 0..10_000 {
            plane.put_quote("ETH", quote(100), hour + i * 1_500);
        }
        assert_eq!(samples(&plane, "ETH"), 1);
        let four_hours_on = plane.funding_at("ETH", 5 * hour);
        assert_eq!(four_hours_on, Some(Decimal::new(125, 7)), "still in force");
    }

    /// Law: storing change points only is lossless: at every instant of the
    /// last three hours of writes, the rate in force is the one the full
    /// write log puts in force (the last write strictly before it, a burst
    /// in one millisecond counting as its last write), and the store holds
    /// one sample per change, never one per write.
    #[test]
    fn the_rate_in_force_in_the_window_is_the_write_logs() {
        let plane = PricePlane::default();
        let hour = FUNDING_HOUR_MS;
        let mut log: Vec<(u64, Decimal)> = Vec::new();
        let mut bursts = Vec::new();
        let (mut at, mut seed) = (hour, 7_u64);
        let (mul, inc) = (6_364_136_223_846_793_005, 1_442_695_040_888_963_407);
        while at < 6 * hour {
            seed = seed.wrapping_mul(mul).wrapping_add(inc);
            // Rates from a small set, mostly repeating the last; sometimes
            // a second write inside the same millisecond.
            let fresh = Decimal::new(i64::try_from((seed >> 33) & 3).unwrap(), 6);
            let last = log.last().map_or(Decimal::ZERO, |l| l.1);
            let rate = if seed >> 60 == 0 { fresh } else { last };
            let mut written = quote(100);
            written.funding = rate;
            plane.put_quote("ETH", written, at);
            match log.last_mut() {
                Some(last) if last.0 == at => {
                    last.1 = rate;
                    bursts.push(at);
                }
                _ => log.push((at, rate)),
            }
            if (seed >> 58) & 1 == 0 {
                at += (seed >> 40) % 3_000 + 1;
            }
        }
        let last_write = log.last().unwrap().0;
        let before = |t: u64| log.partition_point(|(at, _)| *at < t);
        let in_force = |t: u64| log[..before(t)].last().map(|l| l.1);
        let from = last_write - 3 * hour;
        let a_change = |w: &[(u64, Decimal)]| w[1].0 >= from && w[0].1 != w[1].1;
        let changes = log.windows(2).filter(|w| a_change(w)).count();
        let writes = log.iter().filter(|(at, _)| *at >= from).count();
        let what = format!("{changes} changes in {writes} writes");
        assert!(changes > 20 && writes > 5 * changes, "{what}");
        let instants = log.iter().flat_map(|(at, _)| [*at, *at + 1]);
        let grid = (from..=last_write + 1).step_by(997);
        for t in instants.chain(grid).filter(|t| *t >= from) {
            assert_eq!(plane.funding_at("ETH", t), in_force(t), "in force at {t}");
        }
        // One sample per change in the window, plus the one in force as it
        // opens, plus at most one per same-millisecond burst (a burst that
        // reverts the rate leaves an equal neighbour).
        let bursts = bursts.iter().filter(|at| **at >= from).count();
        let kept = samples(&plane, "ETH");
        let what = format!("{kept} kept, {changes} changes, {bursts} bursts, {writes} writes");
        assert!(kept <= changes + 1 + bursts && kept * 5 < writes, "{what}");
    }
}
