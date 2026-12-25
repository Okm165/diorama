//! The venue's websocket lane (the sim serves "info + WS" on its info port):
//! the channels a consumer subscribes (`api/surface_tests.rs`): the market
//! channels `activeAssetCtx` and `bbo`, and the account channels
//! `allDexsClearinghouseState`, `spotState`, `userEvents` and
//! `userNonFundingLedgerUpdates` (daloc's HL-ROTATION reads an account off
//! them). All are fed from the same composed
//! cache and account plane the REST reads serve, so a subscriber never sees a
//! different mark, book or account than `/info` does.
//!
//! Protocol (`feed::ws`'s vocabulary, the client's own): the client subscribes
//! with `{"method":"subscribe","subscription":{"type":…}}`, the server acks
//! with a `subscriptionResponse` frame and pushes `{"channel":…,"data":…}`
//! while the subscription is live. `bbo` is pushed on the first read and
//! again only when the touch changes; `activeAssetCtx` when the context
//! changes and, unchanged, about once a second while the mirror's observation
//! of it is current ([`CTX_EVERY_MS`]). `{"method":"ping"}` answers
//! `{"channel":"pong"}`. Any other channel is the venue's parse error, and an
//! unknown coin its `error` frame — never silence.
//!
//! The account channels ride the session's tick, not the market's change
//! signal: `allDexsClearinghouseState` and `spotState` push the account's whole
//! state at subscribe and then once every [`ACCOUNT_EVERY_MS`] (on one grid,
//! so every account channel of a session pushes in the same tick, channel
//! by channel: every `allDexsClearinghouseState` first, then every
//! `spotState`, as the venue orders them); `userEvents` (channel `user`) pushes only what happened after the
//! subscribe (new fills, each new funding payment);
//! `userNonFundingLedgerUpdates` pushes the account's ledger rows as an
//! `isSnapshot: true` frame at subscribe and then only rows added since. An
//! address the sim never touched is served the venue's empty shapes, never
//! refused.
//!
//! Books are on demand through the feed's one-shot read
//! ([`MarketFeed::ensure_book`]): a coin subscription warms its book before
//! admission.
use super::ApiState;
use crate::sim::{LedgerRows as _, Sim};
use crate::wire::{AssetCtx, ClearinghouseState};
use alloy_primitives::Address;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::State;
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// One subscription the sim serves, in the real venue's vocabulary. The ack
/// echoes the subscription as the real venue does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub(crate) enum Subscription {
    #[serde(rename = "activeAssetCtx")]
    ActiveAssetCtx { coin: String },
    /// The best bid and ask of a coin's book, pushed when either changes.
    #[serde(rename = "bbo")]
    Bbo { coin: String },
    /// The account's state on every perp dex (`[[dex, state], ...]`).
    /// Consumer: daloc's HL-ROTATION (MKT's design, 25 Dec 2026).
    #[serde(rename = "allDexsClearinghouseState")]
    AllDexsClearinghouseState { user: Address },
    /// The account's spot balances (`{user, spotState}`); the ack echoes
    /// `ignorePortfolioMargin: false` (measured on mainnet, 25 Dec 2026 17:09Z).
    /// Consumer: daloc's HL-ROTATION.
    #[serde(rename = "spotState")]
    SpotState {
        user: Address,
        #[serde(rename = "ignorePortfolioMargin", default)]
        ignore_portfolio_margin: bool,
    },
    /// The account's fills and funding payments as they happen (pushed on
    /// channel `user`). Consumer: daloc's HL-ROTATION.
    #[serde(rename = "userEvents")]
    UserEvents { user: Address },
    /// The account's fills: a snapshot, then each new fill (`{isSnapshot,
    /// user, fills}`); the ack echoes `aggregateByTime: false` (measured on
    /// mainnet, MKT 25 Dec 2026 17:2xZ). Consumer: daloc's HL-ROTATION.
    #[serde(rename = "userFills")]
    UserFills {
        user: Address,
        #[serde(rename = "aggregateByTime", default)]
        aggregate_by_time: bool,
    },
    /// The account's funding payments: a snapshot, then each new payment
    /// (`{isSnapshot, user, fundings}`). Consumer: daloc's HL-ROTATION.
    #[serde(rename = "userFundings")]
    UserFundings { user: Address },
    /// The account's ledger rows other than funding (transfers, deposits,
    /// withdrawals, liquidations): a snapshot, then each new row. Consumer:
    /// daloc's HL-ROTATION.
    #[serde(rename = "userNonFundingLedgerUpdates")]
    UserNonFundingLedgerUpdates { user: Address },
}

impl Subscription {
    /// The coin whose book the subscription reads, if any (the session warms
    /// it through [`MarketFeed::ensure_book`] before admission).
    fn coin(&self) -> Option<&str> {
        match self {
            Subscription::ActiveAssetCtx { coin } | Subscription::Bbo { coin } => Some(coin),
            Subscription::AllDexsClearinghouseState { .. }
            | Subscription::SpotState { .. }
            | Subscription::UserEvents { .. }
            | Subscription::UserFills { .. }
            | Subscription::UserFundings { .. }
            | Subscription::UserNonFundingLedgerUpdates { .. } => None,
        }
    }

    /// The account a user channel reads, if any (the cap counts these:
    /// [`MAX_USERS`]).
    fn user(&self) -> Option<Address> {
        match self {
            Subscription::AllDexsClearinghouseState { user }
            | Subscription::SpotState { user, .. }
            | Subscription::UserEvents { user }
            | Subscription::UserFills { user, .. }
            | Subscription::UserFundings { user }
            | Subscription::UserNonFundingLedgerUpdates { user } => Some(*user),
            Subscription::ActiveAssetCtx { .. } | Subscription::Bbo { .. } => None,
        }
    }

    /// Where the subscription's frames go in one tick: the venue pushes every
    /// user's `allDexsClearinghouseState`, then every user's `spotState`
    /// (measured on mainnet 25 Dec 2026 17:09Z, four ticks alike: allDexs r1,
    /// allDexs r2, spot r1, spot r2), then the rest (event channels, order
    /// not measured), each in subscription order.
    fn rank(&self) -> u8 {
        match self {
            Subscription::AllDexsClearinghouseState { .. } => 0,
            Subscription::SpotState { .. } => 1,
            _ => 2,
        }
    }

    /// Whether the subscription rides the market's change signal; the
    /// account channels stay on the session's tick.
    fn is_market(&self) -> bool {
        self.coin().is_some()
    }
}

/// One client request (the client's `Subscribe`/`Ping` shapes, plus
/// `unsubscribe`: the venue's own method set).
#[derive(Debug, Deserialize)]
#[serde(tag = "method", rename_all = "lowercase")]
pub(crate) enum WsRequest {
    Subscribe { subscription: Subscription },
    Unsubscribe { subscription: Subscription },
    Ping,
}

/// One server frame. The shapes mirror `feed::ws`'s parse types; the
/// round-trip test parses every variant back through the client's own parser.
#[derive(Debug, Serialize)]
#[serde(tag = "channel")]
pub(crate) enum WsPush {
    #[serde(rename = "activeAssetCtx")]
    ActiveAssetCtx { data: CtxData },
    #[serde(rename = "bbo")]
    Bbo { data: serde_json::Value },
    #[serde(rename = "allDexsClearinghouseState")]
    AllDexsClearinghouseState { data: AllDexsData },
    #[serde(rename = "spotState")]
    SpotState { data: SpotStateData },
    /// The `userEvents` subscription's frames (the venue's channel is `user`).
    #[serde(rename = "user")]
    UserEvent { data: serde_json::Value },
    #[serde(rename = "userNonFundingLedgerUpdates")]
    LedgerUpdates { data: LedgerData },
    #[serde(rename = "userFills")]
    UserFills { data: FillsData },
    #[serde(rename = "userFundings")]
    UserFundings { data: FundingsData },
    #[serde(rename = "subscriptionResponse")]
    SubscriptionResponse { data: SubscriptionAck },
    #[serde(rename = "pong")]
    Pong,
    #[serde(rename = "error")]
    Error { data: String },
}

#[derive(Debug, Serialize)]
pub(crate) struct CtxData {
    coin: String,
    ctx: AssetCtx,
}

/// The `allDexsClearinghouseState` payload: `{user, clearinghouseStates}`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AllDexsData {
    user: Address,
    clearinghouse_states: Vec<(String, ClearinghouseState)>,
}

/// The `spotState` payload: `{user, spotState: {balances}}` (the WS shape
/// omits the REST read's `tokenToAvailableAfterMaintenance`; measured).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SpotStateData {
    user: Address,
    spot_state: SpotBalances,
}

/// The `userNonFundingLedgerUpdates` payload: `{isSnapshot, user,
/// nonFundingLedgerUpdates: [{time, hash, delta}, ...]}`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LedgerData {
    is_snapshot: bool,
    user: Address,
    non_funding_ledger_updates: Vec<diorama_market::engine::LedgerUpdate>,
}

/// The `userFills` payload: `{isSnapshot, user, fills}`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FillsData {
    is_snapshot: bool,
    user: Address,
    fills: Vec<diorama_market::engine::ledger::UserFill>,
}

/// The `userFundings` payload: `{isSnapshot, user, fundings}`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FundingsData {
    is_snapshot: bool,
    user: Address,
    fundings: Vec<diorama_market::engine::ledger::UserFunding>,
}

#[derive(Debug, Serialize)]
pub(crate) struct SpotBalances {
    balances: Vec<crate::wire::SpotBalance>,
}

#[derive(Debug, Serialize)]
pub(crate) struct SubscriptionAck {
    method: &'static str,
    subscription: Subscription,
}

/// `GET /ws` (upgrade): one session per subscriber.
pub async fn ws(
    State(state): State<Arc<ApiState>>,
    upgrade: WebSocketUpgrade,
) -> impl IntoResponse {
    let sessions = state.sessions.clone();
    upgrade.on_upgrade(move |socket| diorama_follow::serve::session(state, socket, sessions))
}

/// Hyperliquid's channels on the served session both sims share
/// (`diorama_follow::serve`): no greeting, the account automaton's tick, the
/// feed's change signal coalesced over the venue's 25 ms, a coin's book
/// warmed before its subscription is admitted. The market channels ride the
/// change signal; the account channels the tick.
impl diorama_follow::serve::Served for ApiState {
    type Live = Live;

    fn greeting(&self) -> Option<String> {
        None
    }

    fn push_every(&self) -> std::time::Duration {
        self.push_interval
    }

    fn coalesce(&self) -> std::time::Duration {
        MARKET_COALESCE
    }

    fn send_within(&self) -> std::time::Duration {
        SEND_WITHIN
    }

    fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.feed.subscribe_changes()
    }

    fn warm(&self, text: &str) -> impl std::future::Future<Output = ()> + Send {
        warm(text, self)
    }

    fn request(&self, text: &str, subs: &mut Vec<Live>) -> Option<String> {
        serde_json::to_string(&request_reply(text, subs, self)).ok()
    }

    fn pushes(&self, live: &mut Live, now_ms: u64) -> Vec<String> {
        pushes(live, self, now_ms)
    }

    fn is_market(&self, live: &Live) -> bool {
        live.sub.is_market()
    }

    fn rank(&self, live: &Live) -> u8 {
        live.sub.rank()
    }
}

/// What a live subscription remembers between pushes.
enum Mem {
    /// `activeAssetCtx`: the last frame sent and when (see [`CTX_EVERY_MS`]).
    Ctx(Option<String>, u64),
    /// The last best bid/ask pushed.
    Bbo(Option<serde_json::Value>),
    /// An account channel that pushes its whole state once a grid window
    /// ([`ACCOUNT_EVERY_MS`]): when it last pushed (`None` before the
    /// snapshot).
    Whole(Option<u64>),
    /// `userEvents`: the newest fill id and funding `(time, coin)` already
    /// seen (`None` until primed at the first push).
    Events(Option<(u64, (u64, String))>),
    /// `userNonFundingLedgerUpdates`: how many of the account's rows (oldest
    /// first, append-only) were already pushed (`None` before the snapshot).
    Ledger(Option<usize>),
    /// `userFills` / `userFundings`: how many of the account's rows (oldest
    /// first, append-only) were already pushed (`None` before the snapshot).
    Stream(Option<usize>),
}

/// One live subscription and what it remembers.
pub struct Live {
    sub: Subscription,
    mem: Mem,
    /// The upstream relay lease: the coin's book stays wanted while this
    /// subscription lives (dropped on unsubscribe or disconnect).
    _lease: Option<crate::feed::relay::Lease>,
}

/// Warm one subscribe request's coin: the feed's one-shot on-demand read, so
/// a book that has not landed yet is fetched before the subscription is
/// admitted. The fork's relay keeps the stream live after the first read;
/// this is the gap fill until then.
async fn warm(text: &str, state: &ApiState) {
    if let Ok(WsRequest::Subscribe { subscription }) = serde_json::from_str(text) {
        if let Some(coin) = subscription.coin() {
            let _ = state.feed.ensure_book(coin).await;
        }
    }
}

/// The coalescing window for a market change burst (the venue's own cadence).
const MARKET_COALESCE: std::time::Duration = std::time::Duration::from_millis(25);

/// How long one frame's write may take before a reader that does not keep up
/// is given up on. A simulation assumption: the venue publishes no bound for
/// a slow reader (its WebSocket pages, read 2026-12-13), so this is the sim's
/// own, five account ticks, long enough that a reader merely late is kept
/// and short enough that one that never reads releases its subscriptions.
/// Falsifier: the venue stating or showing its own.
const SEND_WITHIN: std::time::Duration = std::time::Duration::from_secs(5);

/// The venue's answer to a request it cannot parse: the request text echoed.
fn parse_error(text: &str) -> WsPush {
    WsPush::Error {
        data: format!("Error parsing JSON into valid websocket request: {text}"),
    }
}

/// One request's answer: the ack or the error, or the pong. A subscription is
/// added at most once and removed at most once: the venue answers a repeat of
/// either with an error frame naming the subscription, not an ack.
pub(super) fn request_reply(text: &str, subs: &mut Vec<Live>, state: &ApiState) -> WsPush {
    let Ok(request) = serde_json::from_str::<WsRequest>(text) else {
        return parse_error(text);
    };
    match request {
        WsRequest::Ping => WsPush::Pong,
        WsRequest::Subscribe { subscription } => {
            let named = subscription_json(&subscription);
            if subs.iter().any(|live| subscription_json(&live.sub) == named) {
                return WsPush::Error {
                    data: format!("Already subscribed: {named}"),
                };
            }
            if let Some(user) = subscription.user() {
                if tracks_too_many(subs, user) {
                    return WsPush::Error { data: TOO_MANY_USERS.to_string() };
                }
            }
            let mem = match admit(&subscription, state) {
                Ok(mem) => mem,
                Err(Refusal::Invalid) => {
                    return WsPush::Error {
                        data: format!("Invalid subscription {named}"),
                    };
                }
                Err(Refusal::Named(reason)) => return WsPush::Error { data: reason },
            };
            // The coin's book was warmed before admission (the session's
            // `warm`); the subscription now holds the relay lease, so the
            // upstream stream stays on it while this client wants it.
            let lease = subscription.coin().and_then(|coin| state.feed.lease_coin(coin));
            subs.push(Live {
                sub: subscription.clone(),
                mem,
                _lease: lease,
            });
            ack("subscribe", subscription)
        }
        WsRequest::Unsubscribe { subscription } => {
            let before = subs.len();
            let named = subscription_json(&subscription);
            subs.retain(|live| subscription_json(&live.sub) != named);
            if subs.len() == before {
                return WsPush::Error {
                    data: format!("Already unsubscribed: {named}"),
                };
            }
            ack("unsubscribe", subscription)
        }
    }
}

/// How many distinct users one connection's user channels may track:
/// measured on mainnet (25 Dec 2026 17:00-17:06Z, read-only, random
/// addresses, 6 runs): 14 are acked and pushed, the 15th new user gets no ack
/// and no data, only [`TOO_MANY_USERS`]; the connection stays open; a user
/// counts once across channels; an unsubscribe of a user's last channel frees
/// its slot at once; a second connection from the same IP has its own 14 (24
/// tracked from one IP). The docs say "10 unique users across user-specific
/// websocket subscriptions" per IP (rate-limits-and-user-limits); the mirror
/// follows the measured venue (POLICY-REAL; ORCH ASK-SIM-1707's default).
/// Falsifier: a capture refusing an 11th user, or an IP-wide bound.
const MAX_USERS: usize = 14;

/// The venue's refusal of a new user past [`MAX_USERS`], verbatim (its text
/// says 15; 14 is the most it accepted).
const TOO_MANY_USERS: &str = "Cannot track more than 15 total users.";

/// Whether subscribing a user channel for `user` would track more users than
/// the connection may ([`MAX_USERS`]); a user already tracked never does.
fn tracks_too_many(subs: &[Live], user: Address) -> bool {
    let tracked: std::collections::BTreeSet<Address> = subs.iter().filter_map(|live| live.sub.user()).collect();
    !tracked.contains(&user) && tracked.len() >= MAX_USERS
}

/// The venue's ack of `method` on `subscription`.
fn ack(method: &'static str, subscription: Subscription) -> WsPush {
    WsPush::SubscriptionResponse { data: SubscriptionAck { method, subscription } }
}

/// A subscription as the venue's error frames print it.
fn subscription_json(sub: &Subscription) -> String {
    serde_json::to_string(sub).unwrap_or_default()
}

/// Why a subscription is refused.
enum Refusal {
    /// A well-formed subscription the venue does not serve (unknown coin).
    Invalid,
    /// A refusal that names its own reason.
    Named(String),
}

/// Admit a subscription: `Ok` with the memory its pushes diff against, or the
/// refusal. A bookless coin is refused at subscribe time, never left silent:
/// the composed book is the same one `/info`'s `l2Book` serves.
fn admit(sub: &Subscription, state: &ApiState) -> Result<Mem, Refusal> {
    let feed = &state.feed;
    match sub {
        // A listed coin whose context has not landed yet is served as soon as
        // it does (the push retries each tick); an unlisted coin is invalid.
        Subscription::ActiveAssetCtx { coin } if feed.mark(coin).is_some() || feed.meta_for_coin(coin).is_some() => Ok(Mem::Ctx(None, 0)),
        Subscription::ActiveAssetCtx { .. } => Err(Refusal::Invalid),
        // The session warms the coin through the feed's one-shot on-demand
        // read before admission; a book still absent is refused (a coin no
        // dex lists included).
        Subscription::Bbo { coin } if feed.book(coin, crate::now_ms()).is_some() => Ok(Mem::Bbo(None)),
        Subscription::Bbo { coin } => Err(Refusal::Named(format!("coin `{coin}` has no book in the venue's feed"))),
        // A touched account is computed from the sim, an untouched one is
        // served the venue's empty shapes; only a state read fault refuses.
        Subscription::AllDexsClearinghouseState { user }
        | Subscription::SpotState { user, .. }
        | Subscription::UserEvents { user }
        | Subscription::UserFills { user, .. }
        | Subscription::UserFundings { user }
        | Subscription::UserNonFundingLedgerUpdates { user } => {
            state.sim.account(*user).map_err(|e| Refusal::Named(format!("account state for `{user}` is unavailable: {e}")))?;
            Ok(match sub {
                Subscription::UserEvents { .. } => Mem::Events(None),
                Subscription::UserNonFundingLedgerUpdates { .. } => Mem::Ledger(None),
                Subscription::UserFills { .. } | Subscription::UserFundings { .. } => Mem::Stream(None),
                _ => Mem::Whole(None),
            })
        }
    }
}

/// The frames one live subscription pushes on this tick: none while its
/// channel has nothing new.
pub(super) fn pushes(live: &mut Live, state: &ApiState, now_ms: u64) -> Vec<String> {
    match (&live.sub, &mut live.mem) {
        (Subscription::Bbo { coin }, Mem::Bbo(last)) => bbo_push(state, coin, last, now_ms),
        (Subscription::ActiveAssetCtx { coin }, Mem::Ctx(last, sent)) => ctx_push(coin, state, (last, sent), now_ms),
        (Subscription::AllDexsClearinghouseState { user }, Mem::Whole(sent)) => {
            if account_due(sent, now_ms) { encode(&all_dexs_push(state, *user)) } else { Vec::new() }
        }
        (Subscription::SpotState { user, .. }, Mem::Whole(sent)) => {
            if account_due(sent, now_ms) { encode(&spot_state_push(state, *user)) } else { Vec::new() }
        }
        (Subscription::UserEvents { user }, Mem::Events(cursor)) => user_events_push(state, *user, cursor),
        (Subscription::UserNonFundingLedgerUpdates { user }, Mem::Ledger(pushed)) => ledger_push(state, *user, pushed),
        (Subscription::UserFills { user, .. }, Mem::Stream(pushed)) => {
            let rows = state.sim.user_fills(*user).unwrap_or_default();
            stream_rows(rows, pushed).map_or_else(Vec::new, |(is_snapshot, fills)| encode(&WsPush::UserFills { data: FillsData { is_snapshot, user: *user, fills } }))
        }
        (Subscription::UserFundings { user }, Mem::Stream(pushed)) => {
            let rows = state.sim.user_fundings(*user, 0).unwrap_or_default();
            stream_rows(rows, pushed).map_or_else(Vec::new, |(is_snapshot, fundings)| encode(&WsPush::UserFundings { data: FundingsData { is_snapshot, user: *user, fundings } }))
        }
        _ => Vec::new(),
    }
}

fn encode(push: &WsPush) -> Vec<String> {
    match serde_json::to_string(push) {
        Ok(frame) => vec![frame],
        Err(e) => {
            tracing::warn!(error = %e, "ws push serialization failed");
            Vec::new()
        }
    }
}

/// The `activeAssetCtx` frame from the composed cache. `None` = the coin has
/// no ctx yet (the feed is warming; the tick retries).
fn ctx_frame(coin: &str, state: &ApiState) -> Option<String> {
    let push = WsPush::ActiveAssetCtx {
        data: CtxData {
            coin: coin.to_string(),
            ctx: crate::feed::ctx_of(&state.feed, coin)?,
        },
    };
    encode(&push).pop()
}

/// How often the venue pushes `activeAssetCtx`, unchanged contexts included:
/// measured on the real venue (MKT, wss://api.hyperliquid.xyz/ws, read-only,
/// 2026-12-22 18:46:55-18:56:59Z: gaps p50 1.02 s, max 6.02 s; the docs say
/// only "approximately once every 3 seconds" for the oracle and mark). Where
/// the docs and the venue differ the mirror follows the measured venue (ORCH,
/// 22 Dec 2026). The session's tick (1 s) carries it: a re-push is due once
/// this has passed since the last frame, less [`CTX_SLACK_MS`] of timer slack.
const CTX_EVERY_MS: u64 = 1_000;
/// The tick's own jitter, so a re-push due "now" is not put off a whole tick.
const CTX_SLACK_MS: u64 = 50;
/// How old the mirror's own observation of a context may be and still be
/// re-pushed unchanged: Hyperliquid's own stale-mark rule ("Stale mark prices
/// will be updated to the local mark price after 10 seconds of no updates",
/// for-developers/api/hip-3-deployer-actions). Past it the mirror stops
/// vouching: the channel goes quiet (a changed context still pushes), so a
/// consumer sees the gap a stalled source leaves, never a fabricated beat.
const CTX_OBSERVED_WITHIN_MS: u64 = 10_000;

/// The `activeAssetCtx` frame: pushed at once when the context changed, and
/// re-pushed unchanged every [`CTX_EVERY_MS`] as the venue does, while the
/// mirror's own observation of it is within [`CTX_OBSERVED_WITHIN_MS`] (a
/// scripted price is the scenario's present, always current).
fn ctx_push(coin: &str, state: &ApiState, (last, sent): (&mut Option<String>, &mut u64), now_ms: u64) -> Vec<String> {
    let Some(frame) = ctx_frame(coin, state) else {
        return Vec::new();
    };
    let changed = last.as_deref() != Some(frame.as_str());
    let due = now_ms.saturating_sub(*sent) + CTX_SLACK_MS >= CTX_EVERY_MS;
    let observed = state.feed.market_is_owned(coin)
        || diorama_market::market::Market::plane(&*state.feed).last_quote_at(coin).is_some_and(|at| now_ms.saturating_sub(at) <= CTX_OBSERVED_WITHIN_MS);
    if !changed && !(due && observed) {
        return Vec::new();
    }
    *last = Some(frame.clone());
    *sent = now_ms;
    vec![frame]
}

/// The `bbo` frame: the book's best bid and ask (`null` for an empty side),
/// pushed on the first read and whenever either changes.
fn bbo_push(
    state: &ApiState,
    coin: &str,
    last: &mut Option<serde_json::Value>,
    now_ms: u64,
) -> Vec<String> {
    let Some(book) = state.feed.book(coin, now_ms) else {
        return Vec::new();
    };
    let side = |i: usize| {
        book.levels[i]
            .first()
            .map_or(serde_json::Value::Null, |l| serde_json::json!(l))
    };
    let bbo = serde_json::json!([side(0), side(1)]);
    if last.as_ref() == Some(&bbo) {
        return Vec::new();
    }
    *last = Some(bbo.clone());
    encode(&WsPush::Bbo {
        data: serde_json::json!({ "coin": coin, "time": book.time, "bbo": bbo }),
    })
}

/// How often the venue pushes `allDexsClearinghouseState` and `spotState`
/// after the snapshot it sends with the ack: measured on mainnet (25 Dec 2026,
/// read-only, random addresses): 17:01-17:06Z clearinghouseState gaps p50
/// 5021 ms, p90 5101, max 5268 (49 gaps, 12 users); 17:09Z allDexs and
/// spotState gaps 4953-5079 ms, every channel and user of the connection in
/// the same tick (within 2 ms), the first tick after a subscribe wherever the
/// grid falls (2.9-3.6 s). The mirror's grid is the wall clock's 5 s windows:
/// a whole-state channel pushes on the first tick of each window after its
/// last push, so one session's channels share a tick.
const ACCOUNT_EVERY_MS: u64 = 5_000;

/// Whether a whole-state account channel last pushed at `sent` pushes at
/// `now_ms` (and if so, marks it): the snapshot at once, then once per grid
/// window.
fn account_due(sent: &mut Option<u64>, now_ms: u64) -> bool {
    let due = sent.is_none_or(|at| now_ms / ACCOUNT_EVERY_MS > at / ACCOUNT_EVERY_MS);
    if due {
        *sent = Some(now_ms);
    }
    due
}

/// Every perp dex, the default first and then the others alphabetically: the
/// venue's order (measured on mainnet 25 Dec 2026 17:09Z: "", abcd, cash, flx,
/// hyna, io, km, mkts, para, vntl, xyz), not `perpDexs` order. The feed keeps
/// the named dexes in a sorted map, so its own order is that one.
fn dex_order(state: &ApiState) -> Vec<String> {
    let named = state.feed.dex_collateral_tokens().into_iter().map(|(name, _)| name).filter(|name| !name.is_empty());
    std::iter::once(String::new()).chain(named).collect()
}

/// The `allDexsClearinghouseState` frame: the account's state on every dex,
/// the sim's clearinghouse for a touched account and the venue's empty shape
/// for an untouched one (the WS lane cannot pass through).
fn all_dexs_push(state: &ApiState, user: Address) -> WsPush {
    let states: crate::error::Result<Vec<(String, ClearinghouseState)>> = dex_order(state)
        .into_iter()
        .map(|dex| {
            let served = super::info::dex_clearinghouse_of(state, user, &dex)?
                .unwrap_or_else(|| super::info::empty_clearinghouse(Sim::served_time(crate::now_ms())));
            Ok((dex, served))
        })
        .collect();
    match states {
        Ok(clearinghouse_states) => WsPush::AllDexsClearinghouseState { data: AllDexsData { user, clearinghouse_states } },
        Err(e) => WsPush::Error { data: format!("allDexsClearinghouseState for `{user}` is unavailable: {e}") },
    }
}

/// The `spotState` frame: the same balances `/info` serves, in the WS shape.
fn spot_state_push(state: &ApiState, user: Address) -> WsPush {
    let balances = match state.sim.account(user) {
        Ok(Some(account)) => crate::render::served_spot_balances(&account, &state.feed, state.sim.rules()),
        Ok(None) => Ok(super::info::empty_spot_state().balances),
        Err(e) => Err(e),
    };
    match balances {
        Ok(balances) => WsPush::SpotState { data: SpotStateData { user, spot_state: SpotBalances { balances } } },
        Err(e) => WsPush::Error { data: format!("spotState for `{user}` is unavailable: {e}") },
    }
}

/// The `userEvents` frames: `{"fills": [...]}` for new fills and one
/// `{"funding": {...}}` per new funding payment. Nothing is pushed for what
/// existed at subscribe time.
fn user_events_push(state: &ApiState, user: Address, cursor: &mut Option<(u64, (u64, String))>) -> Vec<String> {
    let fills = state.sim.user_fills(user).unwrap_or_default();
    let fundings = state.sim.user_fundings(user, 0).unwrap_or_default();
    let newest_fill = fills.last().map_or(0, |f| f.tid);
    let newest_funding = fundings.last().map_or((0, String::new()), |f| (f.time, f.coin.clone()));
    let Some((last_fill, last_funding)) = cursor.clone() else {
        *cursor = Some((newest_fill, newest_funding));
        return Vec::new();
    };
    let mut frames = Vec::new();
    let fresh: Vec<_> = fills.into_iter().filter(|f| f.tid > last_fill).collect();
    if !fresh.is_empty() {
        frames.extend(encode(&WsPush::UserEvent { data: serde_json::json!({ "fills": fresh }) }));
    }
    for f in fundings.into_iter().filter(|f| (f.time, f.coin.as_str()) > (last_funding.0, last_funding.1.as_str())) {
        frames.extend(encode(&WsPush::UserEvent { data: serde_json::json!({ "funding": f }) }));
    }
    *cursor = Some((newest_fill.max(last_fill), newest_funding.max(last_funding)));
    frames
}

/// The most a `userFills` or `userFundings` snapshot carries: the newest
/// 2000, the venue's own page (its `userFills` REST read's, as `/info` serves).
const SNAPSHOT_PAGE: usize = 2_000;

/// What a snapshot-then-stream channel pushes of `rows` (the account's, oldest
/// first, append-only) this tick: `(true, the newest SNAPSHOT_PAGE)` on the
/// first push (an empty list included), then `(false, the rows added since)`,
/// and `None` while none are. The live frame's `isSnapshot: false` is the
/// docs' ("the following streaming updates have isSnapshot: false",
/// websocket/subscriptions); falsifier: a live frame captured on mainnet.
fn stream_rows<T>(rows: Vec<T>, pushed: &mut Option<usize>) -> Option<(bool, Vec<T>)> {
    let total = rows.len();
    let out = match *pushed {
        None => (true, rows.into_iter().skip(total.saturating_sub(SNAPSHOT_PAGE)).collect()),
        Some(n) if total > n => (false, rows.into_iter().skip(n).collect()),
        Some(_) => return None,
    };
    *pushed = Some(total);
    Some(out)
}

/// The `userNonFundingLedgerUpdates` frames: every row as one
/// `isSnapshot: true` frame on the first push (an empty list for an account
/// with none, measured), then one `isSnapshot: false` frame of the rows added
/// since, and nothing while none are (measured: no re-push in 32 s).
/// The live frame's `isSnapshot: false` is the docs' ("the following
/// streaming updates have isSnapshot: false", websocket/subscriptions);
/// falsifier: a live frame captured on mainnet.
fn ledger_push(state: &ApiState, user: Address, pushed: &mut Option<usize>) -> Vec<String> {
    let rows = state.sim.ledger_updates(user, (0, None)).unwrap_or_default();
    let (is_snapshot, fresh) = match *pushed {
        None => (true, rows.clone()),
        Some(n) if rows.len() > n => (false, rows[n..].to_vec()),
        Some(_) => return Vec::new(),
    };
    *pushed = Some(rows.len());
    encode(&WsPush::LedgerUpdates { data: LedgerData { is_snapshot, user, non_funding_ledger_updates: fresh } })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feed::ws::WsMessage;
    use crate::feed::MarketFeed;
    use crate::wire::{test_ctx, L2Book, Level};
    use rust_decimal::Decimal;
    use std::time::Duration;

    fn api_state(feed: Arc<MarketFeed>) -> Arc<ApiState> {
        let api = crate::feed::rest::RestClient::new(&["http://127.0.0.1:1".to_string()]).unwrap();
        Arc::new(
            ApiState::new(
                feed,
                Arc::new(crate::sim::memory()),
                api,
                None,
                Duration::from_secs(1),
            ),
        )
    }

    /// Law (DIO-I10): `bbo` is pushed on the first read and whenever the
    /// touch, the best bid's or ask's price or size, changes; a new
    /// observation of the same touch, or a change below it, is silence.
    #[test]
    fn bbo_is_pushed_only_when_the_touch_changes() {
        let feed = Arc::new(MarketFeed::memory(vec!["BTC".into()]));
        feed.put_meta(crate::sim::meta_with("BTC", 10), 1);
        let level = |px: &str, sz: &str| Level { px: px.parse().unwrap(), sz: sz.parse().unwrap(), n: 1 };
        let put = |(bid, sz): (&str, &str), deeper: &str, at: u64| {
            let levels = [vec![level(bid, sz), level(deeper, "5")], vec![level("101", "1")]];
            feed.put_book(L2Book { coin: "BTC".into(), time: at, levels, spread: None }, at);
        };
        let state = api_state(feed.clone());
        let t = crate::now_ms();
        put(("100", "1"), "99", t);
        let mut subs = Vec::new();
        request_reply(r#"{"method":"subscribe","subscription":{"type":"bbo","coin":"BTC"}}"#, &mut subs, &state);
        assert_eq!(subs.len(), 1, "admitted");
        let mut frames = |now: u64| pushes(&mut subs[0], &state, now).len();
        assert_eq!(frames(t), 1, "the first read");
        put(("100", "1"), "99", t + 1_000);
        assert_eq!(frames(t + 1_000), 0, "the same touch observed again");
        put(("100", "1"), "98", t + 2_000);
        assert_eq!(frames(t + 2_000), 0, "a change below the touch");
        put(("100", "2"), "98", t + 3_000);
        assert_eq!(frames(t + 3_000), 1, "the touch's size");
        put(("100.5", "2"), "98", t + 4_000);
        assert_eq!(frames(t + 4_000), 1, "the touch's price");
        assert_eq!(frames(t + 5_000), 0, "a quiet tick");
    }

    /// One two-sided book (the same shape `/info`'s `l2Book` serves).
    fn test_book(coin: &str, px: &str) -> L2Book {
        let bid: Decimal = px.parse().unwrap();
        L2Book {
            coin: coin.into(),
            time: 1,
            levels: [
                vec![Level {
                    px: bid,
                    sz: Decimal::ONE,
                    n: 1,
                }],
                vec![Level {
                    px: bid + Decimal::ONE,
                    sz: Decimal::ONE,
                    n: 1,
                }],
            ],
            spread: None,
        }
    }

    /// Every frame the server emits parses through the *client's own* parser:
    /// the two sides of the venue's websocket vocabulary in one test — a shape
    /// change on either side fails here, not on a live subscriber.
    #[test]
    fn pushes_round_trip_through_the_client_parser() {
        let feed = Arc::new(MarketFeed::memory(vec!["BTC".into()]));
        feed.put_meta(crate::sim::meta_with("BTC", 10), 1);
        feed.put_ctx("BTC".into(), test_ctx("100", "101"), 1);
        feed.put_book(test_book("BTC", "100"), 1_000);
        let state = api_state(feed);
        let frames = vec![
            ctx_frame("BTC", &state).unwrap(),
            serde_json::to_string(&WsPush::Pong).unwrap(),
            serde_json::to_string(&WsPush::Error { data: "x".into() }).unwrap(),
        ];
        for text in frames {
            let parsed: WsMessage = serde_json::from_str(&text).unwrap();
            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
            match value["channel"].as_str().unwrap() {
                "activeAssetCtx" => assert!(matches!(parsed, WsMessage::ActiveAssetCtx { .. })),
                "pong" => assert!(matches!(parsed, WsMessage::Pong)),
                "error" => assert!(matches!(parsed, WsMessage::Error { .. })),
                other => panic!("unexpected channel {other}"),
            }
        }
    }

    /// The subscription lifecycle: ack, at-most-once, unsubscribe, and the
    /// error frame for what the sim does not serve (never silence).
    #[test]
    fn the_ws_acks_unsubscribes_and_answers_unserved_frames_with_an_error() {
        let feed = Arc::new(MarketFeed::memory(vec!["BTC".into()]));
        feed.put_ctx("BTC".into(), test_ctx("100", "101"), 1);
        feed.put_book(test_book("BTC", "100"), 1_000);
        let state = api_state(feed);
        let mut subs: Vec<Live> = Vec::new();
        let bbo = r#"{"method":"subscribe","subscription":{"type":"bbo","coin":"BTC"}}"#;

        assert!(matches!(request_reply(bbo, &mut subs, &state), WsPush::SubscriptionResponse { .. }));
        let repeat = request_reply(bbo, &mut subs, &state);
        assert_eq!(subs.len(), 1, "a duplicate subscribe is not queued twice");
        assert!(
            matches!(&repeat, WsPush::Error { data } if data == r#"Already subscribed: {"type":"bbo","coin":"BTC"}"#),
            "{repeat:?}"
        );
        let ctx = r#"{"method":"subscribe","subscription":{"type":"activeAssetCtx","coin":"BTC"}}"#;
        assert!(matches!(request_reply(ctx, &mut subs, &state), WsPush::SubscriptionResponse { .. }));
        assert_eq!(subs.len(), 2);

        let error = request_reply(r#"{"method":"subscribe","subscription":{"type":"bbo","coin":"NOPE"}}"#, &mut subs, &state);
        assert!(matches!(error, WsPush::Error { .. }), "a bookless coin is refused, never silent");
        let error = request_reply(r#"{"method":"subscribe","subscription":{"type":"activeAssetCtx","coin":"NOPE"}}"#, &mut subs, &state);
        assert!(matches!(&error, WsPush::Error { data } if data.starts_with("Invalid subscription")), "an unknown coin is refused: {error:?}");
        // A channel the mirror does not serve reads like any unknown subscription.
        let book = r#"{"method":"subscribe","subscription":{"type":"l2Book","coin":"BTC"}}"#;
        let error = request_reply(book, &mut subs, &state);
        assert!(
            matches!(&error, WsPush::Error { data } if *data == format!("Error parsing JSON into valid websocket request: {book}")),
            "{error:?}"
        );
        assert_eq!(subs.len(), 2, "the refused channels are not queued");

        let leave = bbo.replace("\"subscribe\"", "\"unsubscribe\"");
        assert!(matches!(request_reply(&leave, &mut subs, &state), WsPush::SubscriptionResponse { .. }));
        assert_eq!(subs.len(), 1);
        // Unsubscribing something that is not live is the venue's own error.
        let error = request_reply(&leave, &mut subs, &state);
        assert!(matches!(&error, WsPush::Error { data } if data.starts_with("Already unsubscribed: ")), "{error:?}");
        assert!(matches!(request_reply(r#"{"method":"ping"}"#, &mut subs, &state), WsPush::Pong));
        assert!(matches!(request_reply("not json", &mut subs, &state), WsPush::Error { .. }));
    }

    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    async fn serve_and_connect(
        state: Arc<ApiState>,
        n: usize,
    ) -> (tokio::task::JoinHandle<()>, Vec<ClientSocket>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, super::super::info_router(state))
                .await
                .unwrap();
        });
        let mut sockets = Vec::new();
        for _ in 0..n {
            let (socket, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
                .await
                .unwrap();
            sockets.push(socket);
        }
        (server, sockets)
    }

    async fn subscribe_raw(socket: &mut ClientSocket, subscription: &str) {
        use futures_util::SinkExt;
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                format!(r#"{{"method":"subscribe","subscription":{subscription}}}"#).into(),
            ))
            .await
            .unwrap();
    }

    /// Every frame that arrives within `window`, as (channel, arrival).
    async fn frames_within(
        socket: &mut ClientSocket,
        window: Duration,
    ) -> Vec<(String, tokio::time::Instant)> {
        use futures_util::StreamExt;
        let started = tokio::time::Instant::now();
        let mut out = Vec::new();
        while let Ok(Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text)))) =
            tokio::time::timeout(window.saturating_sub(started.elapsed()), socket.next()).await
        {
            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
            let channel = value["channel"].as_str().unwrap_or_default().to_string();
            if channel != "subscriptionResponse" {
                out.push((channel, tokio::time::Instant::now()));
            }
        }
        out
    }

    fn count(frames: &[(String, tokio::time::Instant)], channel: &str) -> usize {
        frames.iter().filter(|(c, _)| c == channel).count()
    }

    fn market_world() -> (Arc<ApiState>, Arc<MarketFeed>) {
        let feed = Arc::new(MarketFeed::memory(Vec::new()));
        feed.put_meta(crate::sim::meta_of(&[("BTC", 10)]), 1);
        feed.put_ctx("BTC".into(), test_ctx("100", "101"), 1);
        feed.put_book(test_book("BTC", "100"), 1_000);
        (api_state(feed.clone()), feed)
    }

    /// Law (ORCH 22 Dec 2026, fidelity to the MEASURED venue: activeAssetCtx is
    /// pushed about every 1.02 s, unchanged contexts included): a context the
    /// mirror observed within Hyperliquid's own 10 s stale-mark rule is re-pushed
    /// unchanged about once a second; one observed longer ago sends its first
    /// frame and then nothing (no fabricated beat); a changed one is pushed at
    /// once. Mutation: the old rule (pushed again only when the frame changed)
    /// sends one frame in 3.3 s for the fresh context.
    #[tokio::test]
    async fn an_observed_context_is_re_pushed_each_second_and_a_stale_one_is_not() {
        let (state, feed) = market_world();
        let (server, mut sockets) = serve_and_connect(state, 2).await;
        feed.put_ctx("BTC".into(), test_ctx("100", "101"), crate::now_ms());
        subscribe_raw(&mut sockets[0], r#"{"type":"activeAssetCtx","coin":"BTC"}"#).await;
        let fresh = frames_within(&mut sockets[0], Duration::from_millis(3_300)).await;
        let n = count(&fresh, "activeAssetCtx");
        assert!((3..=5).contains(&n), "a fresh, unchanged context about each second: {n} in 3.3 s");
        feed.put_ctx("BTC".into(), test_ctx("100", "101"), crate::now_ms() - 11_000);
        subscribe_raw(&mut sockets[1], r#"{"type":"activeAssetCtx","coin":"BTC"}"#).await;
        let aged = frames_within(&mut sockets[1], Duration::from_millis(2_300)).await;
        assert_eq!(count(&aged, "activeAssetCtx"), 1, "observed 11 s ago: the first frame, then quiet");
        feed.put_ctx("BTC".into(), test_ctx("120", "121"), crate::now_ms() - 11_000);
        let moved = frames_within(&mut sockets[1], Duration::from_millis(400)).await;
        assert_eq!(count(&moved, "activeAssetCtx"), 1, "a changed context is pushed at once");
        server.abort();
    }

    /// The market channels send the first frame at once and then nothing while
    /// nothing changes (no frame on a clock for a context observed long ago);
    /// the same touch observed again is not a change.
    #[tokio::test]
    async fn an_unchanged_market_sends_nothing() {
        let (state, feed) = market_world();
        let (server, mut sockets) = serve_and_connect(state, 1).await;
        let socket = &mut sockets[0];
        for sub in [r#"{"type":"bbo","coin":"BTC"}"#, r#"{"type":"activeAssetCtx","coin":"BTC"}"#] {
            subscribe_raw(socket, sub).await;
        }
        let frames = frames_within(socket, Duration::from_millis(3_300)).await;
        assert_eq!((count(&frames, "bbo"), count(&frames, "activeAssetCtx")), (1, 1), "{frames:?}");
        let again = crate::now_ms();
        feed.put_book(test_book("BTC", "100"), again);
        let frames = frames_within(socket, Duration::from_millis(400)).await;
        assert_eq!(count(&frames, "bbo"), 0, "the same touch observed again: {frames:?}");
        socket.close(None).await.ok();
        server.abort();
    }

    /// A change reaches the subscriber within a coalescing window, not a tick;
    /// a burst of writes is one frame; every subscription on the coin (on
    /// other connections too) gets it.
    #[tokio::test]
    async fn a_change_is_pushed_at_once_and_a_burst_is_one_frame() {
        let (state, feed) = market_world();
        let (server, mut sockets) = serve_and_connect(state, 3).await;
        for socket in &mut sockets {
            subscribe_raw(socket, r#"{"type":"bbo","coin":"BTC"}"#).await;
        }
        for socket in &mut sockets {
            let first = frames_within(socket, Duration::from_millis(300)).await;
            assert_eq!(count(&first, "bbo"), 1);
        }
        // One change: a frame on every connection, well under the old tick.
        let put_at = tokio::time::Instant::now();
        feed.put_book(test_book("BTC", "101"), crate::now_ms());
        let all = futures_util::future::join_all(sockets.iter_mut().map(|socket| frames_within(socket, Duration::from_millis(150)))).await;
        for frames in all {
            let at = frames.iter().find(|(c, _)| c == "bbo").unwrap_or_else(|| panic!("no bbo frame after the change: {frames:?}")).1;
            assert!(at.duration_since(put_at) < Duration::from_millis(100), "bbo took {:?}", at.duration_since(put_at));
        }
        // A burst of ten writes with no await between them: one bbo frame.
        for step in 0..10u32 {
            feed.put_book(test_book("BTC", &(102 + step).to_string()), crate::now_ms());
        }
        for socket in &mut sockets {
            let frames = frames_within(socket, Duration::from_millis(400)).await;
            assert_eq!(count(&frames, "bbo"), 1, "{frames:?}");
        }
        server.abort();
    }

    /// A world of three perp dexes (`xyz` and `flx` named after the default)
    /// with an ETH book to trade against, and one funded account.
    fn account_world() -> (Arc<ApiState>, Address) {
        use crate::sim::HyperliquidSim as _;
        let feed = Arc::new(MarketFeed::memory(vec!["ETH".into()]));
        let now = crate::now_ms();
        feed.put_meta(crate::sim::meta_with("ETH", 10), now);
        feed.put_dex_meta("xyz".into(), crate::sim::meta_of(&[("xyz:TSLA", 10)]), now);
        feed.put_dex_meta("flx".into(), crate::sim::meta_of(&[("flx:TSLA", 10)]), now);
        feed.put_ctx("ETH".into(), test_ctx("101", "101"), now);
        let level = |px: &str| Level { px: px.parse().unwrap(), sz: "50".parse().unwrap(), n: 1 };
        feed.put_book(L2Book { coin: "ETH".into(), time: now, levels: [vec![level("100")], vec![level("101")]], spread: None }, now);
        feed.put_oi_caps(Vec::new());
        let state = api_state(feed.clone());
        let user = Address::repeat_byte(0xaa);
        let deal = crate::sim::Deal { address: user, class: crate::sim::DealClass::Perp, coin: None, dex: None, amount: Decimal::from(10_000) };
        state.sim.deal(&feed, &deal).unwrap();
        (state, user)
    }

    /// Buy `sz` ETH at market for `user`: one fill.
    fn buy(state: &ApiState, user: Address, sz: &str) {
        let order = crate::sim::order::Order { coin: "ETH".into(), is_buy: true, size: sz.parse().unwrap(), limit_px: None, tif: crate::sim::order::Tif::Ioc, reduce_only: false, cloid: None, trigger: None };
        state.sim.order(&state.feed, user, &order).unwrap();
    }

    /// The one frame `subscription` pushes at once after its ack, parsed.
    fn first_frame(state: &ApiState, subscription: &str) -> (serde_json::Value, serde_json::Value) {
        let mut subs = Vec::new();
        let ack = request_reply(&format!(r#"{{"method":"subscribe","subscription":{subscription}}}"#), &mut subs, state);
        let ack = serde_json::to_value(serde_json::from_str::<serde_json::Value>(&serde_json::to_string(&ack).unwrap()).unwrap()).unwrap();
        let frames = pushes(&mut subs[0], state, crate::now_ms());
        assert_eq!(frames.len(), 1, "{subscription}: {frames:?}");
        (ack, serde_json::from_str(&frames[0]).unwrap())
    }

    /// Law (HL-ROTATION, ASK-MKT-1710; shapes measured on mainnet 25 Dec 2026
    /// 17:09Z, /tmp/opencode/diorpc/hlws-four.jsonl): `allDexsClearinghouseState`
    /// is `{user, clearinghouseStates: [[dex, state], ...]}`, the default dex
    /// first and then alphabetically, for a touched account and an untouched
    /// one alike; `spotState` is `{user, spotState: {balances}}`; the acks echo
    /// `{type, user}` and `{type, user, ignorePortfolioMargin: false}`; both are
    /// account channels (the tick), not market ones.
    #[test]
    fn the_account_channels_serve_the_venues_shapes() {
        let (state, user) = account_world();
        let (ack, frame) = first_frame(&state, &format!(r#"{{"type":"allDexsClearinghouseState","user":"{user}"}}"#));
        assert_eq!(ack["data"]["subscription"], serde_json::json!({"type": "allDexsClearinghouseState", "user": user}));
        assert_eq!(frame["channel"], "allDexsClearinghouseState");
        assert_eq!(frame["data"]["user"], serde_json::json!(user));
        let states = frame["data"]["clearinghouseStates"].as_array().unwrap();
        let dexes: Vec<&str> = states.iter().map(|s| s[0].as_str().unwrap()).collect();
        assert_eq!(dexes, ["", "flx", "xyz"]);
        assert_eq!(states[0][1]["marginSummary"]["accountValue"], "10000.0", "the touched account's own state");
        let stranger = Address::repeat_byte(0xfe);
        let (_, frame) = first_frame(&state, &format!(r#"{{"type":"allDexsClearinghouseState","user":"{stranger}"}}"#));
        let states = frame["data"]["clearinghouseStates"].as_array().unwrap();
        assert_eq!(states.len(), 3, "an untouched account: every dex's empty state");
        assert_eq!(states[0][1]["marginSummary"]["accountValue"], "0.0");

        let (ack, frame) = first_frame(&state, &format!(r#"{{"type":"spotState","user":"{stranger}"}}"#));
        assert_eq!(ack["data"]["subscription"], serde_json::json!({"type": "spotState", "user": stranger, "ignorePortfolioMargin": false}));
        assert_eq!(frame, serde_json::json!({"channel": "spotState", "data": {"user": stranger, "spotState": {"balances": []}}}));

        for sub in [
            Subscription::AllDexsClearinghouseState { user },
            Subscription::SpotState { user, ignore_portfolio_margin: false },
            Subscription::UserEvents { user },
            Subscription::UserNonFundingLedgerUpdates { user },
        ] {
            assert!(!sub.is_market(), "{sub:?} rides the tick");
        }
    }

    /// Law (HL-ROTATION): `userEvents` pushes on channel `user` only what
    /// happened after the subscribe: a fill made before it is never pushed, a
    /// fill after it is one `{"fills": [...]}` frame, and a quiet tick is
    /// silence. Mutation: an unprimed cursor pushes the earlier fill.
    #[test]
    fn user_events_push_only_what_happened_after_the_subscribe() {
        let (state, user) = account_world();
        buy(&state, user, "1");
        let mut subs = Vec::new();
        let ack = request_reply(&format!(r#"{{"method":"subscribe","subscription":{{"type":"userEvents","user":"{user}"}}}}"#), &mut subs, &state);
        assert!(matches!(ack, WsPush::SubscriptionResponse { .. }), "{ack:?}");
        let now = crate::now_ms();
        assert!(pushes(&mut subs[0], &state, now).is_empty(), "the fill before the subscribe");
        buy(&state, user, "2");
        let frames = pushes(&mut subs[0], &state, now + 1_000);
        assert_eq!(frames.len(), 1, "{frames:?}");
        let frame: serde_json::Value = serde_json::from_str(&frames[0]).unwrap();
        assert_eq!(frame["channel"], "user");
        let fills = frame["data"]["fills"].as_array().unwrap();
        assert_eq!((fills.len(), fills[0]["sz"].as_str()), (1, Some("2.0")), "{frame}");
        assert!(pushes(&mut subs[0], &state, now + 2_000).is_empty(), "a quiet tick");
    }

    /// Law (HL-ROTATION; measured on mainnet 25 Dec 2026 17:09Z): the ledger
    /// channel's ack is `{type, user}`; its first frame is `isSnapshot: true`
    /// with every row so far (an untouched account: `[]`); a quiet tick is
    /// silence; a new row is one `isSnapshot: false` frame carrying only it.
    /// Mutations: re-pushing the snapshot each tick, or sending every row
    /// again, fail here.
    #[test]
    fn the_ledger_channel_pushes_a_snapshot_then_only_new_rows() {
        use crate::sim::HyperliquidSim as _;
        let (state, user) = account_world();
        let class = |amount: &str| crate::sim::ClassTransfer { token: crate::sim::TokenRef { index: 0, coin: "USDC" }, amount: amount.parse().unwrap(), direction: crate::sim::Direction::ToSpot };
        assert_eq!(state.sim.usd_class_transfer(user, &class("4"), &*state.feed).unwrap(), crate::sim::Applied::Applied);
        let stranger = Address::repeat_byte(0xfe);
        let (ack, frame) = first_frame(&state, &format!(r#"{{"type":"userNonFundingLedgerUpdates","user":"{stranger}"}}"#));
        assert_eq!(ack["data"]["subscription"], serde_json::json!({"type": "userNonFundingLedgerUpdates", "user": stranger}));
        assert_eq!(frame, serde_json::json!({"channel": "userNonFundingLedgerUpdates", "data": {"isSnapshot": true, "user": stranger, "nonFundingLedgerUpdates": []}}));

        let mut subs = Vec::new();
        request_reply(&format!(r#"{{"method":"subscribe","subscription":{{"type":"userNonFundingLedgerUpdates","user":"{user}"}}}}"#), &mut subs, &state);
        let now = crate::now_ms();
        let snapshot: serde_json::Value = serde_json::from_str(&pushes(&mut subs[0], &state, now)[0]).unwrap();
        assert_eq!(snapshot["data"]["isSnapshot"], true);
        let rows = snapshot["data"]["nonFundingLedgerUpdates"].as_array().unwrap();
        assert_eq!((rows.len(), rows[0]["delta"]["type"].as_str()), (1, Some("accountClassTransfer")), "{snapshot}");
        assert!(rows[0]["time"].is_u64() && rows[0]["hash"].is_string(), "{snapshot}");
        assert!(pushes(&mut subs[0], &state, now + 1_000).is_empty(), "a quiet tick");
        assert_eq!(state.sim.usd_class_transfer(user, &class("3"), &*state.feed).unwrap(), crate::sim::Applied::Applied);
        let frames = pushes(&mut subs[0], &state, now + 2_000);
        assert_eq!(frames.len(), 1, "{frames:?}");
        let live: serde_json::Value = serde_json::from_str(&frames[0]).unwrap();
        assert_eq!(live["data"]["isSnapshot"], false);
        let rows = live["data"]["nonFundingLedgerUpdates"].as_array().unwrap();
        assert_eq!((rows.len(), rows[0]["delta"]["usdc"].as_str()), (1, Some("3.0")), "only the new row: {live}");
    }

    /// Law (the measured cadence, [`ACCOUNT_EVERY_MS`]): `allDexsClearinghouseState`
    /// and `spotState` push their snapshot at subscribe, nothing on the ticks
    /// inside that 5 s window, then one frame on the first tick of each later
    /// window; two subscriptions made at different moments push in the same
    /// tick. Mutation: the old every-tick rule pushes 4 frames inside the first
    /// window.
    #[test]
    fn the_whole_state_channels_push_once_a_five_second_window_on_one_grid() {
        let (state, user) = account_world();
        let mut subs = Vec::new();
        for sub in [format!(r#"{{"type":"allDexsClearinghouseState","user":"{user}"}}"#), format!(r#"{{"type":"spotState","user":"{user}"}}"#)] {
            request_reply(&format!(r#"{{"method":"subscribe","subscription":{sub}}}"#), &mut subs, &state);
        }
        let window = ACCOUNT_EVERY_MS;
        let t0 = (crate::now_ms() / window + 1) * window;
        let mut at = |i: usize, now: u64| pushes(&mut subs[i], &state, now).len();
        // The snapshots, 0.3 s and 2.7 s into the window.
        assert_eq!((at(0, t0 + 300), at(1, t0 + 2_700)), (1, 1), "a snapshot each at subscribe");
        for tick in [1_300, 2_300, 3_300, 4_300] {
            assert_eq!(at(0, t0 + tick), 0, "allDexs inside its first window, {tick} ms");
        }
        assert_eq!(at(1, t0 + 3_700), 0, "spot inside its first window");
        // The next window's first tick: both, the same tick.
        assert_eq!((at(0, t0 + window + 300), at(1, t0 + window + 300)), (1, 1), "one tick, both channels");
        assert_eq!((at(0, t0 + window + 1_300), at(1, t0 + 2 * window - 1)), (0, 0), "once a window");
        assert_eq!((at(0, t0 + 2 * window + 300), at(1, t0 + 2 * window + 300)), (1, 1));
    }

    /// Law (the measured order, [`Subscription::rank`]): in one tick the
    /// session pushes every user's `allDexsClearinghouseState` before any
    /// `spotState`, whatever order they were subscribed in. Mutation: the
    /// session's default rank (subscription order) gives allDexs, spot,
    /// allDexs, spot.
    #[tokio::test]
    async fn a_tick_pushes_every_alldexs_frame_before_any_spot_frame() {
        use futures_util::StreamExt;
        let (state, user) = account_world();
        let other = Address::repeat_byte(0xbb);
        let (server, mut sockets) = serve_and_connect(state, 1).await;
        let socket = &mut sockets[0];
        // Subscribed early in a window, so the snapshots and the next tick are
        // apart.
        let window = ACCOUNT_EVERY_MS;
        let into = crate::now_ms() % window;
        if into > 2_000 {
            tokio::time::sleep(Duration::from_millis(window - into + 100)).await;
        }
        for who in [user, other] {
            subscribe_raw(socket, &format!(r#"{{"type":"allDexsClearinghouseState","user":"{who}"}}"#)).await;
            subscribe_raw(socket, &format!(r#"{{"type":"spotState","user":"{who}"}}"#)).await;
        }
        let mut channels = Vec::new();
        while channels.len() < 8 {
            let Ok(Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text)))) = tokio::time::timeout(Duration::from_secs(8), socket.next()).await else {
                panic!("the tick never came: {channels:?}");
            };
            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
            let channel = value["channel"].as_str().unwrap().to_string();
            if channel != "subscriptionResponse" {
                channels.push(format!("{channel}:{}", value["data"]["user"].as_str().unwrap()));
            }
        }
        let (u, o) = (format!("{user}").to_lowercase(), format!("{other}").to_lowercase());
        let lower: Vec<String> = channels.iter().map(|c| c.to_lowercase()).collect();
        assert_eq!(
            lower[4..],
            [format!("alldexsclearinghousestate:{u}"), format!("alldexsclearinghousestate:{o}"), format!("spotstate:{u}"), format!("spotstate:{o}")],
            "the first tick after the four snapshots: {channels:?}"
        );
        server.abort();
    }

    /// Law (the measured cap, [`MAX_USERS`]): one connection tracks 14
    /// distinct users; the 15th new user is refused with the venue's frame,
    /// verbatim, and not queued; a tracked user on another channel is
    /// accepted; unsubscribing a user's last channel frees its slot at once;
    /// another connection has its own 14. Mutations: a bound of 15, or a
    /// count of subscriptions rather than users, fail here.
    #[test]
    fn a_connection_tracks_fourteen_users_and_refuses_the_fifteenth() {
        let (state, _) = account_world();
        let who = |i: u8| Address::repeat_byte(i);
        let sub = |kind: &str, user: Address| format!(r#"{{"method":"subscribe","subscription":{{"type":"{kind}","user":"{user}"}}}}"#);
        let acked = |reply: &WsPush| matches!(reply, WsPush::SubscriptionResponse { .. });
        let mut subs = Vec::new();
        for i in 1..=14 {
            assert!(acked(&request_reply(&sub("allDexsClearinghouseState", who(i)), &mut subs, &state)), "user {i}");
        }
        let refused = request_reply(&sub("allDexsClearinghouseState", who(15)), &mut subs, &state);
        assert!(matches!(&refused, WsPush::Error { data } if data == "Cannot track more than 15 total users."), "{refused:?}");
        assert_eq!(subs.len(), 14, "the refused user is not queued");
        for kind in ["spotState", "userEvents", "userNonFundingLedgerUpdates"] {
            assert!(acked(&request_reply(&sub(kind, who(1)), &mut subs, &state)), "a tracked user on {kind}");
        }
        assert!(matches!(request_reply(&sub("userEvents", who(15)), &mut subs, &state), WsPush::Error { .. }), "a new user on any channel");
        // User 2 leaves (its only channel): its slot is free at once.
        let leave = sub("allDexsClearinghouseState", who(2)).replace("\"subscribe\"", "\"unsubscribe\"");
        assert!(acked(&request_reply(&leave, &mut subs, &state)));
        assert!(acked(&request_reply(&sub("allDexsClearinghouseState", who(15)), &mut subs, &state)), "the freed slot");
        assert!(matches!(request_reply(&sub("allDexsClearinghouseState", who(16)), &mut subs, &state), WsPush::Error { .. }), "full again");
        // A market channel is not a user.
        assert!(acked(&request_reply(r#"{"method":"subscribe","subscription":{"type":"activeAssetCtx","coin":"ETH"}}"#, &mut subs, &state)));
        // Another connection: its own 14.
        let mut other = Vec::new();
        for i in 101..=114 {
            assert!(acked(&request_reply(&sub("spotState", who(i)), &mut other, &state)), "the other connection's user {i}");
        }
    }

    /// Law (HL-ROTATION after P1, MKT 17:41Z; shapes measured on mainnet,
    /// /tmp/opencode/mkt/hlr/data/named.jsonl): `userFills` and `userFundings`
    /// ack (`userFills` echoing `aggregateByTime: false`), push one
    /// `isSnapshot: true` frame with the account's rows so far and its `user`,
    /// stay quiet while nothing happens, then push only the new rows with
    /// `isSnapshot: false`. Mutations: no snapshot at subscribe, or every row
    /// re-sent, fail here.
    #[test]
    fn user_fills_and_fundings_push_a_snapshot_then_only_new_rows() {
        let (state, user) = account_world();
        buy(&state, user, "1");
        let (ack, snapshot) = first_frame(&state, &format!(r#"{{"type":"userFills","user":"{user}"}}"#));
        assert_eq!(ack["data"]["subscription"], serde_json::json!({"type": "userFills", "user": user, "aggregateByTime": false}));
        assert_eq!((snapshot["channel"].as_str(), snapshot["data"]["isSnapshot"].as_bool()), (Some("userFills"), Some(true)));
        assert_eq!(snapshot["data"]["user"], serde_json::json!(user));
        assert_eq!(snapshot["data"]["fills"].as_array().unwrap().len(), 1, "the fill before the subscribe is in the snapshot");

        let mut subs = Vec::new();
        request_reply(&format!(r#"{{"method":"subscribe","subscription":{{"type":"userFills","user":"{user}"}}}}"#), &mut subs, &state);
        let now = crate::now_ms();
        assert_eq!(pushes(&mut subs[0], &state, now).len(), 1, "the snapshot");
        assert!(pushes(&mut subs[0], &state, now + 1_000).is_empty(), "a quiet tick");
        buy(&state, user, "2");
        let frames = pushes(&mut subs[0], &state, now + 2_000);
        assert_eq!(frames.len(), 1, "{frames:?}");
        let live: serde_json::Value = serde_json::from_str(&frames[0]).unwrap();
        assert_eq!(live["data"]["isSnapshot"], false);
        let fills = live["data"]["fills"].as_array().unwrap();
        assert_eq!((fills.len(), fills[0]["sz"].as_str()), (1, Some("2.0")), "only the new fill: {live}");

        let stranger = Address::repeat_byte(0xfe);
        let (ack, snapshot) = first_frame(&state, &format!(r#"{{"type":"userFundings","user":"{stranger}"}}"#));
        assert_eq!(ack["data"]["subscription"], serde_json::json!({"type": "userFundings", "user": stranger}));
        assert_eq!(snapshot, serde_json::json!({"channel": "userFundings", "data": {"isSnapshot": true, "user": stranger, "fundings": []}}));
    }

    /// `activeAssetCtx` of a builder coin is that coin's own context, found by
    /// name: two coins with the same mark and oracle (the old lookup matched
    /// on those) keep their own open interest.
    #[test]
    fn active_asset_ctx_is_looked_up_by_coin() {
        let feed = Arc::new(MarketFeed::memory(Vec::new()));
        let now = crate::now_ms();
        feed.put_meta(crate::sim::meta_with("BTC", 10), now);
        feed.put_dex_meta("xyz".into(), crate::sim::meta_of(&[("xyz:TSLA", 10)]), now);
        let state = api_state(feed);
        let mut tsla = test_ctx("200", "200");
        tsla.open_interest = Decimal::from(7);
        let mut twin = test_ctx("200", "200");
        twin.open_interest = Decimal::from(9);
        state.feed.put_ctx("BTC".into(), twin, now);
        state.feed.put_ctx("xyz:TSLA".into(), tsla, now);
        let value: serde_json::Value = serde_json::from_str(&ctx_frame("xyz:TSLA", &state).unwrap()).unwrap();
        assert_eq!(value["data"]["coin"], "xyz:TSLA");
        assert_eq!(value["data"]["ctx"]["openInterest"], "7.0");
    }
}
