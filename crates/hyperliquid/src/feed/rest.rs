//! The REST lane of the market plane: typed `POST /info` calls gated by the
//! rate budget meter.
//!
//! The poller follows every listed dex on one budgeted schedule (`plan`):
//! every builder dex's `allMids` each `poll_interval_ms`, the heavy reads
//! (registry, contexts, cap lists) in a rotation; a book, mids or a dex's
//! contexts the WS client updated within one interval are not re-read, so
//! the REST lane is the gap reconciliation rather than a duplicate read. The same client serves the
//! passthrough reads (untouched accounts are the real venue's answers).
//!
//! Failover is the shared [`EndpointPool::execute`]: admission, cooldown,
//! bounded retry and the attempt budget live in the common spine. This module
//! implements only one request against one endpoint and the venue's own
//! answer-vs-endpoint-fault boundary.
use futures_util::StreamExt as _;
use crate::error::{Error, Result};
use crate::feed::MarketFeed;
use crate::wire::{InfoRequest, L2Book, MetaAndAssetCtxs};
use diorama_anvil::{Attempt, AttemptOutcome, EndpointPool, PoolError, Scheme};
use serde::de::DeserializeOwned;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Whether a non-2xx `/info` answer is the venue's own refusal rather than an
/// endpoint fault. A client error means the request itself is bad (an unknown
/// user, an unsupported info type); every endpoint answers it the same way.
/// Auth walls, wrong paths, timeouts, rate limits and server errors are the
/// endpoint's refusal, so another endpoint may serve the same body.
fn venue_method_refusal(status: reqwest::StatusCode) -> bool {
    status.is_client_error()
        && !matches!(
            status,
            reqwest::StatusCode::UNAUTHORIZED
                | reqwest::StatusCode::FORBIDDEN
                | reqwest::StatusCode::NOT_FOUND
                | reqwest::StatusCode::REQUEST_TIMEOUT
                | reqwest::StatusCode::PAYLOAD_TOO_LARGE
                | reqwest::StatusCode::TOO_MANY_REQUESTS
        )
}

/// The venue API client (typed requests in, typed responses out) over the
/// shared endpoint pool. The market API is a read surface: every request
/// starts at a random healthy endpoint, fails over on a transport/throttle/
/// gateway fault, and a failed endpoint is cooled down for a later round —
/// the same policy the JSON-RPC source clients use.
#[derive(Clone)]
pub struct RestClient {
    http: reqwest::Client,
    pool: EndpointPool,
    /// The capabilities the deployment declared for this plane (the primary
    /// endpoint's roles): every admission requires them, so a member that
    /// did not claim the plane is routed around, not asked.
    roles: Vec<String>,
}

impl RestClient {
    /// The one-argument form used by tests and one-off tools: the shared
    /// default policy. Deployments pass their instance's policy through
    /// [`Self::with_policy`].
    #[cfg(test)]
    pub fn new(api_urls: &[String]) -> Result<Self> {
        Self::with_policy(api_urls, diorama_anvil::PoolPolicy::default())
    }

    /// Build the client with the project's pool policy (rounds, cooldown,
    /// attempt budget). The policy is one type across every lane.
    #[cfg(test)]
    pub fn with_policy(api_urls: &[String], policy: diorama_anvil::PoolPolicy) -> Result<Self> {
        let pool = EndpointPool::new(api_urls, Scheme::Http, policy)?;
        Self::from_pool(pool, Duration::from_secs(10))
    }

    /// Build the client from the instance's attributed endpoints: the group's
    /// roles/chain id/weight survive into the pool, exactly as they do for the
    /// JSON-RPC source lanes.
    pub fn with_specs(
        specs: Vec<diorama_anvil::EndpointSpec>,
        policy: diorama_anvil::PoolPolicy,
        timeout: Duration,
    ) -> Result<Self> {
        let pool = EndpointPool::from_specs(specs, Scheme::Http, policy)?;
        Self::from_pool(pool, timeout)
    }

    fn from_pool(pool: EndpointPool, timeout: Duration) -> Result<Self> {
        let http = reqwest::Client::builder().timeout(timeout).build()?;
        let roles = pool.primary_roles().to_vec();
        Ok(Self { http, pool, roles })
    }

    /// The shared health/rotation pool, for `/metrics` and diagnostics.
    pub fn pool(&self) -> &EndpointPool {
        &self.pool
    }

    /// One typed info call over the pool. A method-level non-2xx answer is the
    /// venue's typed refusal and is returned immediately; an endpoint-level
    /// refusal is a fault, so the next endpoint is tried before the call
    /// fails.
    pub(crate) async fn info<T: DeserializeOwned>(&self, req: &InfoRequest) -> Result<T> {
        let attempt = InfoAttempt::<T> {
            api: self,
            req,
            marker: std::marker::PhantomData,
        };
        match self
            .pool
            .execute(
                &attempt,
                &self.roles.iter().map(String::as_str).collect::<Vec<_>>(),
            )
            .await
        {
            // A method-level refusal is returned by the attempt as `Served`:
            // it is the venue's answer, not an endpoint to fail over.
            Ok(served) => served.value,
            Err(PoolError::Exhausted { attempts, last }) => Err(Error::ApiExhausted {
                attempts,
                last: last.map(|error| error.to_string()).unwrap_or_default(),
            }),
            Err(PoolError::Cooling { retry_after_ms, .. }) => Err(Error::ApiCooling { retry_after_ms }),
        }
    }

    /// Forward a raw info body verbatim (the untouched-account passthrough:
    /// the venue's own answer, unparsed). A **method-level** refusal (400/422
    /// and the rest of the client-error class) is the venue's answer and is
    /// returned immediately: every endpoint would answer it the same way. An
    /// **endpoint-level** refusal (auth wall, wrong path, timeout, 429, 5xx)
    /// is failed over; if every endpoint refuses, the call returns a typed
    /// [`Error::ApiExhausted`], never the last non-2xx body as a success.
    pub async fn raw_info(&self, body: Vec<u8>) -> Result<reqwest::Response> {
        let attempt = RawAttempt {
            api: self,
            body: &body,
        };
        match self
            .pool
            .execute(
                &attempt,
                &self.roles.iter().map(String::as_str).collect::<Vec<_>>(),
            )
            .await
        {
            Ok(served) => Ok(served.value),
            Err(PoolError::Exhausted { attempts, last }) => Err(Error::ApiExhausted {
                attempts,
                last: last.map(|error| error.to_string()).unwrap_or_default(),
            }),
            Err(PoolError::Cooling { retry_after_ms, .. }) => Err(Error::ApiCooling { retry_after_ms }),
        }
    }

    async fn info_at<T: DeserializeOwned>(&self, base: &str, req: &InfoRequest) -> Result<T> {
        let resp = self
            .http
            .post(format!("{base}/info"))
            .json(req)
            .send()
            .await?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            // A method-level refusal is the venue's answer; every endpoint
            // would repeat it. Only endpoint-level faults fail over.
            return Err(if venue_method_refusal(status) {
                Error::ApiMethodRefusal {
                    status: status.as_u16(),
                    body: text,
                }
            } else {
                Error::ApiStatus {
                    status: status.as_u16(),
                    body: text,
                }
            });
        }
        serde_json::from_str(&text).map_err(|source| Error::Decode {
            what: "info response",
            source,
        })
    }

    async fn raw_at(&self, base: &str, body: &[u8]) -> Result<reqwest::Response> {
        Ok(self
            .http
            .post(format!("{base}/info"))
            .header(
                reqwest::header::CONTENT_TYPE,
                diorama_anvil::JSON_CONTENT_TYPE,
            )
            .body(body.to_vec())
            .send()
            .await?)
    }
}

/// One typed info call against one endpoint.
struct InfoAttempt<'a, T> {
    api: &'a RestClient,
    req: &'a InfoRequest,
    marker: std::marker::PhantomData<T>,
}

impl<T: DeserializeOwned> Attempt for InfoAttempt<'_, T> {
    type Output = Result<T, Error>;
    type Fault = Error;

    async fn attempt(&self, index: usize) -> AttemptOutcome<Result<T, Error>, Error> {
        let base = self.api.pool.url(index);
        match self.api.info_at(base, self.req).await {
            Ok(value) => AttemptOutcome::Served(Ok(value)),
            Err(fault @ Error::ApiMethodRefusal { .. }) => AttemptOutcome::Served(Err(fault)),
            Err(fault) => AttemptOutcome::Fault(fault),
        }
    }
}

/// One raw info body against one endpoint. A method-level client refusal is
/// the venue's answer (served); every other non-2xx status is a fault.
struct RawAttempt<'a> {
    api: &'a RestClient,
    body: &'a [u8],
}

impl Attempt for RawAttempt<'_> {
    type Output = reqwest::Response;
    type Fault = Error;

    async fn attempt(&self, index: usize) -> AttemptOutcome<reqwest::Response, Error> {
        let base = self.api.pool.url(index);
        match self.api.raw_at(base, self.body).await {
            Ok(resp) if resp.status().is_success() => AttemptOutcome::Served(resp),
            Ok(resp) if venue_method_refusal(resp.status()) => {
                // The venue understood the request and refused it. That is an
                // answer, not an endpoint fault: failing over would repeat it
                // at every endpoint.
                AttemptOutcome::Served(resp)
            }
            Ok(resp) => {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                AttemptOutcome::Fault(Error::ApiStatus {
                    status: status.as_u16(),
                    body: text,
                })
            }
            Err(error) => AttemptOutcome::Fault(error),
        }
    }
}

/// One heavy read (weight 20) of the follow schedule: the registry
/// (`perpDexs`, `spotMeta`), and per perp dex (`""` = the default dex) its
/// `metaAndAssetCtxs` and its `perpsAtOpenInterestCap`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Heavy {
    PerpDexs,
    SpotMeta,
    Ctxs(String),
    Caps(String),
}

/// A heavy read's state at the start of a pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Due {
    /// Never landed (the boot, a newly listed dex).
    Cold,
    /// A dex's contexts the socket left silent past one poll interval.
    Gap,
    /// Landed; refreshed by the rotation.
    Warm,
}

/// How many silent books a pass reads at once: 16 x 100 ms reads land in
/// two rounds, and the venue's weight, not this, is what the meter bounds.
const BOOK_READS_IN_FLIGHT: usize = 8;

/// The books a pass reads, oldest first: a book never read, then the stalest;
/// a fresh or scripted book is not read. Ties keep their order.
///
/// Decided 22 Dec 2026 (SIM, from audit G5 and a test deployment's follower logs: the
/// pass walked the configured order and stopped at the meter's first refusal,
/// so the books at the end of the list were the ones cut every pass:
/// para:BTCD 16 and para:OTHERS 11 of daloc's steady-state 'no fresh book'
/// WARNs). Read oldest first, a refusal cuts the books read most recently,
/// and every book is read within as many passes as the budget needs to cover
/// them. Rejected: a rotating start (a book's turn then depends on where the
/// rotation stands, not on its age); reading past a refusal (every l2Book
/// read weighs the same on one meter, so the next is refused too). Wrong if
/// some books must be read first whatever their age: then they get their own
/// share of the meter.
fn by_staleness(ages: Vec<(String, crate::feed::BookAge)>) -> Vec<String> {
    use crate::feed::BookAge;
    let mut due: Vec<(u64, String)> = ages
        .into_iter()
        .filter_map(|(coin, age)| match age {
            BookAge::Warming => Some((u64::MAX, coin)),
            BookAge::Stale(age) => Some((age, coin)),
            BookAge::Fresh | BookAge::Scripted => None,
        })
        .collect();
    due.sort_by_key(|(age, _)| std::cmp::Reverse(*age));
    due.into_iter().map(|(_, coin)| coin).collect()
}

/// The heavy reads a warm pass spends (see [`plan`]).
const HEAVY_PER_PASS: usize = 2;

/// The heavy reads of one pass, and the rotation's next cursor. Pure.
///
/// **The follow schedule.** Every listed dex is followed alike, configured
/// or not; nothing is loaded once and then served as current:
///
/// - a pass reads **every** listed builder dex's `allMids` (weight 2 each;
///   the socket pushes the default dex's and nothing for a named dex) and
///   the books and default mids the socket left silent (2 each);
/// - contexts stream on the socket for every live coin of every dex
///   (`crate::feed::relay`); the REST `metaAndAssetCtxs` of a dex is the
///   gap read when a live coin's context went silent past one interval
///   ([`Due::Gap`], the first slot) and otherwise the rotation's refresh of
///   the registry, the delisted coins' settlement contexts and new listings;
/// - every never-landed read is read at once (the meter bounds the boot);
///   then [`HEAVY_PER_PASS`] slots a pass: one gap, if any, then the
///   rotation over the registry, each dex's contexts and each dex's cap
///   list, so every heavy read is at most `ceil(n / 2)` passes old (n =
///   2 + 2 × dexes, 22 with the default and 10 builder dexes: 11 passes,
///   about 90 s at 8 s), and `n` passes while a gap holds the first slot.
///
/// Why not every heavy read every pass: at the venue's weights (20 each)
/// that is 2 + 2 × 11 = 24 reads, 480 a pass, 3,600 a minute at 8 s against
/// the 600 the unit reserves. Budget at the unit's cadence (8 s, 7.5 passes
/// a minute) with 10 builder dexes: 10 × 2 (mids) + 2 × 20 (heavy) = 60 a
/// pass, 450 a minute, leaving 150 a minute of the reserve for the silent
/// books and default mids; the reserve carries up to 20 builder dexes
/// (law `the_schedule_fits_the_units_reserve`). Falsifier: the follower's
/// recorded weight a minute past the reserve in steady state.
fn plan(items: &[(Heavy, Due)], cursor: usize) -> (Vec<Heavy>, usize) {
    let n = items.len();
    let mut out: Vec<Heavy> = items
        .iter()
        .filter(|(_, due)| *due == Due::Cold)
        .map(|(read, _)| read.clone())
        .collect();
    if n == 0 {
        return (out, 0);
    }
    let order = || (0..n).map(|i| (cursor + i) % n);
    let mut slots = Vec::with_capacity(HEAVY_PER_PASS);
    if let Some(i) = order().find(|&i| items[i].1 == Due::Gap) {
        slots.push(items[i].0.clone());
    }
    let mut advanced = 0;
    for i in order() {
        if slots.len() >= HEAVY_PER_PASS {
            break;
        }
        advanced += 1;
        if !slots.contains(&items[i].0) {
            slots.push(items[i].0.clone());
        }
    }
    for read in slots {
        if !out.contains(&read) {
            out.push(read);
        }
    }
    (out, (cursor + advanced) % n)
}

/// The REST poller: one pass every `interval`, each call budget-gated.
pub struct Poller {
    feed: Arc<MarketFeed>,
    api: RestClient,
    interval: Duration,
    /// The rotation's position in the heavy reads ([`plan`]).
    cursor: AtomicUsize,
}

impl Poller {
    pub fn new(feed: Arc<MarketFeed>, api: RestClient, interval: Duration) -> Self {
        Self {
            feed,
            api,
            interval,
            cursor: AtomicUsize::new(0),
        }
    }

    /// Run the poller forever (the sim's market-plane task).
    /// Passes start one interval apart, a pass longer than that starting the
    /// next at once (not an interval after it ends): a quiet book's
    /// observation is then about one interval old (C13).
    pub async fn run(self) {
        let mut passes = tokio::time::interval(self.interval);
        passes.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            passes.tick().await;
            self.pass().await;
        }
    }

    fn window_ms(&self) -> u64 {
        u64::try_from(self.interval.as_millis()).unwrap_or(u64::MAX)
    }

    /// One pass ([`plan`]): the heavy reads due, the books and default mids
    /// the socket left silent, every builder dex's mids. Failures are
    /// logged and counted, never fatal (the socket may be carrying the data).
    async fn pass(&self) {
        let (reads, next) = plan(&self.heavy_items(), self.cursor.load(Ordering::Relaxed));
        self.cursor.store(next, Ordering::Relaxed);
        for read in reads {
            match read {
                Heavy::PerpDexs => self.perp_dexs().await,
                Heavy::SpotMeta => self.spot_meta().await,
                Heavy::Ctxs(dex) => self.ctxs(&dex).await,
                Heavy::Caps(dex) => self.oi_caps(&dex).await,
            }
        }
        self.books().await;
        self.mids().await;
        self.dex_mids().await;
        self.feed.publish_metrics(crate::now_ms());
    }

    /// The heavy reads in rotation order, each with its state now: the
    /// registry, then per dex (the default first, then every dex the
    /// configured markets name or `perpDexs` lists) its contexts and caps.
    fn heavy_items(&self) -> Vec<(Heavy, Due)> {
        let now = crate::now_ms();
        let warm = |known: bool| if known { Due::Warm } else { Due::Cold };
        let mut items = vec![
            (Heavy::PerpDexs, warm(self.feed.perp_dexs_known())),
            (Heavy::SpotMeta, warm(self.feed.spot_meta_known())),
        ];
        let dexes = std::iter::once(String::new())
            .chain(self.feed.dex_poll_targets().into_iter().map(|(dex, _)| dex));
        for dex in dexes {
            let ctxs = if self.feed.meta_of(&dex).is_none() {
                Due::Cold
            } else if self.feed.ctx_gap(&dex, now, self.window_ms()) {
                Due::Gap
            } else {
                Due::Warm
            };
            let caps = warm(self.feed.oi_caps_known(&dex));
            items.push((Heavy::Ctxs(dex.clone()), ctxs));
            items.push((Heavy::Caps(dex), caps));
        }
        items
    }

    /// `perpDexs`: the venue's dex list in its own order (`[0]` is the
    /// default dex, `null`). It is the **only** source of the HIP-3 asset
    /// index's dex positions — the configured markets name their dex, but the
    /// index `a` encodes the upstream list position, not the config's order.
    async fn perp_dexs(&self) {
        let req = InfoRequest::PerpDexs;
        if !self.gated(&req) {
            return;
        }
        match self
            .api
            .info::<Vec<Option<crate::wire::PerpDex>>>(&req)
            .await
        {
            Ok(dexs) => self.feed.put_perp_dexs(dexs),
            Err(e) => self.rest_fault("perpDexs", &e),
        }
    }

    /// `perpsAtOpenInterestCap` of one dex (`""` = the default dex): the
    /// venue's at-cap list (the lane refuses OI-increasing orders on a capped
    /// coin). The read takes one dex at a time (an unlisted dex and
    /// `ALL_DEXS` answer 500). Every listed dex is read, configured or not: an
    /// order on a market of an unconfigured dex must not be refused for
    /// missing caps (measured 2026-11-21: `para:SMH` answered "open-interest
    /// caps are not known yet" with its meta loaded and its book served).
    async fn oi_caps(&self, dex: &str) {
        let req = InfoRequest::PerpsAtOpenInterestCap {
            dex: (!dex.is_empty()).then(|| dex.to_string()),
        };
        if !self.gated(&req) {
            return;
        }
        match self.api.info::<Vec<String>>(&req).await {
            Ok(caps) => self.feed.put_oi_caps_of(dex, caps),
            Err(e) => self.rest_fault("perpsAtOpenInterestCap", &e),
        }
    }

    async fn spot_meta(&self) {
        let req = InfoRequest::SpotMeta;
        if !self.gated(&req) {
            return;
        }
        match self.api.info::<crate::wire::SpotMeta>(&req).await {
            Ok(spot) => self.feed.put_spot_meta(spot),
            Err(e) => self.rest_fault("spotMeta", &e),
        }
    }

    /// `metaAndAssetCtxs` of one dex (`""` = the default dex): its universe
    /// and every coin's context. The venue serves and trades the whole
    /// advertised dex list; a coin of an unconfigured dex must resolve as
    /// listed (its books then fetch on demand), never as the unknown-coin
    /// shape.
    async fn ctxs(&self, dex: &str) {
        let req = InfoRequest::MetaAndAssetCtxs {
            dex: (!dex.is_empty()).then(|| dex.to_string()),
        };
        if !self.gated(&req) {
            return;
        }
        match self.api.info::<MetaAndAssetCtxs>(&req).await {
            Ok(MetaAndAssetCtxs(meta, ctxs)) if dex.is_empty() => {
                let now = crate::now_ms();
                // The ctxs array is positionally aligned with the universe.
                for (asset, ctx) in meta.universe.iter().zip(ctxs) {
                    self.feed.put_ctx(asset.name.clone(), ctx, now);
                }
                self.feed.put_meta(meta, now);
            }
            Ok(MetaAndAssetCtxs(meta, ctxs)) => {
                self.feed.put_dex_ctxs(dex, meta, ctxs, crate::now_ms());
            }
            Err(e) => self.rest_fault("metaAndAssetCtxs", &e),
        }
    }

    /// The books the socket left silent past one interval, read together
    /// ([`BOOK_READS_IN_FLIGHT`] at a time), each admitted by the meter first.
    ///
    /// Decided 21 Dec 2026 (DIORPC C13, ORCH; a test deployment: the venue's `l2` channel
    /// sends nothing for an unchanged book, so about 90 of the 180 configured
    /// books were silent, and read one after another they took about 23 s a
    /// pass; with the 8 s sleep after it, para:BTCD was observed every 31 s and
    /// daloc aged it out). Rejected: the serial read (a quiet book's age grows
    /// with the number of quiet books); treating a silent stream as current (it
    /// cannot tell an unchanged book from a dead subscription, `feed::ws`). The
    /// meter still bounds the weight; a refused read ends the pass's reads as
    /// before. Wrong if the venue's weight a minute, not the read's latency,
    /// is what holds a quiet book back: then the meter's share is the limit.
    async fn books(&self) {
        let now = crate::now_ms();
        let window = self.window_ms();
        // The configured set is always served; the relay's wanted coins (a
        // held position, a resting order, a downstream subscription) join it
        // so a coin outside the config never idles stale while it is used.
        let mut coins: Vec<String> = self.feed.book_coins().cloned().collect();
        for coin in self.feed.wanted_coins(now) {
            if !coins.contains(&coin) {
                coins.push(coin);
            }
        }
        // WSS primary, REST gap reconciliation: a book the socket updated
        // within one poll interval is not re-read; a scripted book owns the
        // coin and is never polled; the rest are read oldest first.
        let ages = coins.into_iter().map(|coin| {
            let age = self.feed.book_age(&coin, now, window);
            (coin, age)
        });
        let mut reads = Vec::new();
        for coin in by_staleness(ages.collect()) {
            let req = InfoRequest::L2Book {
                coin,
                n_sig_figs: None,
                mantissa: None,
            };
            // each read is admitted by the meter before it is sent; the first
            // it refuses ends this pass's book reads
            if !self.gated(&req) {
                break;
            }
            reads.push(req);
        }
        futures_util::stream::iter(reads)
            .for_each_concurrent(BOOK_READS_IN_FLIGHT, |req| async move {
                match self.api.info::<L2Book>(&req).await {
                    Ok(book) => self.feed.put_book(book, crate::now_ms()),
                    Err(e) => self.rest_fault("l2Book", &e),
                }
            })
            .await;
    }

    async fn mids(&self) {
        let now = crate::now_ms();
        if self
            .feed
            .mids_age_ms(now)
            .is_some_and(|age| age <= self.window_ms())
        {
            return;
        }
        let req = InfoRequest::AllMids { dex: None };
        if !self.gated(&req) {
            return;
        }
        match self.api.info::<crate::wire::AllMids>(&req).await {
            Ok(mids) => self.feed.put_mids(mids.0, crate::now_ms()),
            Err(e) => self.rest_fault("allMids", &e),
        }
    }

    /// Every listed builder dex's `allMids`, every pass ([`plan`]): the venue
    /// answers it per dex (`xyz:COIN` keys; the default answer carries none)
    /// and pushes nothing for a named dex on the socket (an acked, silent
    /// subscription), so this read is the only source of a builder dex's
    /// mids.
    async fn dex_mids(&self) {
        for (dex, _) in self.feed.dex_poll_targets() {
            let req = InfoRequest::AllMids {
                dex: Some(dex.clone()),
            };
            if !self.gated(&req) {
                return;
            }
            match self.api.info::<Option<crate::wire::AllMids>>(&req).await {
                Ok(Some(mids)) => self.feed.put_dex_mids(&dex, mids.0, crate::now_ms()),
                // The venue's 200 `null`: it no longer lists the dex.
                Ok(None) => tracing::debug!(dex = %dex, "allMids(dex) answered null"),
                Err(e) => self.rest_fault("allMids(dex)", &e),
            }
        }
    }

    /// Spend `req`'s weight in the venue's table ([`InfoRequest::weight`])
    /// or skip (backpressure; counted).
    fn gated(&self, req: &InfoRequest) -> bool {
        if self.feed.meter.try_rest(
            req.weight(),
            diorama_market::meter::Class::Follow,
            crate::now_ms(),
        ) {
            return true;
        }
        self.feed.metrics.inc_budget_skips();
        false
    }

    fn rest_fault(&self, what: &'static str, e: &Error) {
        self.feed.metrics.inc_rest_errors();
        tracing::warn!(call = what, error = %e, "market REST poll failed");
    }
}

#[cfg(test)]
mod tests {
    use super::{
        by_staleness, plan, venue_method_refusal, Due, Heavy, Poller, RestClient, HEAVY_PER_PASS,
    };
    use crate::feed::limits::weight::{HEAVY, LIGHT};
    use crate::feed::MarketFeed;
    use reqwest::StatusCode;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn items(dexes: &[&str], due: impl Fn(&Heavy) -> Due) -> Vec<(Heavy, Due)> {
        let mut reads = vec![Heavy::PerpDexs, Heavy::SpotMeta];
        for dex in dexes {
            reads.push(Heavy::Ctxs((*dex).into()));
            reads.push(Heavy::Caps((*dex).into()));
        }
        reads
            .into_iter()
            .map(|read| (read.clone(), due(&read)))
            .collect()
    }

    /// Law: every never-landed heavy read is read at once; a warm pass reads
    /// exactly two, a context gap first, and the rotation reaches every read
    /// within ceil(n / 2) warm passes (n while a gap holds the first slot).
    #[test]
    fn the_schedule_reads_the_cold_at_once_and_rotates_the_rest() {
        let dexes = ["", "xyz", "flx"];
        let cold = items(&dexes, |read| match read {
            Heavy::Ctxs(dex) if dex == "flx" => Due::Cold,
            _ => Due::Warm,
        });
        let (reads, next) = plan(&cold, 0);
        assert_eq!(
            reads,
            [Heavy::Ctxs("flx".into()), Heavy::PerpDexs, Heavy::SpotMeta]
        );
        assert_eq!(next, 2);

        let warm = items(&dexes, |_| Due::Warm);
        let (mut cursor, mut seen) = (0, Vec::new());
        for _ in 0..warm.len().div_ceil(HEAVY_PER_PASS) {
            let (reads, next) = plan(&warm, cursor);
            assert_eq!(reads.len(), HEAVY_PER_PASS);
            seen.extend(reads);
            cursor = next;
        }
        assert!(
            warm.iter().all(|(read, _)| seen.contains(read)),
            "one rotation reads every read"
        );

        let gap = items(&dexes, |read| match read {
            Heavy::Ctxs(dex) if dex == "xyz" => Due::Gap,
            _ => Due::Warm,
        });
        let (reads, next) = plan(&gap, 0);
        assert_eq!(reads, [Heavy::Ctxs("xyz".into()), Heavy::PerpDexs]);
        assert_eq!(next, 1, "the rotation still advances");
    }

    /// Law: the schedule fits the unit's reserve at the unit's cadence: ten
    /// builder dexes' mids (2 each) and two heavy reads (20 each) a pass,
    /// 7.5 passes a minute at 8 s, is 450 of the 600 reserved; the reserve
    /// carries up to 20 builder dexes.
    #[test]
    fn the_schedule_fits_the_units_reserve() {
        let unit = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../config/units/hyperliquid/unit.toml");
        let source = diorama_config::Unit::inspect(&unit)
            .unwrap()
            .0
            .venue
            .unwrap()
            .source;
        let per_minute = |dexes: u64| {
            (dexes * LIGHT + HEAVY_PER_PASS as u64 * HEAVY) * 60_000 / source.poll_interval_ms
        };
        assert_eq!(
            (source.poll_interval_ms, source.reserve_per_minute),
            (8_000, 600)
        );
        assert_eq!(
            per_minute(10),
            450,
            "the 10 builder dexes perpDexs listed 2026-12-13"
        );
        assert!(per_minute(20) <= source.reserve_per_minute);
        assert!(per_minute(21) > source.reserve_per_minute);
    }

    /// A venue stub recording every `/info` body: `allMids` answers `{}`,
    /// every other read the venue's 422 (one attempt, no failover).
    async fn stub_venue() -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
        use axum::response::IntoResponse;
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let seen = bodies.clone();
        let venue = axum::Router::new().route(
            "/info",
            axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let seen = seen.clone();
                async move {
                    let mids = body["type"] == "allMids";
                    seen.lock().unwrap().push(body);
                    if mids {
                        axum::Json(serde_json::json!({})).into_response()
                    } else {
                        StatusCode::UNPROCESSABLE_ENTITY.into_response()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, venue).await });
        (url, bodies)
    }

    /// A feed with every heavy read landed and fresh: the default dex and two
    /// builder dexes, none configured.
    fn warm_feed() -> Arc<MarketFeed> {
        let feed = Arc::new(MarketFeed::memory(Vec::new()));
        let now = crate::now_ms();
        let dex = |name: &str| crate::wire::PerpDex {
            name: name.into(),
            full_name: String::new(),
            deployer: alloy_primitives::Address::ZERO,
            oracle_updater: None,
            fee_recipient: None,
            asset_to_streaming_oi_cap: Vec::new(),
            asset_to_funding_clamp: Vec::new(),
            asset_to_funding_interest_rate: Vec::new(),
            asset_to_funding_multiplier: Vec::new(),
            sub_deployers: Vec::new(),
        };
        feed.put_perp_dexs(vec![None, Some(dex("xyz")), Some(dex("flx"))]);
        feed.put_spot_meta(crate::wire::SpotMeta {
            tokens: Vec::new(),
            universe: Vec::new(),
        });
        feed.put_meta(crate::sim::meta_of(&[("BTC", 40)]), now);
        feed.put_dex_meta("xyz".into(), crate::sim::meta_of(&[("xyz:A", 10)]), now);
        feed.put_dex_meta("flx".into(), crate::sim::meta_of(&[("flx:B", 10)]), now);
        for (coin, dex) in [("BTC", ""), ("xyz:A", "xyz"), ("flx:B", "flx")] {
            feed.put_ctx(coin.into(), crate::wire::test_ctx("1", "1"), now);
            feed.put_oi_caps_of(dex, Vec::new());
        }
        feed.put_mids(
            [("BTC".to_string(), rust_decimal::Decimal::ONE)].into(),
            now,
        );
        feed
    }

    /// Law: a warm pass reads every listed builder dex's `allMids`, configured
    /// or not, and exactly two heavy reads, each charged its weight; the next
    /// pass reads the next two.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_warm_pass_reads_every_dexs_mids_and_two_heavy_reads() {
        let (url, bodies) = stub_venue().await;
        let feed = warm_feed();
        let api = RestClient::new(&[url]).unwrap();
        let poller = Poller::new(feed.clone(), api, Duration::from_secs(60));

        poller.pass().await;
        let first: Vec<serde_json::Value> = std::mem::take(&mut *bodies.lock().unwrap());
        let kinds: Vec<(&str, &str)> = first
            .iter()
            .map(|b| (b["type"].as_str().unwrap(), b["dex"].as_str().unwrap_or("")))
            .collect();
        assert_eq!(
            kinds,
            [
                ("perpDexs", ""),
                ("spotMeta", ""),
                ("allMids", "xyz"),
                ("allMids", "flx")
            ]
        );
        assert_eq!(feed.meter.rest_used(crate::now_ms()), 2 * HEAVY + 2 * LIGHT);

        poller.pass().await;
        let second = std::mem::take(&mut *bodies.lock().unwrap());
        let heavy: Vec<&str> = second
            .iter()
            .filter_map(|b| b["type"].as_str())
            .filter(|t| *t != "allMids")
            .collect();
        assert_eq!(
            heavy,
            ["metaAndAssetCtxs", "perpsAtOpenInterestCap"],
            "the default dex's, next in the rotation"
        );
        assert_eq!(second.len(), 4);
    }

    /// Law (C13, 21 Dec 2026): a pass re-reads its silent books together, not
    /// one after another, so a quiet book's observation is about one interval
    /// old however many books are quiet. Sixteen configured books, none fresh,
    /// a venue answering each `l2Book` after 100 ms: the pass reads every one
    /// within 800 ms (the bound in flight is 8: two rounds), and each is held.
    /// Mutation: the serial read (before C13) takes 16 x 100 ms = 1.6 s, and on
    /// A test deployment renewed para:BTCD's book every 31 s (8 s + about 90 quiet books).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_pass_reads_its_silent_books_together() {
        use axum::response::IntoResponse;
        let venue = axum::Router::new().route(
            "/info",
            axum::routing::post(|axum::Json(body): axum::Json<serde_json::Value>| async move {
                if body["type"] != "l2Book" {
                    return StatusCode::UNPROCESSABLE_ENTITY.into_response();
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                let coin = body["coin"].as_str().unwrap_or_default().to_string();
                axum::Json(serde_json::json!({"coin": coin, "time": crate::now_ms(), "levels": [[], []]}))
                    .into_response()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, venue).await });
        let coins: Vec<String> = (0..16).map(|i| format!("C{i}")).collect();
        let feed = Arc::new(MarketFeed::memory(coins.clone()));
        let poller = Poller::new(feed.clone(), RestClient::new(&[url]).unwrap(), Duration::from_secs(8));

        let started = std::time::Instant::now();
        poller.books().await;
        let took = started.elapsed();
        let now = crate::now_ms();
        let held = coins.iter().filter(|c| feed.book(c, now).is_some()).count();
        assert_eq!(held, 16, "every silent book read");
        assert!(took < Duration::from_millis(800), "read together: {took:?}");
    }

    /// Law (audit G5; a test deployment's follower logs: para:BTCD and para:OTHERS, the
    /// list's last books, were cut every pass by the meter's first refusal):
    /// six books silent on the socket, a meter that admits two reads a pass;
    /// in three passes every book is read once, oldest first. Mutation: the
    /// configured order (the pass before) reads the first two books every pass
    /// and the last four never.
    #[test]
    fn a_budget_refusal_never_cuts_the_same_books_every_pass() {
        use crate::feed::BookAge;
        let coins = ["BTC", "ETH", "xyz:GOLD", "para:TOTAL2", "para:OTHERS", "para:BTCD"];
        let mut read_at: Vec<Option<u64>> = vec![None; coins.len()];
        let mut reads = vec![0u32; coins.len()];
        for pass in 0..3u64 {
            let now = 10_000 + pass * 1_000;
            let ages = coins.iter().zip(&read_at).map(|(coin, at)| {
                let age = at.map_or(BookAge::Warming, |at| BookAge::Stale(now - at));
                ((*coin).to_owned(), age)
            });
            for coin in by_staleness(ages.collect()).into_iter().take(2) {
                let i = coins.iter().position(|c| *c == coin).unwrap();
                read_at[i] = Some(now);
                reads[i] += 1;
            }
        }
        assert_eq!(reads, vec![1; 6], "every book read once in three passes");
        let ages = vec![
            ("a".to_owned(), BookAge::Fresh),
            ("b".to_owned(), BookAge::Stale(5)),
            ("c".to_owned(), BookAge::Scripted),
            ("d".to_owned(), BookAge::Stale(9)),
            ("e".to_owned(), BookAge::Warming),
        ];
        let order = by_staleness(ages);
        assert_eq!(order, vec!["e", "d", "b"], "never read, then the stalest; not fresh or scripted");
    }

    /// A bad request is the venue's answer; an endpoint wall is a failover.
    /// This is the boundary the old `raw_info` collapsed: it retried every
    /// non-2xx and then returned the last body as `Ok`, so an outage could
    /// masquerade as a valid venue answer.
    #[test]
    fn a_method_refusal_is_not_an_endpoint_fault() {
        assert!(venue_method_refusal(StatusCode::BAD_REQUEST));
        assert!(venue_method_refusal(StatusCode::UNPROCESSABLE_ENTITY));
        assert!(!venue_method_refusal(StatusCode::UNAUTHORIZED));
        assert!(!venue_method_refusal(StatusCode::FORBIDDEN));
        assert!(!venue_method_refusal(StatusCode::NOT_FOUND));
        assert!(!venue_method_refusal(StatusCode::REQUEST_TIMEOUT));
        assert!(!venue_method_refusal(StatusCode::PAYLOAD_TOO_LARGE));
        assert!(!venue_method_refusal(StatusCode::TOO_MANY_REQUESTS));
        assert!(!venue_method_refusal(StatusCode::BAD_GATEWAY));
        assert!(!venue_method_refusal(StatusCode::OK));
    }
}
