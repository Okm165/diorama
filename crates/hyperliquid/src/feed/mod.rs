//! The market plane: a live cache of the venue's market data with scenario
//! overrides on top.
//!
//! Two layers, one owner each:
//!
//! - [`MarketFeed`] holds the *cache* — the latest `meta`/`metaAndAssetCtxs`/
//!   `l2Book`/`allMids` snapshots from the REST poller and the WS client —
//!   with per-coin update stamps (the staleness metrics);
//! - [`Overrides`] holds the scenario's owned values (`crash` prices,
//!   `set_funding`, `set_book`) *and* the order lane's level consumptions
//!   ([`Consumption`] — the COW analogue: a devnet order owns the
//!   sizes it took, per level, and the served book shows the remainder while
//!   the live feed keeps refreshing every other level), persisted to
//!   `feed.json` so a sim restart mid-scenario does not lose either.
//!
//! Every read goes through the composed view ([`MarketFeed::mark`] and
//! friends): a crash owns both mark and oracle, and `metaAndAssetCtxs` serves
//! the same owned numbers the account plane computes with — the consumer must never
//! read a different mark than the sim used for margin.
pub(crate) mod candles;
pub(crate) mod hold_move;
pub(crate) mod limits;
pub(crate) mod dex;
/// A held price's provenance (the market core's).
pub(crate) use diorama_market::hold;
#[cfg(test)]
mod hold_tests;
pub(crate) mod l2;
pub(crate) mod metrics;
pub(crate) mod relay;
pub(crate) mod rest;
pub(crate) mod series;
pub(crate) mod ws;

use crate::error::Result;
use crate::wire::{AllMids, AssetCtx, InfoRequest, L2Book, Meta, PerpDex};
use diorama_market::instrument::Registry;
use diorama_market::meter::{Class, Meter};
use dex::{dex_of_coin, DexRegistry, PerpDexInfo};
use hold::{Hold, JournalEntry};
use metrics::FeedMetrics;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use diorama_devnet::venue_store::PlaneFile;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

/// USDC's token id on the venue (spot token 0), as the transfer actions write
/// it (`USDC:0x6d1e...`).
const USDC_TOKEN_ID: &str = "0x6d1e7cde53ba9467b783cb7c530ce054";

/// USDC's `weiDecimals` (the live `spotMeta`: `{"name":"USDC","szDecimals":8,"weiDecimals":8,"index":0}`).
const USDC_WEI_DECIMALS: u32 = 8;

/// The plane's types are the market core's (the scenario's owned values,
/// the prices a coin is priced from, a consumed level, a book's age).
pub(crate) use diorama_market::book::{BookAge, Consumption};
pub(crate) use diorama_market::plane::{Overrides, PriceOverride, Prices};
use diorama_market::market::{Market, SpotPair, SpotToken};
use diorama_market::plane::{PricePlane, Quote};

/// The most market trades kept per coin. The venue's `trades` push carries only
/// new entries (no history), so the tape is a short rolling window for the
/// downstream lane and for a late subscriber that asked a moment too soon.
const MARKET_TRADE_TAPE: usize = 256;

/// One trade on the venue's public tape — the `trades` websocket channel's
/// entry, byte-for-byte the real venue's shape: `side` is the **taker** side
/// (`"B"`/`"A"`), `users` the buyer and seller, `tid` unique and increasing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MarketTrade {
    pub coin: String,
    pub side: String,
    #[serde(serialize_with = "crate::wire::decimal_nano::serialize")]
    pub px: Decimal,
    #[serde(serialize_with = "crate::wire::decimal_nano::serialize")]
    pub sz: Decimal,
    pub time: u64,
    pub hash: String,
    pub tid: u64,
    /// The buyer and the seller, in the venue's order.
    pub users: Vec<String>,
    /// The sim's own **ingestion order** (never on the wire). The venue's
    /// `tid` is *not* an ordering key — measured live 2026-11-23: consecutive
    /// pushes carry tids 455934785646454 then 15595665306250 — so a
    /// subscriber's cursor is this counter, not the trade id.
    #[serde(default, skip)]
    pub seq: u64,
}

/// The live cache (never persisted: it is a cache, and a stale file would
/// masquerade as fresh data).
#[derive(Default)]
struct Cache {
    meta: Option<Meta>,
    /// The last meta of each **non-default** perp dex (keyed by dex name),
    /// kept separately so the default dex's poll can rebuild the account
    /// view without losing the absorbed universes.
    dex_metas: BTreeMap<String, Meta>,
    /// The account-plane view over **every** perp dex the venue quotes: the
    /// served `meta` (the default dex) plus each configured HIP-3 dex's
    /// universe (see [`Meta::absorb`]). The account and margin lookups read
    /// this; the `meta` response stays the default dex verbatim.
    margin_meta: Option<Meta>,
    /// The upstream `perpDexs` list, verbatim and in the venue's order: the
    /// **only** source of the HIP-3 asset-id namespace's dex positions
    /// (`[0]` is the default dex, `null`). `None` until the poll lands: an
    /// index `a >= 100000` cannot be resolved without it.
    perp_dexs: Option<Vec<Option<PerpDex>>>,
    /// The per-dex view derived from the three above on every write: the
    /// default dex plus each `perpDexs` position whose meta has landed. Its
    /// position is what the asset-id namespace encodes, so a dex is only in
    /// it — and only resolvable — once both halves are known.
    registry: DexRegistry,
    meta_at: Option<u64>,
    spot_meta: Option<crate::wire::SpotMeta>,
    /// The public trade tape per coin (newest last), filled by the upstream
    /// `trades` stream. A cache, never persisted: a reconnect is served only
    /// new trades, exactly as the venue serves them.
    trades: BTreeMap<String, VecDeque<MarketTrade>>,
    /// The tape's ingestion counter: every appended trade takes the next
    /// value, so a downstream cursor is an arrival position and never an
    /// assumption about the venue's (non-monotonic) `tid`.
    next_trade_seq: u64,
    ctxs: BTreeMap<String, AssetCtx>,
    /// `perpsAtOpenInterestCap`'s last answer per dex (the venue's cap list).
    /// An absent dex = the market plane has not answered for it yet: the order
    /// lane refuses rather than treating an unknown cap set as "no caps".
    pub(crate) oi_caps: BTreeMap<String, Vec<String>>,
    /// Each dex's meta read as the market core's instruments (`""` = the
    /// default dex), rebuilt whenever its meta lands.
    registries: BTreeMap<String, Registry>,
}

impl Cache {
    /// Rebuild the per-dex view from the raw caches: the default dex first,
    /// then each upstream `perpDexs` position whose meta has landed. A dex
    /// with no meta, or a meta with no position, is not resolvable (its id
    /// range is the venue's to define, not a fixture's insertion order).
    fn rebuild_registry(&mut self) {
        let mut dexs = Vec::new();
        if let Some(info) = self
            .meta
            .clone()
            .and_then(|meta| PerpDexInfo::new(0, String::new(), None, meta))
        {
            dexs.push(info);
        }
        for (index, slot) in self.perp_dexs.iter().flatten().enumerate().skip(1) {
            let Some(raw) = slot else {
                continue;
            };
            let Some(meta) = self.dex_metas.get(&raw.name) else {
                continue;
            };
            if let Some(info) =
                PerpDexInfo::new(index, raw.name.clone(), Some(raw.clone()), meta.clone())
            {
                dexs.push(info);
            }
        }
        self.registry = DexRegistry::from_dexs(dexs);
    }



    /// Store one dex's meta (`""` = the default dex) and refresh the derived
    /// views it feeds.
    fn put_dex_meta(&mut self, dex: String, meta: Meta, now_ms: u64) {
        self.registries
            .insert(dex.clone(), crate::instruments::registry(&meta));
        if dex.is_empty() {
            self.meta = Some(meta);
        } else {
            self.dex_metas.insert(dex, meta);
        }
        self.meta_at = Some(self.meta_at.map_or(now_ms, |at| at.max(now_ms)));
        self.rebuild_margin_meta();
        self.rebuild_registry();
    }

    /// The account-plane view from scratch: the default dex, then each dex's
    /// universe absorbed in its cached form. Rebuilt on every write (instead
    /// of mutating in place) so the default dex's poll never momentarily
    /// erases a HIP-3 account's margin tiers — that would make every account
    /// holding a HIP-3 market unpriceable once per poll cycle.
    fn rebuild_margin_meta(&mut self) {
        let Some(core) = self.meta.clone() else {
            return;
        };
        let mut union = core;
        for meta in self.dex_metas.values() {
            union.absorb(meta.clone());
        }
        self.margin_meta = Some(union);
    }
}

pub struct MarketFeed {
    cache: RwLock<Cache>,
    /// The price plane (the market core's): the live quotes, books and mids
    /// this source writes, and the scenario's owned values over them.
    plane: PricePlane,
    /// The upstream IP's meter: the poller and the on-demand reads spend as
    /// the follower, the pass-through reads as relays ([`limits::LIMITS`]).
    pub(crate) meter: Arc<Meter>,
    /// The follower's metrics (`diorama_follow::metrics`): its websocket's
    /// health, counted by the follower, rendered with the meter's use.
    pub(crate) follow: Arc<diorama_follow::metrics::FollowMetrics>,
    pub(crate) metrics: FeedMetrics,
    /// The configured markets (books are cached for these; the staleness
    /// gauges are per-coin over this set).
    pub markets: Vec<String>,
    /// The configured **spot** pairs (`PURR/USDC`, `@1`, ...). Hyperliquid's
    /// spot plane is a market plane of its own: these get books and mids but no
    /// funding context, and their orders settle into the spot balance ledger.
    /// Empty is the perp-only mirror.
    pub spot_markets: Vec<String>,
    /// Where the held values and the journal persist (in memory only when
    /// it names no file).
    file: PlaneFile,
    /// The venue API client the on-demand book read uses (attached by the
    /// service; absent in fixtures, where [`Self::ensure_book`] only serves
    /// what is cached).
    rest: std::sync::OnceLock<rest::RestClient>,
    /// The upstream subscription relay: which coins' books and contexts the
    /// socket carries (contexts permanent, books demand-driven). See
    /// [`relay`] for the two policies and the venue's own budgets.
    pub(crate) relay: std::sync::Arc<relay::Relay>,
    /// The venue's candle streams the downstream sessions listen to
    /// ([`candles`]); the follower carries one stream a coin and interval.
    pub(crate) candles: candles::CandleHub,
    /// The candle series `candleSnapshot` reads are answered from
    /// ([`series`]); the follower carries their streams while they are read.
    pub(crate) series: series::CandleSeries,
    /// The market-content change signal a websocket session waits on: every
    /// write bumps the version, so a downstream push rides the change instead
    /// of a clock.
    changes: tokio::sync::watch::Sender<u64>,
}

impl MarketFeed {
    /// Load the persisted overrides beside the live cache.
    pub fn load(path: PathBuf, markets: Vec<String>) -> Result<Self> {
        // One file of the overrides and the journal (every venue's shape); a
        // state written in the two-file layout reads, and is rewritten whole.
        let journal = journal_path(&path);
        let file = PlaneFile::new(Some(path), PLANE).reading_legacy_journal(journal);
        Ok(Self {
            cache: RwLock::new(Cache::default()),
            plane: file.load()?,
            meter: Arc::new(Meter::new(limits::LIMITS, limits::LIMITS.rest_per_minute / 2)),
            follow: Arc::default(),
            metrics: FeedMetrics::new(&markets),
            markets,
            spot_markets: Vec::new(),
            file,
            rest: std::sync::OnceLock::new(),
            relay: std::sync::Arc::default(),
            candles: candles::CandleHub::default(),
            series: series::CandleSeries::default(),
            changes: tokio::sync::watch::channel(0).0,
        })
    }

    /// An in-memory feed (tests only: no production path builds one).
    #[cfg(test)]
    pub fn memory(markets: Vec<String>) -> Self {
        Self {
            cache: RwLock::new(Cache::default()),
            plane: PricePlane::default(),
            meter: Arc::new(Meter::new(limits::LIMITS, limits::LIMITS.rest_per_minute / 2)),
            follow: Arc::default(),
            metrics: FeedMetrics::new(&markets),
            markets,
            spot_markets: Vec::new(),
            file: PlaneFile::new(None, PLANE),
            rest: std::sync::OnceLock::new(),
            relay: std::sync::Arc::default(),
            candles: candles::CandleHub::default(),
            series: series::CandleSeries::default(),
            changes: tokio::sync::watch::channel(0).0,
        }
    }

    /// The staleness window every consumer shares (`readyz`, the order
    /// lane): live data older than this is stale — and stale is not tradable.
    pub const MAX_STALE_MS: u64 = PricePlane::MAX_STALE_MS;

    /// Signal that the market content may have changed (one version bump per
    /// write; the websocket lane coalesces the burst).
    fn notify(&self) {
        self.changes.send_modify(|version| *version += 1);
    }

    /// The change signal a websocket session waits on.
    pub(crate) fn subscribe_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// How long [`MarketFeed::ensure_book`] waits for the venue before the
    /// caller carries on without the book.
    const ENSURE_BOOK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

    /// A spot token named the way the `/exchange` transfers name it: `NAME`
    /// or `NAME:tokenId` (the venue's token string). The id, when given, must
    /// be the registry's for the name. `None` for a token the registry does
    /// not know. USDC resolves before the registry lands.
    pub(crate) fn resolve_token(&self, spec: &str) -> Option<(u32, String)> {
        let (name, id) = match spec.split_once(':') {
            Some((name, id)) => (name, Some(id)),
            None => (spec, None),
        };
        let c = self.read();
        let found = c
            .spot_meta
            .as_ref()
            .and_then(|s| s.tokens.iter().find(|t| t.name == name));
        match found {
            Some(t) => match (id, &t.token_id) {
                (Some(want), Some(have)) if !want.eq_ignore_ascii_case(have) => None,
                _ => Some((t.index, t.name.clone())),
            },
            None => (name == "USDC" && id.is_none_or(|id| id.eq_ignore_ascii_case(USDC_TOKEN_ID)))
                .then(|| (0, "USDC".to_string())),
        }
    }

    /// Whether the live plane is currently held (the staleness drill).
    pub(crate) fn stalled(&self) -> bool {
        self.plane.stalled(crate::now_ms())
    }

    /// The served book's age when it is live-sourced and older than `max_ms`:
    /// `None` for a scripted book (the scenario's present is never stale) and
    /// for a coin whose live base has not landed yet (that read is `Warming`,
    /// a different fault — absence, not staleness).
    /// Ask for `coin`'s book to be kept live (an order on it, a position or
    /// resting order in it, an `l2Book` read): the upstream socket carries its
    /// `l2Book` stream until the grace window after the last such ask has run
    /// out. `true` when some dex lists the coin; anything else is `false` (an
    /// unlisted coin is never subscribed: the venue closes the socket on one).
    #[allow(dead_code, reason = "the public ask; ensure_book uses the _at twin with its own clock")]
    pub(crate) fn want_book(&self, coin: &str) -> bool {
        self.want_book_at(coin, crate::now_ms())
    }

    fn want_book_at(&self, coin: &str, now_ms: u64) -> bool {
        // Any listed market — a perp of any dex or a configured spot pair:
        // the venue's `l2` channel is coin-name keyed on both planes.
        if !self.is_listed(coin) {
            return false;
        }
        self.relay.touch(coin, now_ms);
        true
    }

    /// [`Self::want_book`] for every coin of a held position or resting order
    /// (the tick calls this, so a coin that is held never idles out).
    pub(crate) fn want_books<'a>(&self, coins: impl IntoIterator<Item = &'a str>) {
        let now = crate::now_ms();
        for coin in coins {
            self.want_book_at(coin, now);
        }
    }

    /// Hold `coin` wanted for as long as the lease lives (a downstream
    /// websocket subscription on it). `None` for a coin no dex lists.
    #[allow(dead_code, reason = "wired when the downstream ws lane takes a lease per subscription")]
    pub(crate) fn lease_coin(&self, coin: &str) -> Option<relay::Lease> {
        self.is_listed(coin).then_some(())?;
        Some(self.relay.lease(coin, crate::now_ms()))
    }

    /// Drop an expired coin's cached book: a book nobody wants must not keep
    /// memory or gauges, and a re-wanted coin starts from a fresh stream.
    fn evict_book(&self, coin: &str) {
        self.plane.evict_book(coin);
    }

    /// The coins the poller backfills books for: every wanted coin (the ones
    /// the relay carries a stream for), most important first. A coin whose
    /// grace ran out is dropped here with its cached book.
    pub(crate) fn wanted_coins(&self, now_ms: u64) -> Vec<String> {
        let (wanted, expired) = self.relay.sweep(now_ms);
        for coin in &expired {
            self.evict_book(coin);
        }
        wanted
    }

    /// The coins whose context stream is permanent: every live (not delisted)
    /// coin of every dex. A delisted coin's mark is a settlement price that
    /// barely moves; it is refreshed by the REST sweep, or streamed while it
    /// is wanted.
    #[allow(dead_code, reason = "wired when the ws lane diffs the desired stream set")]
    pub(crate) fn permanent_ctx_coins(&self) -> Vec<String> {
        // Every coin whose registry row landed, keyed by name: a context
        // stream is coin-name keyed, so a dex's meta is enough to stream it —
        // it does not need the upstream dex list that *resolvability* needs.
        let c = self.read();
        let mut coins: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for meta in c.meta.iter().chain(c.dex_metas.values()) {
            for asset in &meta.universe {
                if !asset.is_delisted.unwrap_or(false) {
                    coins.insert(asset.name.clone());
                }
            }
        }
        coins.into_iter().collect()
    }

    /// The streams the upstream socket should carry now, and the books whose
    /// grace has run out (evicted from the cache).
    #[allow(dead_code, reason = "wired when the ws lane diffs the desired stream set")]
    pub(crate) fn desired_streams(&self, now_ms: u64) -> std::collections::BTreeSet<relay::Stream> {
        let wanted = self.wanted_coins(now_ms);
        let permanent = self.permanent_ctx_coins();
        let mut candles = self.candles.wanted();
        candles.extend(self.series.wanted(now_ms));
        candles.sort();
        candles.dedup();
        self.relay.desired(&permanent, &wanted, &candles, now_ms)
    }

    /// The venue's candle `frame` for `(coin, interval)`: handed to the
    /// sessions listening to it, and the change signal raised so they push it
    /// now.
    pub(crate) fn put_candle(&self, coin: &str, interval: &str, frame: &str) {
        self.candles.publish(coin, interval, frame);
        self.series.stream(&(coin.to_string(), interval.to_string()), frame, crate::now_ms());
        self.notify();
    }

    pub fn book_age(&self, coin: &str, now_ms: u64, max_ms: u64) -> BookAge {
        self.plane.book_age(coin, now_ms, max_ms)
    }

    /// Whether the served book has a scenario-owned base (the fills then walk
    /// the scripted depth plus the live remainder — the COW composition).
    pub fn scripted_book(&self, coin: &str) -> bool {
        self.plane.scripted_book(coin)
    }

    /// Whether a **price input** the account plane prices this coin from is
    /// scenario-owned: the mark/oracle (`crash`/`rally`), the book
    /// (`set_book`), or the whole live plane (`stall`). A `controlOwned`
    /// account is a simulation, not an observation; the operator's HF fold and
    /// the gateway's draw capacity must refuse it, and the PM advisory must not
    /// be built on it.
    ///
    /// Funding is deliberately excluded: `set_funding` moves the published
    /// rate, not the mark/oracle, so a funding-only scenario is still a real
    /// price observation. Treating it as price ownership froze the mirror's
    /// WHYPE oracle: `oracle-liveness` refuses `controlOwned` contexts, and a
    /// forgotten funding override therefore stopped every re-stamp until the
    /// proof gate expired. Funding ownership is [`Self::funding_is_owned`].
    ///
    /// A market-posture hold (`make price … MODE=market`) is not counted: it
    /// moves the same inputs and is served as a market on purpose. Every held
    /// price, in either posture, is listed by [`Self::holds`].
    pub fn market_is_owned(&self, coin: &str) -> bool {
        self.plane.market_is_owned(coin, crate::now_ms())
    }

    /// Whether the scenario sets a price input of `coin` (a held price or a
    /// scripted book), the staleness drill not counted: a stalled plane
    /// serves the live values as they stood, which are observations with a
    /// time, not the scenario's present.
    pub(crate) fn price_is_scripted(&self, coin: &str) -> bool {
        self.plane.overrides().control_owns(coin, false)
    }

    /// Whether this coin's hourly funding rate is scenario-owned and still
    /// inside its declared deadline. The price inputs are unaffected.
    pub fn funding_is_owned(&self, coin: &str) -> bool {
        self.plane.funding_is_owned(coin, crate::now_ms())
    }

    /// The instant of the coin's last **live** context update. The account
    /// plane stamps its served `time` with the oldest position coin's stamp,
    /// so a stalled feed cannot serve a fresh `time` over stale marks.
    pub fn last_ctx_at(&self, coin: &str) -> Option<u64> {
        self.plane.last_quote_at(coin)
    }


    /// Milliseconds since the last live `allMids` update, or `None` before the
    /// first one. The REST poller uses this to skip a mids read the socket has
    /// already served within the poll interval.
    pub(crate) fn mids_age_ms(&self, now_ms: u64) -> Option<u64> {
        self.plane.mids_age_ms(now_ms)
    }

    /// Attach the configured spot pairs (the service's config; fixtures stay
    /// perp-only).
    pub fn with_spot_markets(mut self, spot_markets: Vec<String>) -> Self {
        self.spot_markets = spot_markets;
        self
    }

    /// The follower's reserved share of the upstream IP's REST minute
    /// (`[venue.source] reserve_per_minute`).
    #[must_use]
    pub fn with_reserve(mut self, reserve_per_minute: u64) -> Self {
        self.meter = Arc::new(Meter::new(limits::LIMITS, reserve_per_minute));
        self
    }

    /// Every coin whose book the market plane keeps: the perp markets plus the
    /// configured spot pairs (deduplicated, order-preserving).
    pub fn book_coins(&self) -> impl Iterator<Item = &String> {
        self.markets
            .iter()
            .chain(self.spot_markets.iter().filter(|coin| !self.markets.contains(coin)))
    }

    /// The configured spot pair named `coin` (`None` = not a mirrored spot
    /// market). The order lane's pair lookup; the read plane asks
    /// [`Self::is_listed`] instead (one lock, two planes).
    #[allow(dead_code)]
    pub fn spot_pair(&self, coin: &str) -> Option<crate::wire::SpotPair> {
        self.read()
            .spot_meta
            .as_ref()?
            .universe
            .iter()
            .find(|pair| pair.name == coin)
            .cloned()
    }

    /// The pair whose **HL asset id** is `10000 + pair.index`.
    fn spot_pair_by_index(&self, index: u32) -> Option<crate::wire::SpotPair> {
        self.read()
            .spot_meta
            .as_ref()?
            .universe
            .iter()
            .find(|pair| pair.index == index)
            .cloned()
    }

    // ---- writes (the poller / WS client / control plane) ------------------

    pub(crate) fn put_meta(&self, meta: Meta, now_ms: u64) {
        if self.stalled() {
            tracing::debug!("live meta dropped: the feed is stalled (the staleness drill)");
            return;
        }
        let mut c = self.write();
        c.put_dex_meta(String::new(), meta, now_ms);
        drop(c);
        self.notify();
    }

    /// `perpDexs`: the venue's perp-dex list, kept verbatim **and in the
    /// upstream's order**. The list position is the HIP-3 asset index's dex
    /// slot (`a = 100000 + index*10000 + universe`), so reordering it (for
    /// example to the configured markets' first-seen order) would silently
    /// remap every order to another dex.
    pub(crate) fn put_perp_dexs(&self, dexs: Vec<Option<PerpDex>>) {
        if self.stalled() {
            tracing::debug!("live perpDexs dropped: the feed is stalled (the staleness drill)");
            return;
        }
        let mut c = self.write();
        c.perp_dexs = Some(dexs);
        c.rebuild_registry();
        drop(c);
        self.notify();
    }

    /// One perp dex's meta, kept and folded into the account-plane view: the
    /// fixtures' door for a second dex. The poller lands a dex's meta with its
    /// contexts through [`Self::put_dex_ctxs`].
    #[cfg(test)]
    pub(crate) fn put_dex_meta(&self, dex: String, meta: Meta, now_ms: u64) {
        if self.stalled() {
            tracing::debug!("live dex meta dropped: the feed is stalled (the staleness drill)");
            return;
        }
        self.write().put_dex_meta(dex, meta, now_ms);
    }

    /// One builder dex's contexts, aligned to its universe by index, and its
    /// fresh meta. A short `ctxs` array folds only the aligned prefix: a
    /// missing slot leaves that coin unwarmed rather than shifting its
    /// neighbour onto it.
    pub(crate) fn put_dex_ctxs(&self, dex: &str, meta: Meta, ctxs: Vec<AssetCtx>, now_ms: u64) {
        if self.stalled() {
            tracing::debug!(dex = %dex, "live dex ctxs dropped: the feed is stalled (the staleness drill)");
            return;
        }
        if ctxs.len() != meta.universe.len() {
            tracing::warn!(
                dex = %dex,
                universe = meta.universe.len(),
                ctxs = ctxs.len(),
                "dex ctxs are not aligned with the universe; folding the aligned prefix"
            );
        }
        let mut c = self.write();
        for (asset, ctx) in meta.universe.iter().zip(ctxs) {
            self.plane.put_quote(&asset.name, quote_of(&ctx), now_ms);
            c.ctxs.insert(asset.name.clone(), ctx);
        }
        c.put_dex_meta(dex.to_string(), meta, now_ms);
    }

    pub(crate) fn put_spot_meta(&self, spot: crate::wire::SpotMeta) {
        // Spot pairs have no context: their live mark is the venue's own
        // `allMids` value for the pair (`PURR/USDC`, `@N`). Only a listed
        // pair is priced so: a perp with a stale ctx must not be priced off
        // mids.
        self.plane
            .set_mid_priced(spot.universe.iter().map(|pair| pair.name.clone()).collect());
        self.write().spot_meta = Some(spot);
    }

    /// `perpsAtOpenInterestCap`: the coins at their cap (the venue's own
    /// list; the order lane refuses orders that would increase their OI).
    #[cfg(test)]
    pub(crate) fn put_oi_caps(&self, caps: Vec<String>) {
        self.put_oi_caps_of("", caps);
    }

    /// One dex's cap list (the default dex is `""`).
    pub(crate) fn put_oi_caps_of(&self, dex: &str, caps: Vec<String>) {
        if self.stalled() {
            tracing::debug!(dex = %dex, "live OI caps dropped: the feed is stalled (the staleness drill)");
            return;
        }
        self.write().oi_caps.insert(dex.to_string(), caps);
    }

    /// Whether the dex's open-interest cap list has landed (an empty list is
    /// an answer — no market is at cap — not a gap). The order lane refuses
    /// an increasing order on a dex whose caps are unknown; the poller uses
    /// this to cold-load every advertised dex's list exactly once.
    pub(crate) fn oi_caps_known(&self, dex: &str) -> bool {
        self.read().oi_caps.contains_key(dex)
    }

    /// Whether the venue's `perpDexs` has landed.
    pub(crate) fn perp_dexs_known(&self) -> bool {
        self.read().perp_dexs.is_some()
    }

    /// Whether the venue's `spotMeta` has landed.
    pub(crate) fn spot_meta_known(&self) -> bool {
        self.read().spot_meta.is_some()
    }

    /// Whether a live (not delisted) coin of `dex` (`""` = the default dex)
    /// has no context younger than `window_ms`: the socket's
    /// `activeAssetCtx` stream for it is silent, refused or not carried, so
    /// its contexts need the REST read. A dex whose meta has not landed has
    /// no gap: it is cold, which the poller reads first anyway.
    pub(crate) fn ctx_gap(&self, dex: &str, now_ms: u64, window_ms: u64) -> bool {
        let Some(meta) = self.meta_of(dex) else {
            return false;
        };
        meta.universe
            .iter()
            .filter(|asset| !asset.is_delisted.unwrap_or(false))
            .any(|asset| {
                self.stale_ms(&asset.name, now_ms)
                    .is_none_or(|age| age > window_ms)
            })
    }
    /// The builder dexes the poller follows, as `(name, configured)`: the
    /// dexes the configured markets name, then every other dex the relayed
    /// `perpDexs` advertises. Every one is followed alike (`rest::plan`);
    /// `configured` only records where the name came from.
    pub(crate) fn dex_poll_targets(&self) -> Vec<(String, bool)> {
        let mut targets: Vec<(String, bool)> = self
            .markets
            .iter()
            .filter_map(|coin| {
                let dex = dex_of_coin(coin);
                (!dex.is_empty()).then(|| (dex.to_string(), true))
            })
            .fold(Vec::new(), |mut acc, (dex, cfg)| {
                if !acc.iter().any(|(d, _)| d == &dex) {
                    acc.push((dex, cfg));
                }
                acc
            });
        for name in self.advertised_dex_names() {
            if !targets.iter().any(|(dex, _)| *dex == name) {
                targets.push((name, false));
            }
        }
        targets
    }

    /// The default dex's cached cap list. `None` until the venue has answered:
    /// an unknown cap set is refused by the order lane, never read as
    /// "nothing is capped".
    #[allow(dead_code)] // the per-dex callers read `open_interest_caps_of`
    pub fn open_interest_caps(&self) -> Option<Vec<String>> {
        self.open_interest_caps_of("")
    }

    /// One dex's cached cap list (`None` = not answered yet).
    pub(crate) fn open_interest_caps_of(&self, dex: &str) -> Option<Vec<String>> {
        self.read().oi_caps.get(dex).cloned()
    }

    /// The coin's composed context (overrides applied), looked up by name —
    /// never by matching a mark/oracle pair, which cannot tell two coins with
    /// the same price apart.
    pub(crate) fn ctx(&self, coin: &str) -> Option<AssetCtx> {
        let overrides = self.plane.overrides();
        let stalled = self.stalled();
        let now = crate::now_ms();
        let c = self.read();
        served_ctx(&c.ctxs, &overrides, stalled, now, coin)
    }

    pub(crate) fn put_ctx(&self, coin: String, ctx: AssetCtx, now_ms: u64) {
        if self.stalled() {
            tracing::debug!(coin = %coin, "live ctx dropped: the feed is stalled (the staleness drill)");
            return;
        }
        self.plane.put_quote(&coin, quote_of(&ctx), now_ms);
        self.write().ctxs.insert(coin, ctx);
        self.notify();
    }

    pub(crate) fn put_book(&self, book: L2Book, now_ms: u64) {
        if self.stalled() {
            tracing::debug!(coin = %book.coin, "live book dropped: the feed is stalled (the staleness drill)");
            return;
        }
        // A scripted book owns the coin until its hand-back: the live feed
        // neither refreshes nor prunes it (the plane scopes the prune).
        let (skipped, pruned) = self.plane.put_book(book.into(), now_ms);
        if skipped > 0 {
            self.metrics.add_owned_skips(skipped as u64);
        }
        if pruned > 0 {
            self.metrics.add_owned_pruned(pruned as u64);
            self.metrics.set_owned_levels(self.owned_levels());
        }
        self.notify();
    }

    /// Fold the upstream `trades` stream's entries into the public tape. The
    /// venue pushes only new trades (no history), so each entry is appended and
    /// the coin's tape keeps the newest [`MARKET_TRADE_TAPE`]. The stall gate
    /// drops live writes during the staleness drill, as every other live feed
    /// write does; the change signal wakes the downstream lane.
    pub(crate) fn put_market_trades(&self, trades: Vec<MarketTrade>) {
        if trades.is_empty() {
            return;
        }
        if self.stalled() {
            tracing::debug!(
                trades = trades.len(),
                "live trades dropped: the feed is stalled (the staleness drill)"
            );
            return;
        }
        let mut c = self.write();
        for mut trade in trades {
            trade.seq = c.next_trade_seq;
            c.next_trade_seq = c.next_trade_seq.saturating_add(1);
            let coin = trade.coin.clone();
            let tape = c.trades.entry(coin).or_default();
            tape.push_back(trade);
            while tape.len() > MARKET_TRADE_TAPE {
                tape.pop_front();
            }
        }
        drop(c);
        self.notify();
    }

    /// The tape's current ingestion head: a new subscriber's cursor, so its
    /// first push carries only what happened after the subscribe (the venue
    /// pushes no tape history, measured live 2026-11-23).
    pub(crate) fn trade_seq_head(&self) -> u64 {
        self.read().next_trade_seq
    }

    /// The coin's tape entries ingested after the cursor (arrival order,
    /// oldest first). The cursor is [`MarketTrade::seq`] — the venue's `tid`
    /// is not monotonic and cannot order a tape.
    pub(crate) fn market_trades_since(&self, coin: &str, after: u64) -> Vec<MarketTrade> {
        let c = self.read();
        let Some(tape) = c.trades.get(coin) else {
            return Vec::new();
        };
        tape.iter()
            .filter(|trade| trade.seq > after)
            .cloned()
            .collect()
    }


    pub fn put_mids(&self, mids: BTreeMap<String, Decimal>, now_ms: u64) {
        if self.stalled() {
            tracing::debug!("live mids dropped: the feed is stalled (the staleness drill)");
            return;
        }
        self.plane.put_mids(mids, now_ms);
        self.notify();
    }

    /// A builder dex's `allMids` answer (the venue's `{"type":"allMids",
    /// "dex":…}`), landed in the plane's scope of that dex: the default dex's
    /// push never erases it, and its next answer replaces it whole.
    pub(crate) fn put_dex_mids(&self, dex: &str, mids: BTreeMap<String, Decimal>, now_ms: u64) {
        if self.stalled() {
            tracing::debug!(dex = %dex, "live dex mids dropped: the feed is stalled (the staleness drill)");
            return;
        }
        self.plane.put_scoped_mids(dex, mids, now_ms);
        self.notify();
    }

    /// Own this coin's mark and oracle, owned and asset-wide (live updates
    /// stop mattering until [`Self::clear_price`]). The tests' shorthand; the
    /// control routes write a provenance ([`Self::hold_price`]).
    #[cfg(test)]
    pub(crate) fn own_price(&self, coin: &str, price: PriceOverride) -> Result<()> {
        self.hold_price(coin, price, Hold::owned("own_price", crate::now_ms()))
    }

    /// Hold this coin's mark and oracle with a provenance: the live feed keeps
    /// landing underneath (the cache and its stamps advance) and is never
    /// served for the coin until [`Self::clear_price`], whatever the posture.
    pub(crate) fn hold_price(&self, coin: &str, price: PriceOverride, hold: Hold) -> Result<()> {
        let entry = self.plane.hold_price(coin, price, hold, crate::now_ms());
        self.persist()?;
        self.record(entry)
    }

    pub fn clear_price(&self, coin: &str) -> Result<()> {
        let released = self.plane.clear_price(coin, crate::now_ms());
        self.persist()?;
        match released {
            Some(entry) => self.record(entry),
            None => Ok(()),
        }
    }

    /// Append one journal entry and write the plane's file.
    fn record(&self, entry: JournalEntry) -> Result<()> {
        self.plane.record(entry);
        self.persist()
    }

    pub fn own_funding(&self, coin: &str, rate: Decimal, expires_ms: Option<u64>) -> Result<()> {
        self.plane.own_funding(coin, rate, expires_ms);
        self.persist()
    }

    pub fn clear_funding(&self, coin: &str) -> Result<()> {
        self.plane.clear_funding(coin);
        self.persist()
    }

    /// Record one consumed level (the order lane's ownership write): sizes at
    /// the same (coin, side, price) accumulate, exactly as a second order
    /// would take more of the same level.
    pub(crate) fn consume(&self, c: Consumption) -> Result<()> {
        self.plane.consume(c)?;
        self.metrics.set_owned_levels(self.owned_levels());
        self.persist()
    }

    /// The devnet-owned book level count (the `venue_sim_owned_levels` gauge).
    pub fn owned_levels(&self) -> u64 {
        self.plane.owned_levels()
    }

    /// `/control/set_book`: a scripted book is a control write, served
    /// `controlOwned` whatever posture a held price on the coin has.
    pub(crate) fn own_book(&self, book: &L2Book) -> Result<()> {
        self.script_book(book, false)
    }

    /// The book a held price moves with it (shifted by the price's ratio): it
    /// carries the hold's posture.
    pub(crate) fn own_move_book(&self, book: &L2Book) -> Result<()> {
        self.script_book(book, true)
    }

    fn script_book(&self, book: &L2Book, moved_with_price: bool) -> Result<()> {
        let pruned = self
            .plane
            .script_book(&book.clone().into(), moved_with_price);
        if pruned > 0 {
            self.metrics.add_owned_pruned(pruned as u64);
        }
        self.metrics.set_owned_levels(self.owned_levels());
        self.persist()
    }

    pub fn clear_book(&self, coin: &str) -> Result<()> {
        self.plane.clear_book(coin);
        self.metrics.set_owned_levels(self.owned_levels());
        self.persist()
    }

    /// `reset`: drop every override (the live cache stays — it is the venue's,
    /// not the scenario's).
    pub fn clear_overrides(&self) -> Result<()> {
        let entry = self.plane.clear_overrides(crate::now_ms());
        self.metrics.set_owned_levels(0);
        self.persist()?;
        // The journal is the record of what was held; a reset is one more
        // entry in it, not its end.
        self.record(entry)
    }

    /// The number of scenario-owned feed values (`crash` prices + `set_funding`
    /// rates + `set_book` books) — the `venue_feed_overrides` gauge, computed
    /// from the overrides themselves so it cannot drift.
    pub fn owned_count(&self) -> u64 {
        self.plane.owned_count(crate::now_ms())
    }

    // ---- composed reads ---------------------------------------------------

    /// The coin's mark: the owned price wins, else the live context.
    pub fn mark(&self, coin: &str) -> Option<Decimal> {
        self.plane.mark(coin)
    }

    /// The coin's mark, or `fallback` when no mark has landed (the caller's
    /// standing price): the order lane's one read.
    #[cfg(test)] // the engine reads it through `Market`; the feed's own tests here
    pub fn mark_or(&self, coin: &str, fallback: Decimal) -> Decimal {
        self.plane.mark_or(coin, fallback)
    }

    /// The coin's oracle price (funding and liquidations price from it).
    #[cfg(test)] // the engine reads it through `Market`; the feed's own tests here
    pub fn oracle(&self, coin: &str) -> Option<Decimal> {
        self.plane.oracle(coin)
    }

    /// The coin's published hourly funding rate. A live, non-expired
    /// `set_funding` override wins; an expired one is inert and the live ctx
    /// answers (the override row stays until the next control write clears it).
    pub fn funding(&self, coin: &str) -> Option<Decimal> {
        self.plane.funding(coin, crate::now_ms())
    }

    /// The coin's book: the scripted book wins; a scripted book is stamped
    /// `now` at serve time (it is the scenario's present, not a snapshot).
    pub(crate) fn book(&self, coin: &str, now_ms: u64) -> Option<L2Book> {
        self.plane.book(coin, now_ms).map(L2Book::from)
    }

    // ---- books on demand --------------------------------------------------

    /// Attach the venue API client the on-demand book read uses (the service
    /// does this once at boot; a second call is ignored).
    pub(crate) fn attach_rest(&self, rest: rest::RestClient) {
        let _ = self.rest.set(rest);
    }

    /// Read back the rates the venue paid at the boundaries a restart missed
    /// for the coins `sim` holds (`diorama_follow::funding`), before the
    /// tick charges them: `fundingHistory`, each row's `time` a few ms past
    /// its hour (measured 2026-12-11: 1796983200004), its `fundingRate` the
    /// signed fraction. IO: one metered REST read per coin held.
    pub(crate) async fn backfill_funding(&self, sim: &crate::sim::Sim) {
        let (Ok(Some((from, coins))), Some(rest)) = (sim.funding_gap(), self.rest.get()) else {
            return;
        };
        let fetch = |coin: String, from: u64| async move {
            let req = InfoRequest::FundingHistory {
                _coin: coin.clone(),
                _start_time: from,
                _end_time: None,
            };
            if !self
                .meter
                .try_rest(req.weight(), Class::Follow, crate::now_ms())
            {
                tracing::warn!(coin = %coin, "hyperliquid: the funding history read skipped at the meter");
                return None;
            }
            match rest.info::<Vec<PaidFunding>>(&req).await {
                Ok(rows) => {
                    self.meter.record(limits::weight::extra("fundingHistory", rows.len()), Class::Follow, crate::now_ms());
                    Some(rows.into_iter().map(PaidFunding::at_boundary).collect())
                }
                Err(e) => {
                    tracing::warn!(coin = %coin, error = %e, "hyperliquid: the venue's funding history did not answer");
                    None
                }
            }
        };
        diorama_follow::funding::backfill_paid_rates(&self.plane, &coins, (from, crate::now_ms()), fetch).await;
    }

    /// The coin's book, fetching it from the venue once when it is not cached
    /// (or is older than the freshness window). When the read cannot be made
    /// or fails (no venue client, a spent request budget, a stalled plane, a
    /// venue that did not answer in time) the cached book is returned as it
    /// stands, stamped with its last observation: a lagging node's answer,
    /// never a refusal and never current (`api::info::l2_book`). `None` for
    /// a coin no dex lists or one with no book yet: the caller carries on as
    /// it did without the book.
    // The fork's demand-driven relay keeps a wanted coin's `l2Book`
    // stream live (an order, a held position or a downstream subscription);
    // this one-shot read is the order door's and the ws subscription's gap
    // fill until then.
    pub(crate) async fn ensure_book(&self, coin: &str) -> Option<L2Book> {
        let now = crate::now_ms();
        if !self.is_listed(coin) {
            return None;
        }
        // A read is a use: the coin stays wanted (the poller keeps its book
        // backfilled for the grace window after the last ask).
        self.want_book_at(coin, now);
        if matches!(
            self.book_age(coin, now, Self::MAX_STALE_MS),
            BookAge::Scripted | BookAge::Fresh
        ) {
            return self.book(coin, now);
        }
        let Some(rest) = self.rest.get() else {
            return self.book(coin, now);
        };
        let req = InfoRequest::L2Book {
            coin: coin.to_string(),
            n_sig_figs: None,
            mantissa: None,
        };
        if self.stalled() || !self.meter.try_rest(req.weight(), Class::Follow, now) {
            return self.book(coin, now);
        }
        match tokio::time::timeout(Self::ENSURE_BOOK_TIMEOUT, rest.info::<L2Book>(&req)).await {
            Ok(Ok(book)) if book.coin == coin => {
                let now = crate::now_ms();
                self.put_book(book, now);
                self.book(coin, now)
            }
            Ok(Ok(_)) => self.book(coin, now),
            failed => {
                self.metrics.inc_rest_errors();
                let error = match failed {
                    Ok(Err(e)) => e.to_string(),
                    _ => "timed out".to_string(),
                };
                tracing::warn!(coin, %error, "on-demand l2Book read failed");
                self.book(coin, now)
            }
        }
    }

    /// The perp universe + margin tables (the live meta; `None` until the
    /// first poll lands — a read that needs it is a 503, never a guess).
    pub(crate) fn meta(&self) -> Option<Meta> {
        self.read().meta.clone()
    }

    /// One dex's meta (`""` = the default dex). `None` = the dex is unknown
    /// or has not landed: a named refusal, never a silent fallback to the
    /// default dex's universe.
    /// One dex's instruments (`""` = the default dex): the registry the
    /// engine margins against. `None` = the dex's meta has not landed.
    pub(crate) fn registry_of(&self, dex: &str) -> Option<Registry> {
        self.read().registries.get(dex).cloned()
    }

    pub(crate) fn meta_of(&self, dex: &str) -> Option<Meta> {
        if dex.is_empty() {
            return self.meta();
        }
        self.dex_meta(dex)
    }

    /// Whether the feed lists the dex (`""` is the default dex): the names an
    /// info request or a subscription may select.
    pub(crate) fn has_dex(&self, name: &str) -> bool {
        name.is_empty() || self.dex_meta(name).is_some()
    }

    /// Whether `perpDexs` advertises this dex, whether or not its meta has
    /// landed. A **listed** dex is a dex the venue knows: an account read for it
    /// is an empty book, never the unknown-dex 500. The two predicates differ
    /// because the mirror relays the venue's full dex list while carrying marks
    /// for only the configured ones; a unified account read enumerates every
    /// advertised dex to prove it saw no unseen book, so the 500 for an unserved
    /// one refused the whole read (measured 2026-11-21: all six venue-account
    /// feeds, the HF scan's venue terms behind them, and the gateway's health).
    pub(crate) fn advertises_dex(&self, name: &str) -> bool {
        if name.is_empty() {
            return true;
        }
        self.read()
            .perp_dexs
            .as_ref()
            .is_some_and(|dexs| dexs.iter().flatten().any(|dex| dex.name == name))
    }

    /// Every dex name the relayed `perpDexs` advertises (default dex excluded:
    /// the empty string). The venue's whole dex list is tradeable surface —
    /// `perpDexs` is served from upstream verbatim, so every name here must
    /// resolve to a meta the order path can trade, not only the dexes some
    /// configured market happens to name (measured 2026-11-21: `hyna:BTC`
    /// answered the unknown-coin 500 shape while the real venue serves it an
    /// empty book).
    pub(crate) fn advertised_dex_names(&self) -> Vec<String> {
        self.read()
            .perp_dexs
            .as_ref()
            .map(|dexs| {
                dexs.iter()
                    .flatten()
                    .map(|dex| dex.name.clone())
                    .filter(|name| !name.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Every dex's meta in `perpDexs` order (what `allPerpMetas` serves),
    /// followed by any dex meta that landed without a `perpDexs` slot.
    pub(crate) fn metas(&self) -> Vec<Meta> {
        let c = self.read();
        let mut metas = Vec::with_capacity(c.dex_metas.len() + 1);
        let mut seen: Vec<String> = Vec::with_capacity(c.dex_metas.len() + 1);
        if let Some(dexs) = &c.perp_dexs {
            for slot in dexs {
                let name = slot.as_ref().map_or("", |dex| dex.name.as_str());
                if name.is_empty() {
                    if let Some(meta) = &c.meta {
                        metas.push(meta.clone());
                        seen.push(String::new());
                    }
                } else if let Some(meta) = c.dex_metas.get(name) {
                    metas.push(meta.clone());
                    seen.push(name.to_string());
                }
            }
        }
        if !seen.iter().any(String::is_empty) {
            if let Some(meta) = &c.meta {
                metas.insert(0, meta.clone());
            }
        }
        metas.extend(
            c.dex_metas
                .iter()
                .filter(|(name, _)| !seen.iter().any(|known| known == *name))
                .map(|(_, meta)| meta.clone()),
        );
        metas
    }

    /// The meta of the dex that lists `coin` (`None` = no dex lists it).
    pub(crate) fn meta_for_coin(&self, coin: &str) -> Option<Meta> {
        self.meta_of(dex_of_coin(coin))
            .filter(|meta| meta.asset(coin).is_some())
    }


    /// The collateral token a dex margins against (`0` = USDC). A dex that
    /// has not landed reads as USDC: the same reading the default dex has.
    #[allow(dead_code)] // the fee/collateral lanes adopt it with the multi-dex serving phase
    pub(crate) fn collateral_token_of(&self, dex: &str) -> u32 {
        let c = self.read();
        if dex.is_empty() {
            return c.meta.as_ref().map_or(0, |meta| meta.collateral_token);
        }
        c.dex_metas
            .get(dex)
            .map_or(0, |meta| meta.collateral_token)
    }

    /// Every dex with its coin names in universe order: the default dex
    /// first, then the other cached dexes in name order. This is the push
    /// lanes' per-tick read, so only the names are copied.
    pub(crate) fn dex_coins(&self) -> Vec<(String, Vec<String>)> {
        let c = self.read();
        let mut dexs: Vec<(String, Vec<String>)> = c
            .dex_metas
            .iter()
            .map(|(dex, meta)| {
                (
                    dex.clone(),
                    meta.universe.iter().map(|a| a.name.clone()).collect(),
                )
            })
            .collect();
        if let Some(meta) = &c.meta {
            dexs.insert(
                0,
                (
                    String::new(),
                    meta.universe.iter().map(|a| a.name.clone()).collect(),
                ),
            );
        }
        dexs
    }

    /// The name of spot token `index` (the venue's spot meta). Token 0 is
    /// `USDC` even before the registry lands; any other index needs the
    /// registry (`None` = unknown).
    pub(crate) fn token_name(&self, index: u32) -> Option<String> {
        let c = self.read();
        let named = c
            .spot_meta
            .as_ref()
            .and_then(|s| s.tokens.iter().find(|t| t.index == index))
            .map(|t| t.name.clone());
        named.or_else(|| (index == 0).then(|| "USDC".to_string()))
    }

    /// A token's `weiDecimals`: the digits its amounts carry. USDC is the
    /// venue's token 0 at eight digits whether or not a spot registry is
    /// loaded, as in [`Self::token_name`]; any other token is described by the
    /// registry or not at all.
    pub(crate) fn wei_decimals_of(&self, index: u32) -> Option<u32> {
        self.spot_token(index)
            .map(|token| u32::from(token.wei_decimals))
            .or_else(|| (index == 0).then_some(USDC_WEI_DECIMALS))
    }


    /// Whether `token` is the collateral token of some perp dex (USDC, the
    /// default dex's, always counts): a balance of it backs margin, so a
    /// transfer out of the spot wallet is bounded by the margin its positions
    /// hold.
    pub(crate) fn is_collateral_token(&self, token: u32) -> bool {
        token == 0
            || self
                .read()
                .dex_metas
                .values()
                .any(|meta| meta.collateral_token == token)
    }

    /// Every dex name with its collateral token (cheap: no universes are
    /// copied), in [`Self::dex_coins`] order.
    pub(crate) fn dex_collateral_tokens(&self) -> Vec<(String, u32)> {
        let c = self.read();
        let mut dexs = Vec::with_capacity(c.dex_metas.len() + 1);
        if let Some(meta) = &c.meta {
            dexs.push((String::new(), meta.collateral_token));
        }
        dexs.extend(
            c.dex_metas
                .iter()
                .map(|(dex, meta)| (dex.clone(), meta.collateral_token)),
        );
        dexs
    }

    /// The upstream `perpDexs` list in the venue's order (the first element
    /// is the default dex, `null`). `None` until the poll lands.
    pub(crate) fn perp_dexs(&self) -> Option<Vec<Option<PerpDex>>> {
        self.read().perp_dexs.clone()
    }

    /// Every coin the sim may hold a mark for: each dex's universe plus any
    /// coin a context has landed for (a fixture feed may have contexts and no
    /// registry).
    pub(crate) fn all_coins(&self) -> Vec<String> {
        let c = self.read();
        let mut coins: Vec<String> = c.ctxs.keys().cloned().collect();
        if let Some(meta) = &c.meta {
            coins.extend(meta.universe.iter().map(|a| a.name.clone()));
        }
        for meta in c.dex_metas.values() {
            coins.extend(meta.universe.iter().map(|a| a.name.clone()));
        }
        drop(c);
        coins.sort_unstable();
        coins.dedup();
        coins
    }

    /// Every delisted coin of every dex.
    pub(crate) fn delisted_coins(&self) -> Vec<String> {
        let c = self.read();
        let mut coins: Vec<String> = Vec::new();
        if let Some(meta) = &c.meta {
            coins.extend(
                meta.universe
                    .iter()
                    .filter(|a| a.is_delisted.unwrap_or(false))
                    .map(|a| a.name.clone()),
            );
        }
        for meta in c.dex_metas.values() {
            coins.extend(
                meta.universe
                    .iter()
                    .filter(|a| a.is_delisted.unwrap_or(false))
                    .map(|a| a.name.clone()),
            );
        }
        coins
    }

    /// The dex name at a zero-based registry index (`None` past the list):
    /// the precompiles' `perpDexIndex` mapping. The live registry is the
    /// `perpDexs` order; a fixture that only landed a dex's meta falls back to
    /// the default dex followed by the builder dexes in name order (the same
    /// order `dex_coins` serves).
    pub(crate) fn dex_name_at(&self, index: u32) -> Option<String> {
        let c = self.read();
        let index = usize::try_from(index).ok()?;
        if let Some(dex) = c.registry.dexs().get(index) {
            return Some(dex.name.clone());
        }
        if !c.registry.dexs().is_empty() {
            return None;
        }
        let mut names = vec![String::new()];
        names.extend(c.dex_metas.keys().cloned());
        names.get(index).cloned()
    }

    /// A named perp dex's position in the upstream `perpDexs` list — the
    /// index the HIP-3 asset namespace encodes. `None` = the list has not
    /// landed, or the venue does not quote that dex.
    pub(crate) fn dex_index(&self, name: &str) -> Option<usize> {
        self.read()
            .perp_dexs
            .as_ref()?
            .iter()
            .position(|dex| dex.as_ref().is_some_and(|dex| dex.name == name))
    }

    /// One named builder dex's cached `meta` (the `meta?dex=` read). `None`
    /// = the dex has not been polled: a named refusal, never the default
    /// dex's meta.
    pub(crate) fn dex_meta(&self, dex: &str) -> Option<Meta> {
        self.read().dex_metas.get(dex).cloned()
    }

    /// The asset index → coin map the order paths address (`/exchange`, the
    /// CoreWriter lane). The namespace is the venue's:
    ///
    /// - `a < 10000`: the default dex's universe, positionally (unchanged);
    /// - `10000 <= a < 100000`: the spot namespace — not modeled here, so
    ///   `None`;
    /// - `a >= 100000`: `100000 + perp_dex_index*10000 + universe_index`,
    ///   where the dex index is the **upstream `perpDexs` position** (never
    ///   the configured markets' order) and the universe is that dex's own
    ///   cached meta.
    ///
    /// `None` = an index no loaded dex carries. The account-plane
    /// `margin_meta` view is deliberately not consulted: it merges dexes for
    /// name-based margin lookups, not for index resolution.
    pub(crate) fn coin_of_asset(&self, asset: u32) -> Option<String> {
        // The spot namespace: `10000 + pair.index` (the pair's own `index`,
        // never its position in the array — measured on the live registry).
        if (10_000..100_000).contains(&asset) {
            return self.spot_pair_by_index(asset - 10_000).map(|pair| pair.name);
        }
        self.read().registry.coin_of_asset(asset)
    }

    /// The account-plane meta: the default dex plus every configured perp
    /// dex (HIP-3) the venue quotes. Maintenance tiers, max leverage and the
    /// strict-isolation flags resolve here; the `meta` response keeps the
    /// default dex (a client reading `meta` must not see another dex's
    /// universe).
    #[allow(dead_code)] // kept for the feed's own union-shape tests; the account reads per dex
    pub(crate) fn margin_meta(&self) -> Option<Meta> {
        self.read().margin_meta.clone()
    }

    /// The spot registry, as the venue publishes it and as `spotMeta` serves it
    /// (`None` until the first poll lands): every token and **every pair**.
    ///
    /// The universe was once narrowed to the deployment's `spot_markets`. That
    /// predates the order lane: an order addresses any pair of this registry
    /// (`10000 + pair.index`, [`Self::coin_of_asset`]) and `allMids`, `l2Book`
    /// and `spotMetaAndAssetCtxs` answer for every one, so a client that read
    /// the narrowed list could trade `@719` but not find it (measured
    /// 2026-11-26: 8 pairs served, 357 traded). `spot_markets` is what it is
    /// for the perps' `markets`: the pairs whose books are kept warm and whose
    /// marks gate readiness, not the list of what exists.
    pub(crate) fn spot_meta(&self) -> Option<crate::wire::SpotMeta> {
        self.read().spot_meta.clone()
    }

    /// Whether the market plane lists `coin` at all — a perp of any dex or a
    /// spot pair. The difference between "the venue has no such market"
    /// (its own 500 `null` shape) and "the book has not landed yet" (503).
    pub fn is_listed(&self, coin: &str) -> bool {
        if self.meta_for_coin(coin).is_some() {
            return true;
        }
        self.read()
            .spot_meta
            .as_ref()
            .is_some_and(|meta| meta.universe.iter().any(|pair| pair.name == coin))
    }

    /// The spot token at `index` (the pair's own token indices address these).
    pub(crate) fn spot_token(&self, index: u32) -> Option<crate::wire::SpotToken> {
        self.read()
            .spot_meta
            .as_ref()?
            .tokens
            .iter()
            .find(|token| token.index == index)
            .cloned()
    }

    /// The spot token index for a coin name (`None` = not tracked).
    pub fn token_of(&self, coin: &str) -> Option<u32> {
        self.read()
            .spot_meta
            .as_ref()?
            .tokens
            .iter()
            .find(|t| t.name == coin)
            .map(|t| t.index)
    }

    /// The spot token registry's presence: the readiness gate's third fact
    /// and the spot surface's precondition (spot deals and
    /// `spotClearinghouseState`'s token mapping refuse without it).
    pub fn spot_registry_loaded(&self) -> bool {
        self.read().spot_meta.is_some()
    }

    /// `metaAndAssetCtxs` with the overrides applied: the served contexts are
    /// exactly what the account plane prices from.
    pub(crate) fn meta_and_ctxs(&self) -> Option<crate::wire::MetaAndAssetCtxs> {
        let meta = self.meta_of("")?;
        let overrides = self.plane.overrides();
        let stalled = self.stalled();
        let now = crate::now_ms();
        let c = self.read();
        let ctxs = meta
            .universe
            .iter()
            .filter_map(|asset| served_ctx(&c.ctxs, &overrides, stalled, now, &asset.name))
            .collect();
        Some(crate::wire::MetaAndAssetCtxs(meta, ctxs))
    }

    /// `metaAndAssetCtxs` for a **named builder dex** (HIP-3): the dex's own
    /// cached meta plus the contexts of exactly its universe coins. The
    /// measured 2026-11-16 friction: the sim answered `metaAndAssetCtxs` for
    /// the default dex only, so the indexer's `xyz` dex book poll — whose
    /// ladder read succeeded — failed its context read for all 40 builder-dex
    /// coins (~29 failed ticks/coin/5 min) while the same coins' books were
    /// fresh. The dex metas are already cached here (`put_dex_meta`); serving
    /// them is the honest multi-dex shape, not a new plane.
    pub(crate) fn dex_meta_and_ctxs(&self, dex: &str) -> Option<crate::wire::MetaAndAssetCtxs> {
        let meta = self.meta_of(dex)?;
        let overrides = self.plane.overrides();
        let stalled = self.stalled();
        let now = crate::now_ms();
        let c = self.read();
        let ctxs = meta
            .universe
            .iter()
            .filter_map(|asset| served_ctx(&c.ctxs, &overrides, stalled, now, &asset.name))
            .collect();
        Some(crate::wire::MetaAndAssetCtxs(meta, ctxs))
    }

    /// `allMids` with the overrides applied.
    pub(crate) fn all_mids(&self) -> AllMids {
        self.all_mids_of("")
    }

    /// `allMids` for one dex (`""` = the default dex): the coins of that dex
    /// (by their name prefix), with an owned price winning for them.
    ///
    /// A builder dex's mids are the venue's own answer to `allMids` with that
    /// `dex` (`xyz:COIN` keys, the book mid, a delisted coin's mark: measured
    /// 2026-12-13, 155 `xyz` keys), relayed by the poller into the plane's
    /// scope of that dex ([`Self::put_dex_mids`]) on the cadence of the dex's
    /// meta; the default dex's are its socket push and REST read. Nothing is
    /// derived from another field: a dex whose answer has not landed yet has
    /// no mids. The `dex:` prefix selects each dex's keys from the plane's
    /// union, so the default dex never carries a `dex:` key.
    pub(crate) fn all_mids_of(&self, dex: &str) -> AllMids {
        let overrides = self.plane.overrides();
        let mut mids: BTreeMap<String, Decimal> = self
            .plane
            .live_mids()
            .into_iter()
            .filter(|(coin, _)| dex_of_coin(coin) == dex)
            .collect();
        for (coin, p) in &overrides.prices {
            if dex_of_coin(coin) == dex {
                mids.insert(coin.clone(), p.mark);
            }
        }
        AllMids(mids)
    }

    /// The prices the account plane prices a coin from (mark, oracle). A coin
    /// with no live context and no override is a fault at the read that needs
    /// it, never a zero (a zero mark would liquidate every position).
    pub fn required_prices(&self, coin: &str) -> Option<Prices> {
        self.plane.required_prices(coin)
    }

    /// Milliseconds since the coin's last live context update (`None` = never
    /// seen). The readiness gate and the staleness metrics read this.
    pub fn stale_ms(&self, coin: &str, now_ms: u64) -> Option<u64> {
        self.plane.stale_ms(coin, now_ms)
    }

    /// Publish the staleness gauges (the poller calls this per pass; the
    /// metrics endpoint renders the rest).
    pub fn publish_metrics(&self, now_ms: u64) {
        for coin in &self.markets {
            if let Some(stale) = self.stale_ms(coin, now_ms) {
                self.metrics.set_stale(coin, stale);
            }
        }
    }

    /// Write the held values and the journal (`PlaneFile`: the snapshot and
    /// the write in one critical section, so an older snapshot never lands
    /// last). Off the runtime's workers as a whole: the section is held by
    /// another persist for as long as its disk write takes, and a worker that
    /// waits for it stops the info port with it.
    fn persist(&self) -> Result<()> {
        diorama_config::boot::off_worker(|| Ok(self.file.persist(&self.plane)?))
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Cache> {
        self.cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Cache> {
        self.cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }


}

/// The plane file's name in faults.
const PLANE: &str = "feed held prices";

/// Where the two-file layout kept the scenario journal: beside the
/// overrides' (`feed.json` → `scenario-journal.json`); read once, never
/// written.
fn journal_path(overrides: &std::path::Path) -> PathBuf {
    overrides.with_file_name("scenario-journal.json")
}


/// The quote the price plane keeps from a live context: its mark, oracle and
/// published hourly funding rate.
fn quote_of(ctx: &AssetCtx) -> Quote {
    Quote {
        mark: ctx.mark_px,
        oracle: ctx.oracle_px,
        funding: ctx.funding,
    }
}

/// One coin's served context: the live ctx with the scenario's overrides
/// applied. The default dex's `metaAndAssetCtxs` and a named builder dex's
/// answer are shaped **here**, so an override can never be honoured on one
/// lane and silently dropped on the other (the measured 2026-11-11 class: a
/// `/control/crash` moved the mark the account plane used while the served
/// context kept the live figure).
///
/// `control_owned` is the PRICE ownership bit: the mark/oracle
/// (`crash`/`rally`), the book (`set_book`) or the whole live plane
/// (`stall`) — less a market-posture hold, which serves the held mark,
/// oracle and book as a market. Funding moves no mark and is reported separately
/// (`funding_owned`); conflating the two froze the mirror's WHYPE oracle on
/// a funding-only scenario.
fn served_ctx(
    ctxs: &BTreeMap<String, AssetCtx>,
    overrides: &Overrides,
    stalled: bool,
    now: u64,
    name: &str,
) -> Option<AssetCtx> {
    let mut ctx = ctxs.get(name)?.clone();
    let price_owned = overrides.control_owns(name, stalled);
    let funding_owned = overrides.funding.contains_key(name)
        && overrides
            .funding_expires_ms
            .get(name)
            .is_none_or(|deadline| *deadline > now);
    if let Some(p) = overrides.prices.get(name) {
        ctx.mark_px = p.mark;
        ctx.oracle_px = p.oracle;
    }
    // An owned book **is** the executable depth: the served mid and impact
    // prices must follow it, or a scenario presents an oracle the book does
    // not confirm and every consumer that re-stamps a feed refuses it
    // (measured 2026-11-13: the liquidation drill's `/control/crash` moved
    // mark/oracle while `midPx`/`impactPxs` stayed at the live depth, so
    // `oracle-liveness` wrote the un-moved mid and the breach never reached
    // the chain). Best bid/ask of the owned book is the same definition the
    // live ctx's figures carry.
    if let Some(book) = overrides.books.get(name) {
        if let (Some(bid), Some(ask)) = (book.levels[0].first(), book.levels[1].first()) {
            let mid = (bid.px + ask.px) / Decimal::from(2);
            ctx.mid_px = Some(mid);
            ctx.impact_pxs = Some([bid.px, ask.px]);
        }
    }
    if funding_owned {
        if let Some(rate) = overrides.funding.get(name) {
            ctx.funding = *rate;
        }
    }
    ctx.control_owned = price_owned;
    ctx.funding_owned = funding_owned;
    Some(ctx)
}

/// The coin's live context for `activeAssetData`'s mark (the full live ctx
/// when the feed has one, else a minimal shape from the composed prices).
pub(crate) fn ctx_of(feed: &MarketFeed, coin: &str) -> Option<AssetCtx> {
    // The feed keeps its contexts by coin name (builder coins included): a
    // direct lookup, never a match on the mark and the oracle (two coins can
    // share both and still carry their own open interest).
    if let Some(ctx) = feed.ctx(coin) {
        return Some(ctx);
    }
    let Prices { mark, oracle } = feed.required_prices(coin)?;
    Some(AssetCtx {
        // No funding source (neither an override nor the ctx cache) means this
        // minimal ctx is not servable: a zero would be a silent lie (the
        // caller — the WS lane — skips the push and retries on the next tick).
        funding: feed.funding(coin)?,
        open_interest: Decimal::ZERO,
        prev_day_px: mark,
        day_ntl_vlm: Decimal::ZERO,
        premium: None,
        oracle_px: oracle,
        mark_px: mark,
        mid_px: None,
        impact_pxs: None,
        day_base_vlm: Decimal::ZERO,
        control_owned: feed.market_is_owned(coin),
        funding_owned: feed.funding_is_owned(coin),
    })
}

/// Hyperliquid's market as the engine reads it: the plane this source
/// writes, and the listing its documents carry (each dex's meta as a
/// registry, the spot registry, the collateral tokens, the OI caps).
impl Market for MarketFeed {
    fn plane(&self) -> &PricePlane {
        &self.plane
    }

    fn now_ms(&self) -> u64 {
        crate::now_ms()
    }

    fn registry_of(&self, scope: &str) -> Option<Registry> {
        MarketFeed::registry_of(self, scope)
    }

    fn collateral_token_of(&self, scope: &str) -> u32 {
        MarketFeed::collateral_token_of(self, scope)
    }

    fn collateral_tokens(&self) -> Vec<(String, u32)> {
        self.dex_collateral_tokens()
    }

    fn token_name(&self, index: u32) -> Option<String> {
        MarketFeed::token_name(self, index)
    }

    fn wei_decimals_of(&self, index: u32) -> Option<u32> {
        MarketFeed::wei_decimals_of(self, index)
    }

    fn open_interest_caps_of(&self, scope: &str) -> Option<Vec<String>> {
        MarketFeed::open_interest_caps_of(self, scope)
    }

    fn delisted_coins(&self) -> Vec<String> {
        MarketFeed::delisted_coins(self)
    }

    fn all_coins(&self) -> Vec<String> {
        MarketFeed::all_coins(self)
    }

    fn spot_pair(&self, coin: &str) -> Option<SpotPair> {
        MarketFeed::spot_pair(self, coin).map(|pair| SpotPair {
            name: pair.name,
            tokens: pair.tokens,
        })
    }

    fn spot_token(&self, index: u32) -> Option<SpotToken> {
        MarketFeed::spot_token(self, index).map(|token| SpotToken {
            name: token.name,
            index: token.index,
            sz_decimals: token.sz_decimals,
            wei_decimals: token.wei_decimals,
        })
    }

    fn token_of(&self, coin: &str) -> Option<u32> {
        MarketFeed::token_of(self, coin)
    }

    fn consume(&self, c: Consumption) -> diorama_market::Result<()> {
        MarketFeed::consume(self, c).map_err(market_fault)
    }
}

/// A fault of this adapter as the market core reports it: its arithmetic
/// faults one to one, anything else (a store write) by its text.
fn market_fault(error: crate::error::Error) -> diorama_market::Error {
    match error {
        crate::error::Error::Overflow { what } => diorama_market::Error::Overflow { what },
        crate::error::Error::DivideByZero { what } => diorama_market::Error::DivideByZero { what },
        other => diorama_market::Error::Venue {
            reason: other.to_string(),
        },
    }
}

/// One row of `fundingHistory` (the fields read).
#[derive(Debug, serde::Deserialize)]
pub(crate) struct PaidFunding {
    #[serde(rename = "fundingRate")]
    rate: Decimal,
    time: u64,
}

impl PaidFunding {
    /// `(boundary_ms, rate)`: the row's hour, its rate. Pure.
    pub(crate) fn at_boundary(self) -> (u64, Decimal) {
        let hour = diorama_follow::funding::HOUR_MS;
        (self.time / hour * hour, self.rate)
    }
}

#[cfg(test)]
mod tests {
    /// The change signal: every market write bumps the version (the websocket
    /// lane coalesces a burst into one push), and a read never does.
    #[test]
    fn a_market_write_bumps_the_change_version_once_per_write() {
        let feed = MarketFeed::memory(vec!["BTC".into()]);
        let mut changes = feed.subscribe_changes();
        assert!(!changes.has_changed().expect("channel alive"));
        feed.put_ctx("BTC".into(), crate::wire::test_ctx("100", "101"), 1);
        assert!(changes.has_changed().expect("channel alive"));
        changes.borrow_and_update();
        feed.put_book(
            crate::wire::L2Book {
                coin: "BTC".into(),
                time: 1,
                levels: [vec![], vec![]],
                spread: None,
            },
            1,
        );
        assert!(changes.has_changed().expect("channel alive"));
        changes.borrow_and_update();
        let _ = feed.mark("BTC");
        assert!(!changes.has_changed().expect("a read must not wake the pushers"));
    }


    use super::*;
    use crate::wire::{test_ctx, Level};

    /// A minimal wire meta for the cache tests: `szDecimals`/`maxLeverage`
    /// are required, the margin tables are optional.
    fn meta_with(coins: &[&str]) -> crate::wire::Meta {
        let universe: Vec<String> = coins
            .iter()
            .map(|coin| format!(r#"{{"name":"{coin}","szDecimals":5,"maxLeverage":40}}"#))
            .collect();
        serde_json::from_str(&format!(r#"{{"universe":[{}]}}"#, universe.join(", ")))
            .expect("a well-formed meta")
    }

    /// The default dex's poll must not erase an absorbed HIP-3 dex: the live
    /// bug was a `margin_meta` reset on every core poll, which made any
    /// account holding a HIP-3 market unpriceable once per poll cycle.
    #[test]
    fn a_default_dex_poll_keeps_the_absorbed_dexes() {
        let feed = MarketFeed::memory(vec!["BTC".into(), "xyz:NVDA".into()]);
        feed.put_meta(meta_with(&["BTC"]), 1);
        feed.put_dex_meta("xyz".into(), meta_with(&["xyz:NVDA"]), 2);
        assert!(
            feed.margin_meta().unwrap().asset("xyz:NVDA").is_some(),
            "the absorbed dex prices its markets"
        );

        feed.put_meta(meta_with(&["BTC"]), 3);
        let view = feed.margin_meta().expect("the account view survives");
        assert!(view.asset("BTC").is_some());
        assert!(view.asset("xyz:NVDA").is_some());
        assert!(
            view.asset("xyz:NVDA").is_some_and(|a| a.max_leverage == 40),
            "the absorbed tiers are the dex's own"
        );
    }

    /// A scripted book owns the coin until its hand-back: live updates are
    /// not the served base, so they neither refresh nor prune its consumed
    /// levels (the measured bug: an unscoped prune dropped a scripted level's
    /// consumption on the next live update and the level reappeared).
    /// The standing-price read: a mark when one has landed, the caller's
    /// fallback otherwise (the order lane's rule, named once).
    #[test]
    fn mark_or_answers_the_mark_then_the_fallback() {
        let feed = MarketFeed::memory(vec!["BTC".into()]);
        assert_eq!(feed.mark_or("BTC", Decimal::from(42)), Decimal::from(42));
        feed.own_price(
            "BTC",
            PriceOverride {
                mark: Decimal::from(7),
                oracle: Decimal::from(7),
            },
        )
        .unwrap();
        assert_eq!(feed.mark_or("BTC", Decimal::from(42)), Decimal::from(7));
    }

    #[test]
    fn a_consumption_with_an_invalid_side_is_pruned_not_clamped() {
        let feed = MarketFeed::memory(vec!["BTC".into()]);
        let book = L2Book {
            coin: "BTC".into(),
            time: 1,
            levels: [
                vec![Level {
                    px: Decimal::from(100),
                    sz: Decimal::ONE,
                    n: 1,
                }],
                vec![],
            ],
            spread: None,
        };
        feed.consume(Consumption {
            coin: "BTC".into(),
            side: 2,
            price: Decimal::from(100),
            size: Decimal::ONE,
        })
        .unwrap();
        assert_eq!(feed.owned_levels(), 1);
        // The live book carries the price on the bid side only; an invalid
        // side must not be clamped onto the ask side and kept.
        feed.put_book(book, 2_000);
        assert_eq!(feed.owned_levels(), 0, "the corrupt record was pruned");
    }

    #[test]
    fn live_updates_leave_a_scripted_books_consumptions_alone() {
        let feed = MarketFeed::memory(vec!["BTC".into()]);
        let scripted = |px: &str| L2Book {
            coin: "BTC".into(),
            time: 1,
            levels: [
                vec![],
                vec![Level {
                    px: px.parse().unwrap(),
                    sz: Decimal::ONE,
                    n: 1,
                }],
            ],
            spread: None,
        };
        feed.own_book(&scripted("100")).unwrap();
        feed.consume(Consumption {
            coin: "BTC".into(),
            side: 1,
            price: "100".parse().unwrap(),
            size: "0.5".parse().unwrap(),
        })
        .unwrap();
        // A live update that cannot carry the scripted price: no prune.
        feed.put_book(scripted("50"), 2);
        assert_eq!(feed.owned_levels(), 1, "the scripted consumption survives");
        assert_eq!(
            feed.book("BTC", 0).unwrap().levels[1][0].sz,
            "0.5".parse().unwrap(),
            "served = scripted − consumed"
        );
        // Re-scripting the book without the price re-scopes: pruned.
        feed.own_book(&scripted("50")).unwrap();
        assert_eq!(feed.owned_levels(), 0);
        assert_eq!(
            feed.book("BTC", 0).unwrap().levels[1][0].sz,
            "1".parse().unwrap()
        );
    }

    #[test]
    fn overrides_compose_over_the_cache() {
        let feed = MarketFeed::memory(vec!["BTC".into()]);
        feed.put_ctx("BTC".into(), test_ctx("100", "101"), 1_000);
        assert_eq!(feed.mark("BTC"), Some(Decimal::from(100)));
        assert_eq!(feed.oracle("BTC"), Some(Decimal::from(101)));

        feed.own_price(
            "BTC",
            PriceOverride {
                mark: "90".parse().unwrap(),
                oracle: "91".parse().unwrap(),
            },
        )
        .unwrap();
        assert_eq!(feed.mark("BTC"), Some(Decimal::from(90)));
        assert_eq!(feed.oracle("BTC"), Some(Decimal::from(91)));
        // A live update no longer changes the owned read.
        feed.put_ctx("BTC".into(), test_ctx("200", "201"), 2_000);
        assert_eq!(feed.mark("BTC"), Some(Decimal::from(90)));

        feed.clear_price("BTC").unwrap();
        assert_eq!(feed.mark("BTC"), Some(Decimal::from(200)));
    }

    #[test]
    fn scripted_book_wins_and_is_stamped_now() {
        let feed = MarketFeed::memory(vec!["BTC".into()]);
        let book = |px: &str| L2Book {
            coin: "BTC".into(),
            time: 1,
            levels: [
                vec![Level {
                    px: px.parse().unwrap(),
                    sz: Decimal::ONE,
                    n: 1,
                }],
                vec![],
            ],
            spread: None,
        };
        feed.put_book(book("100"), 1_000);
        assert_eq!(
            feed.book("BTC", 5_000).unwrap().time,
            1_000,
            "live book keeps its stamp"
        );
        feed.own_book(&book("99")).unwrap();
        let served = feed.book("BTC", 5_000).unwrap();
        assert_eq!(
            served.time, 5_000,
            "scripted book is the scenario's present"
        );
        assert_eq!(served.levels[0][0].px, Decimal::from(99));
        feed.clear_book("BTC").unwrap();
        assert_eq!(
            feed.book("BTC", 6_000).unwrap().levels[0][0].px,
            Decimal::from(100)
        );
    }

    /// The stall holds the live plane (scripted writes still land) and the
    /// served-book freshness is live-only: a scripted book is never stale.
    #[test]
    #[allow(clippy::too_many_lines)] // one rendering/transition table: splitting it would hide the field-to-line mapping
    fn a_stall_drops_live_updates_and_book_freshness_is_live_only() {
        let feed = MarketFeed::memory(vec!["BTC".into()]);
        let now = crate::now_ms();
        let book = |px: &str| L2Book {
            coin: "BTC".into(),
            time: 1,
            levels: [
                vec![Level {
                    px: px.parse().unwrap(),
                    sz: Decimal::ONE,
                    n: 1,
                }],
                vec![],
            ],
            spread: None,
        };
        feed.put_ctx("BTC".into(), test_ctx("100", "101"), now);
        feed.put_book(book("100"), now);
        assert_eq!(
            feed.book_age("BTC", now, MarketFeed::MAX_STALE_MS),
            BookAge::Fresh
        );
        assert_eq!(
            feed.book_age(
                "BTC",
                now + MarketFeed::MAX_STALE_MS + 1,
                MarketFeed::MAX_STALE_MS
            ),
            BookAge::Stale(MarketFeed::MAX_STALE_MS + 1),
            "an aged live book is stale"
        );
        // The stall: live writes drop, scripted writes land.
        // The deadline is computed from the stall's own clock read: compare in
        // a window, not to the millisecond (the two reads may straddle one).
        let until = feed.plane().stall(30, crate::now_ms());
        assert!(
            until >= now + 30_000 && until <= now + 31_000,
            "the stall's deadline is ~30 s out: {until} vs {now}"
        );
        assert!(feed.stalled());
        feed.put_ctx("BTC".into(), test_ctx("999", "999"), now);
        feed.put_book(book("999"), now);
        assert_eq!(
            feed.mark("BTC"),
            Some(Decimal::from(100)),
            "the live ctx was dropped"
        );
        assert_eq!(
            feed.book("BTC", now).unwrap().levels[0][0].px,
            Decimal::from(100)
        );
        feed.own_book(&book("77")).unwrap();
        assert_eq!(
            feed.book("BTC", now).unwrap().levels[0][0].px,
            Decimal::from(77),
            "the scripted plane is never gated"
        );
        assert_eq!(
            feed.book_age("BTC", now + 60_000, MarketFeed::MAX_STALE_MS),
            BookAge::Scripted
        );
        // Clearing the stall lets the live plane back in.
        feed.plane().stall(0, crate::now_ms());
        assert!(!feed.stalled());
        feed.put_ctx("BTC".into(), test_ctx("999", "999"), now);
        assert_eq!(feed.mark("BTC"), Some(Decimal::from(999)));
    }

    #[test]
    fn staleness_tracks_ctx_updates() {
        let feed = MarketFeed::memory(vec!["BTC".into(), "ETH".into()]);
        assert_eq!(feed.stale_ms("BTC", 10_000), None);
        feed.put_ctx("BTC".into(), test_ctx("100", "101"), 8_000);
        assert_eq!(feed.stale_ms("BTC", 10_000), Some(2_000));
        assert_eq!(feed.stale_ms("ETH", 10_000), None);
    }

    /// A funding-only scenario owns the published rate, not the mark/oracle.
    /// The mirror's `oracle-liveness` writer refuses a `controlOwned` context;
    /// conflating funding with price ownership froze WHYPE for an hour and
    /// expired its proof gate. The two bits must stay separate.
    #[test]
    fn funding_ownership_does_not_own_the_mark() {
        let feed = MarketFeed::memory(vec!["BTC".into()]);
        feed.put_meta(
            crate::wire::Meta {
                universe: vec![crate::wire::AssetInfo {
                    name: "BTC".into(),
                    sz_decimals: 5,
                    max_leverage: 20,
                    margin_table_id: None,
                    margin_mode: None,
                    only_isolated: None,
                    is_delisted: None,
                    ..Default::default()
                }],
                margin_tables: Vec::new(),
                collateral_token: 0,
            },
            1_000,
        );
        feed.put_ctx("BTC".into(), test_ctx("100", "101"), 1_000);
        feed.own_funding("BTC", Decimal::new(-4, 2), None).unwrap();
        assert!(feed.funding_is_owned("BTC"));
        assert!(
            !feed.market_is_owned("BTC"),
            "funding is not price ownership"
        );
        let served = feed.meta_and_ctxs().expect("ctx");
        let btc = served
            .1
            .iter()
            .find(|c| c.mark_px == Decimal::from(100))
            .expect("BTC ctx");
        assert!(!btc.control_owned);
        assert!(btc.funding_owned);
        assert_eq!(btc.funding, Decimal::new(-4, 2));
        // The live oracle is still what a re-stamping consumer reads.
        assert_eq!(feed.oracle("BTC"), Some(Decimal::from(101)));
    }

    /// An owned book **is** the executable depth: the served `midPx` and
    /// `impactPxs` must follow it. Measured 2026-11-13: the liquidation drill's
    /// `/control/crash` moved mark/oracle while the served mid stayed at the
    /// live depth, so `oracle-liveness` wrote the un-moved mid and the breach
    /// never reached the chain feed.
    #[test]
    fn an_owned_book_owns_the_served_mid_and_impact() {
        let feed = MarketFeed::memory(vec!["BTC".into()]);
        feed.put_meta(meta_with(&["BTC"]), 1_000);
        feed.put_ctx("BTC".into(), test_ctx("100", "101"), 1_000);
        let book = crate::wire::L2Book {
            coin: "BTC".into(),
            time: 1_001,
            levels: [
                vec![crate::wire::Level {
                    px: Decimal::from(40),
                    sz: Decimal::from(5),
                    n: 1,
                }],
                vec![crate::wire::Level {
                    px: Decimal::from(41),
                    sz: Decimal::from(5),
                    n: 1,
                }],
            ],
            spread: None,
        };
        feed.own_book(&book).unwrap();
        let served = feed.meta_and_ctxs().expect("ctx");
        let btc = served.1.first().expect("BTC ctx");
        assert_eq!(
            btc.mark_px,
            Decimal::from(100),
            "the mark is a separate input"
        );
        assert_eq!(
            btc.mid_px,
            Some(Decimal::new(405, 1)),
            "the owned book's mid is served"
        );
        assert_eq!(
            btc.impact_pxs,
            Some([Decimal::from(40), Decimal::from(41)]),
            "the owned book's best bid/ask are the impact prices"
        );
    }

    /// A deadline bounds the override: past it the live rate answers and the
    /// ownership bit clears, without a control write.
    #[test]
    fn an_expired_funding_override_is_inert() {
        let feed = MarketFeed::memory(vec!["BTC".into()]);
        feed.put_ctx("BTC".into(), test_ctx("100", "101"), 1_000);
        feed.own_funding("BTC", Decimal::new(5, 2), Some(1_000))
            .unwrap();
        // `now_ms()` is wall time; a deadline in the past is inert immediately.
        assert!(!feed.funding_is_owned("BTC"));
        assert_eq!(feed.owned_count(), 0);
        assert_eq!(feed.funding("BTC"), Some(Decimal::ZERO));
    }

    /// One `perpDexs` entry (the resolver reads only `name`; the rest keeps
    /// the wire shape complete).
    fn perp_dex(name: &str) -> crate::wire::PerpDex {
        crate::wire::PerpDex {
            name: name.into(),
            full_name: format!("{name} dex"),
            deployer: alloy_primitives::Address::repeat_byte(0x01),
            oracle_updater: None,
            fee_recipient: None,
            asset_to_streaming_oi_cap: Vec::new(),
            asset_to_funding_clamp: Vec::new(),
            asset_to_funding_interest_rate: Vec::new(),
            asset_to_funding_multiplier: Vec::new(),
            sub_deployers: Vec::new(),
        }
    }

    /// The asset-id namespace: the default dex's positional indices are
    /// unchanged and a HIP-3 market is `100000 + dex_index*10000 +
    /// universe_index`, with the dex index taken from the upstream
    /// `perpDexs` order (whose first entry is the default dex's `null`).
    fn spot_token(name: &str, index: u32) -> crate::wire::SpotToken {
        crate::wire::SpotToken {
            name: name.into(),
            sz_decimals: 2,
            wei_decimals: 8,
            index,
            is_canonical: true,
            evm_contract: None,
            token_id: None,
            full_name: None,
            deployer_trading_fee_share: Decimal::ZERO,
        }
    }

    #[test]
    fn the_asset_namespace_resolves_default_and_hip3_indices() {
        let feed = MarketFeed::memory(vec!["BTC".into(), "xyz:NVDA".into()]);
        feed.put_meta(meta_with(&["BTC", "ETH"]), 1);
        feed.put_perp_dexs(vec![None, Some(perp_dex("xyz"))]);
        feed.put_dex_meta("xyz".into(), meta_with(&["xyz:NVDA", "xyz:TSLA"]), 2);
        assert_eq!(feed.coin_of_asset(0).as_deref(), Some("BTC"));
        assert_eq!(feed.coin_of_asset(1).as_deref(), Some("ETH"));
        assert_eq!(
            feed.coin_of_asset(2),
            None,
            "past the default dex's universe"
        );
        assert_eq!(feed.coin_of_asset(110_000).as_deref(), Some("xyz:NVDA"));
        assert_eq!(feed.coin_of_asset(110_001).as_deref(), Some("xyz:TSLA"));
        assert_eq!(
            feed.coin_of_asset(110_002),
            None,
            "past the xyz dex's universe"
        );
        // No spot registry on this feed, and `perpDexs[0]`/missing slots are
        // null, so the spot range and a HIP-3 index over them are unknown.
        assert_eq!(feed.coin_of_asset(10_000), None);
        assert_eq!(feed.coin_of_asset(99_999), None);
        assert_eq!(feed.coin_of_asset(120_000), None);
        assert_eq!(feed.coin_of_asset(1_000_000), None);
    }

    /// **Spot ids are `10000 + pair.index`**, not the pair's array position:
    /// the venue's own registry is not ordered by index (measured live). The
    /// same range is what `/exchange` and the CoreWriter lane send.
    #[test]
    fn spot_asset_ids_resolve_the_pairs_own_index() {
        let feed = MarketFeed::memory(vec!["BTC".into()])
            .with_spot_markets(vec!["PURR/USDC".into(), "@1".into()]);
        feed.put_meta(meta_with(&["BTC"]), 1);
        feed.put_spot_meta(crate::wire::SpotMeta {
            tokens: vec![spot_token("PURR", 1), spot_token("USDC", 0)],
            universe: vec![
                crate::wire::SpotPair { tokens: [1, 0], name: "PURR/USDC".into(), index: 0, is_canonical: true },
                crate::wire::SpotPair { tokens: [2, 0], name: "@1".into(), index: 1, is_canonical: false },
            ],
        });
        assert_eq!(feed.coin_of_asset(10_000).as_deref(), Some("PURR/USDC"));
        assert_eq!(feed.coin_of_asset(10_001).as_deref(), Some("@1"));
        assert_eq!(feed.coin_of_asset(10_002), None, "no pair carries index 2");
        assert!(feed.is_listed("PURR/USDC"));
        assert!(feed.is_listed("BTC"));
        assert!(!feed.is_listed("SOL"));

        feed.put_mids(
            std::collections::BTreeMap::from([("PURR/USDC".into(), Decimal::new(25, 2))]),
            2,
        );
        assert_eq!(
            feed.mark("PURR/USDC"),
            Some(Decimal::new(25, 2)),
            "a spot pair has no activeAssetCtx — its mark is the venue's allMids value"
        );
        assert_eq!(feed.mark("@1"), None, "no mids value has landed for @1");
    }

    /// `spotMeta` lists every pair an order can address, whether or not the
    /// deployment keeps its book warm: the pair the order lane resolves from
    /// an asset id is one a client can find by name.
    #[test]
    fn spot_meta_lists_every_pair_the_order_lane_resolves() {
        let feed = MarketFeed::memory(vec!["BTC".into()]).with_spot_markets(vec!["PURR/USDC".into()]);
        feed.put_spot_meta(crate::wire::SpotMeta {
            tokens: vec![spot_token("PURR", 1), spot_token("USDC", 0), spot_token("HYPE", 2)],
            universe: vec![
                crate::wire::SpotPair { tokens: [1, 0], name: "PURR/USDC".into(), index: 0, is_canonical: true },
                crate::wire::SpotPair { tokens: [2, 0], name: "@1".into(), index: 1, is_canonical: false },
            ],
        });
        let served = feed.spot_meta().expect("registry");
        assert_eq!(
            served.universe.iter().map(|pair| pair.name.as_str()).collect::<Vec<_>>(),
            ["PURR/USDC", "@1"],
            "the pair that is not in spot_markets is listed too"
        );
        assert_eq!(served.tokens.len(), 3);
        for pair in &served.universe {
            assert_eq!(feed.coin_of_asset(10_000 + pair.index).as_deref(), Some(pair.name.as_str()));
        }
        // The mirrored set still means what it meant: the books kept warm.
        assert!(feed.book_coins().any(|coin| coin == "PURR/USDC"));
        assert!(!feed.book_coins().any(|coin| coin == "@1"));
    }

    /// Resolution needs the upstream list *and* the dex's own meta; it never
    /// falls back to the merged account-plane view. A `margin_meta` carrying
    /// `xyz:NVDA` must not make an unresolvable index resolve.
    #[test]
    fn a_hip3_index_requires_the_perp_dexs_and_the_dex_meta() {
        let no_list = MarketFeed::memory(vec!["xyz:NVDA".into()]);
        no_list.put_meta(meta_with(&["BTC"]), 1);
        no_list.put_dex_meta("xyz".into(), meta_with(&["xyz:NVDA"]), 2);
        assert!(
            no_list.margin_meta().unwrap().asset("xyz:NVDA").is_some(),
            "the account view carries the absorbed market"
        );
        assert_eq!(
            no_list.coin_of_asset(110_000),
            None,
            "no perpDexs cache: the index is unknown"
        );

        let no_meta = MarketFeed::memory(vec!["xyz:NVDA".into()]);
        no_meta.put_meta(meta_with(&["BTC"]), 1);
        no_meta.put_perp_dexs(vec![None, Some(perp_dex("xyz"))]);
        assert_eq!(
            no_meta.coin_of_asset(110_000),
            None,
            "the dex's meta has not landed"
        );

        let unknown_slot = MarketFeed::memory(vec![]);
        unknown_slot.put_meta(meta_with(&["BTC"]), 1);
        unknown_slot.put_perp_dexs(vec![None, Some(perp_dex("km"))]);
        unknown_slot.put_dex_meta("xyz".into(), meta_with(&["xyz:NVDA"]), 2);
        assert_eq!(
            unknown_slot.coin_of_asset(110_000),
            None,
            "slot 1 belongs to `km`, not `xyz`"
        );
    }

    /// The cached list keeps the upstream order (a leading `null`), and that
    /// position — not the configured markets' first-seen order — is the index
    /// namespace.
    #[test]
    fn perp_dexs_keep_the_upstream_order_and_define_dex_indices() {
        let feed = MarketFeed::memory(vec!["xyz:NVDA".into()]);
        feed.put_perp_dexs(vec![None, Some(perp_dex("km")), Some(perp_dex("xyz"))]);
        let dexs = feed.perp_dexs().expect("the cache is loaded");
        assert!(dexs[0].is_none(), "the default dex is `null`");
        assert_eq!(dexs[1].as_ref().unwrap().name, "km");
        assert_eq!(dexs[2].as_ref().unwrap().name, "xyz");
        assert_eq!(feed.dex_index("km"), Some(1));
        assert_eq!(feed.dex_index("xyz"), Some(2));
        assert_eq!(feed.dex_index("nope"), None);
    }

    /// Every advertised dex is a tradeable surface: the poller's cold-load
    /// list is the relayed registry, not only the configured markets' dexes.
    /// (Measured 2026-11-21: `hyna:BTC` answered the unknown-coin 500 shape
    /// while the real venue serves it an empty book — the dex list was served
    /// but its metas never loaded.)
    #[test]
    fn advertised_dex_names_cover_the_whole_registry() {
        let feed = MarketFeed::memory(vec!["xyz:NVDA".into()]);
        assert!(feed.advertised_dex_names().is_empty(), "no registry yet");
        feed.put_perp_dexs(vec![
            None,
            Some(perp_dex("xyz")),
            Some(perp_dex("hyna")),
            Some(perp_dex("flx")),
        ]);
        assert_eq!(
            feed.advertised_dex_names(),
            vec!["xyz".to_string(), "hyna".into(), "flx".into()],
            "every named dex, in `perpDexs` order, default excluded"
        );
    }

    /// "Caps unknown" and "no market at cap" are different states: the order
    /// lane refuses an increasing order on the former and admits it on the
    /// latter, so the poller's cold-load gate must key on presence, never on
    /// emptiness.
    #[test]
    fn an_empty_cap_list_is_known_not_a_gap() {
        let feed = MarketFeed::memory(vec!["para:SMH".into()]);
        assert!(!feed.oi_caps_known("para"));
        feed.put_oi_caps_of("para", Vec::new());
        assert!(feed.oi_caps_known("para"), "an empty answer is an answer");
        assert!(!feed.oi_caps_known("hyna"), "still unasked");
    }

    /// The feed serves every dex's universe (the push lanes' per-dex read) and
    /// the default dex through the old single-dex accessors, while a dex's
    /// collateral token is the dex meta's own.
    #[test]
    fn the_feed_lists_every_dex_and_the_default_through_meta() {
        let feed = MarketFeed::memory(vec![]);
        feed.put_meta(meta_with(&["BTC"]), 1);
        let mut xyz = meta_with(&["xyz:XYZ100", "xyz:TSLA"]);
        xyz.collateral_token = 360;
        feed.put_dex_meta("xyz".into(), xyz, 2);
        assert_eq!(feed.meta().unwrap().universe[0].name, "BTC");
        assert_eq!(feed.meta_of("").unwrap().universe[0].name, "BTC");
        assert_eq!(feed.meta_of("xyz").unwrap().universe.len(), 2);
        assert!(feed.meta_of("nope").is_none());
        assert_eq!(feed.collateral_token_of("xyz"), 360);
        assert_eq!(feed.collateral_token_of(""), 0);
        assert_eq!(feed.collateral_token_of("nope"), 0, "unknown reads as USDC");
        assert_eq!(
            feed.dex_coins(),
            [
                (String::new(), vec!["BTC".to_string()]),
                (
                    "xyz".to_string(),
                    vec!["xyz:XYZ100".to_string(), "xyz:TSLA".to_string()]
                ),
            ]
        );
        assert_eq!(
            feed.dex_collateral_tokens(),
            [(String::new(), 0), ("xyz".to_string(), 360)]
        );
        assert!(feed.has_dex(""));
        assert!(feed.has_dex("xyz"));
        assert!(!feed.has_dex("nope"));
        assert!(feed.meta_for_coin("BTC").is_some());
        assert!(feed.meta_for_coin("xyz:TSLA").is_some());
        assert!(feed.meta_for_coin("xyz:NOPE").is_none());
        assert_eq!(feed.metas().len(), 2, "the default dex, then `xyz`");
    }

    /// Caps are per dex; a dex that has not answered is unknown, never
    /// "nothing capped".
    #[test]
    fn open_interest_caps_are_per_dex() {
        let feed = MarketFeed::memory(Vec::new());
        assert_eq!(feed.open_interest_caps_of("xyz"), None);
        feed.put_oi_caps_of("xyz", vec!["xyz:TSLA".into()]);
        feed.put_oi_caps(vec!["BTC".into()]);
        assert_eq!(
            feed.open_interest_caps_of("xyz"),
            Some(vec!["xyz:TSLA".into()])
        );
        assert_eq!(feed.open_interest_caps(), Some(vec!["BTC".into()]));
        assert_eq!(feed.open_interest_caps_of("flx"), None);
    }

    /// A builder dex's contexts align to its universe by index, are quoted by
    /// coin name (`mark`, the dex's own `metaAndAssetCtxs`) and a short array
    /// folds only the prefix: a missing slot is skipped, not shifted onto its
    /// neighbour.
    #[test]
    fn a_builder_dexs_contexts_are_quoted_by_coin_and_aligned_by_index() {
        let feed = MarketFeed::memory(vec![]);
        feed.put_meta(meta_with(&["BTC"]), 1);
        feed.put_ctx("BTC".into(), test_ctx("100", "100"), 1);
        feed.put_perp_dexs(vec![None, Some(perp_dex("xyz"))]);
        // Two contexts for three assets: A and B are folded, C is not.
        feed.put_dex_ctxs(
            "xyz",
            meta_with(&["xyz:A", "xyz:B", "xyz:C"]),
            vec![test_ctx("1", "1"), test_ctx("2", "2")],
            5,
        );
        assert_eq!(feed.mark("xyz:A"), Some(Decimal::from(1)));
        assert_eq!(feed.mark("xyz:B"), Some(Decimal::from(2)));
        assert_eq!(feed.mark("xyz:C"), None);
        assert_eq!(feed.stale_ms("xyz:B", 15), Some(10));
        let served = feed.dex_meta_and_ctxs("xyz").expect("the dex landed");
        assert_eq!(served.1.len(), 2);
        assert_eq!(feed.mark("BTC"), Some(Decimal::from(100)));
        // The default dex's served contexts do not carry the builder coins.
        assert_eq!(feed.meta_and_ctxs().unwrap().1.len(), 1);
    }

    /// `allMids` is selectable per dex by the coin's prefix (the default dex's
    /// keys — perps, spot `@N`, outcomes `#N` — carry none), and an owned
    /// price wins only in its own dex.
    #[test]
    fn all_mids_split_by_the_coins_dex() {
        let feed = MarketFeed::memory(vec![]);
        let mids: BTreeMap<String, Decimal> = [
            ("BTC", "100"),
            ("@107", "5"),
            ("#10", "0.5"),
            ("xyz:TSLA", "300"),
        ]
        .into_iter()
        .map(|(coin, mid)| (coin.to_string(), mid.parse().unwrap()))
        .collect();
        feed.put_mids(mids, 4);
        let default = feed.all_mids().0;
        assert_eq!(default.len(), 3);
        assert!(default.contains_key("@107") && default.contains_key("#10"));
        let xyz = feed.all_mids_of("xyz").0;
        assert_eq!(xyz.len(), 1);
        assert_eq!(xyz["xyz:TSLA"], Decimal::from(300));
        feed.own_price(
            "xyz:TSLA",
            PriceOverride {
                mark: Decimal::from(7),
                oracle: Decimal::from(7),
            },
        )
        .unwrap();
        assert_eq!(feed.all_mids_of("xyz").0["xyz:TSLA"], Decimal::from(7));
        assert!(
            !feed.all_mids().0.contains_key("xyz:TSLA"),
            "an owned builder price is not a default-dex mid"
        );
    }

    /// Law: a dex's contexts have a gap while a live coin's context is older
    /// than the window or never landed; a delisted coin's never makes one, and
    /// a dex whose meta has not landed has none (it is cold).
    #[test]
    fn a_dexs_contexts_gap_on_a_silent_live_coin_only() {
        let feed = MarketFeed::memory(vec![]);
        assert!(!feed.ctx_gap("xyz", 0, 8_000), "no meta: cold, not a gap");
        let mut meta = crate::sim::meta_of(&[("xyz:A", 10), ("xyz:OLD", 10)]);
        meta.universe[1].is_delisted = Some(true);
        feed.put_dex_meta("xyz".into(), meta, 1_000);
        assert!(
            feed.ctx_gap("xyz", 1_000, 8_000),
            "a live coin with no context"
        );
        feed.put_ctx("xyz:A".into(), crate::wire::test_ctx("1", "1"), 1_000);
        assert!(
            !feed.ctx_gap("xyz", 9_000, 8_000),
            "the delisted coin makes none"
        );
        assert!(feed.ctx_gap("xyz", 9_001, 8_000));
    }

    /// Law: a builder dex's `allMids` is its own answer, relayed whole: its
    /// keys and values are the ones the poller landed for that dex, the
    /// default dex's push neither erases them nor carries a `dex:` key, and
    /// the dex's next answer replaces its last.
    #[test]
    fn a_builder_dexs_mids_are_its_own_answer() {
        let feed = MarketFeed::memory(vec![]);
        let mids = |pairs: &[(&str, &str)]| -> BTreeMap<String, Decimal> {
            pairs
                .iter()
                .map(|(coin, mid)| (coin.to_string(), mid.parse().unwrap()))
                .collect()
        };
        let xyz = mids(&[("xyz:AAPL", "340.07"), ("xyz:URANIUM", "85.0")]);
        feed.put_dex_mids("xyz", xyz.clone(), 1);
        feed.put_dex_mids("flx", mids(&[("flx:TSLA", "300")]), 1);
        feed.put_mids(mids(&[("BTC", "100"), ("@107", "5")]), 2);
        assert_eq!(feed.all_mids_of("xyz").0, xyz);
        assert_eq!(feed.all_mids_of("flx").0.len(), 1);
        let default = feed.all_mids().0;
        assert_eq!(default.keys().collect::<Vec<_>>(), ["@107", "BTC"]);
        assert!(
            feed.all_mids_of("km").0.is_empty(),
            "no answer landed, no mids"
        );
        feed.put_dex_mids("xyz", mids(&[("xyz:AAPL", "341")]), 3);
        assert_eq!(feed.all_mids_of("xyz").0, mids(&[("xyz:AAPL", "341")]));
        assert_eq!(feed.all_mids().0, default, "the default dex is untouched");
    }

    /// Law: a `fundingHistory` row lands on its hour (its `time` is a few
    /// ms past it: measured 2026-12-11, 1796983200004) at its signed rate.
    #[test]
    fn a_paid_funding_row_lands_on_its_hour() {
        let row: PaidFunding = serde_json::from_str(r#"{"coin":"ETH","fundingRate":"-0.0000125","premium":"-0.0003951842","time":1796983200004}"#).unwrap();
        assert_eq!(row.at_boundary(), (1_796_983_200_000, Decimal::new(-125, 7)));
    }
    /// Law: a per-coin lookup tells a registry still warming from an unknown
    /// coin and from an unknown dex prefix. Before any meta lands there is no
    /// registry at all (warming: the caller waits). Once the default dex's
    /// has landed, a coin it does not list resolves to that registry with no
    /// instrument (unknown, never warming); a coin under a dex prefix that
    /// has not landed (one the venue does not list, or one still warming)
    /// resolves to the default dex's, which does not name it either; and a
    /// landed builder dex answers for its own coins, listed or not. Only a
    /// listed coin has a registry that names it.
    #[test]
    fn a_lookup_tells_a_warming_registry_from_an_unknown_coin_and_an_unknown_dex() {
        let feed = MarketFeed::memory(Vec::new());
        for coin in ["BTC", "NOPE", "xyz:TSLA", "zzz:NOPE"] {
            assert!(Market::registry_for_lookup(&feed, coin).is_none(), "{coin}: warming, nothing has landed");
        }
        feed.put_meta(crate::sim::meta_of(&[("BTC", 40)]), 1);
        let names = |coin: &str| Market::registry_for_lookup(&feed, coin).map(|registry| registry.instrument(coin).is_some());
        assert_eq!(names("BTC"), Some(true));
        assert_eq!(names("NOPE"), Some(false), "an unknown coin of a landed dex: unlisted, not warming");
        assert_eq!(names("zzz:NOPE"), Some(false), "an unknown dex prefix: the default dex's registry, which does not name it");
        assert_eq!(names("xyz:TSLA"), Some(false), "a builder dex not landed yet reads the same until it lands");
        feed.put_dex_meta("xyz".to_string(), crate::sim::meta_of(&[("xyz:TSLA", 10)]), 1);
        assert_eq!((names("xyz:TSLA"), names("xyz:NOPE")), (Some(true), Some(false)), "the landed dex answers for its own coins");
        for (coin, listed) in [("BTC", true), ("xyz:TSLA", true), ("NOPE", false), ("xyz:NOPE", false), ("zzz:NOPE", false)] {
            assert_eq!(Market::registry_for_coin(&feed, coin).is_some(), listed, "{coin}");
        }
    }
}
