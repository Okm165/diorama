//! Hyperliquid's own control routes (hl_mock's state surface: orders, the
//! clock, scripted books and funding, account fixtures, agents), merged by the
//! venue's process into its control API (8091) beside the venue-neutral routes
//! (price controls, deal, reset, probes, metrics: `diorama-venues`). The deal
//! request is this venue's shape, decoded by its `VenueControl` impl.
//!
//! Every request type is the full documented shape (fields optional where the
//! route has a default), and every response reports what moved — the
//! scenario's own accounting.
use crate::sim::HyperliquidSim as _;
use super::ApiState;
use crate::error::{Error, Result};
use diorama_devnet::confirm::ConfirmRequest;
use crate::sim::account::Account;
use crate::sim::seed::{control_view, AccountSeed};
use crate::sim::DealClass;
use crate::wire::{ClearinghouseState, L2Book, Level, SpotBalance, UserAbstraction};
use alloy_primitives::Address;
use axum::extract::{Path, State};
use axum::Json;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// A control write that names a coin the market plane does not track is a
/// refusal, not a silent success (the verifier's find: `set_funding NOTACOIN`
/// answered 200).
fn require_tracked(feed: &crate::feed::MarketFeed, coin: &str) -> Result<()> {
    if feed.mark(coin).is_some() {
        return Ok(());
    }
    Err(Error::NotFound {
        what: format!("coin `{coin}` (not in the venue's tracked markets)"),
    })
}

// ---- deal ----------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DealRequest {
    pub address: Address,
    pub(crate) class: DealClass,
    #[serde(default)]
    pub coin: Option<String>,
    /// The perp dex a `perp` deal funds (absent = the default dex).
    #[serde(default)]
    pub dex: Option<String>,
    pub amount: Decimal,
}

impl From<DealRequest> for crate::sim::Deal {
    fn from(req: DealRequest) -> Self {
        Self {
            address: req.address,
            class: req.class,
            coin: req.coin,
            dex: req.dex,
            amount: req.amount,
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct DealResponse {
    pub address: Address,
    pub class: DealClass,
    /// The affected balance after the mint (perp wallet or spot token).
    pub balance_after: Decimal,
}

// ---- order ---------------------------------------------------------------

/// The `order` route's body: the account plus the order's own fields (the
/// matching lane fills against the real book). The order's fields
/// are spelled out rather than flattened: a typo'd key must refuse by name —
/// this is the one verb where a silently ignored field would execute the
/// wrong order (the venue's own wire order stays tolerant on `/exchange`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OrderRequest {
    pub address: Address,
    pub coin: String,
    pub is_buy: bool,
    pub size: Decimal,
    /// The limit price (absent = market: fill whatever the book gives).
    #[serde(default)]
    pub limit_px: Option<Decimal>,
    #[serde(default)]
    pub tif: crate::sim::order::Tif,
    #[serde(default)]
    pub reduce_only: bool,
    /// The client order id (echoed; it also addresses cancels/modifies and
    /// resting orders, as the venue's does).
    #[serde(default)]
    pub cloid: Option<alloy_primitives::B128>,
    /// A trigger order: armed instead of walked, fired by the tick when the
    /// mark crosses.
    #[serde(default)]
    pub trigger: Option<crate::sim::order::Trigger>,
}

impl From<OrderRequest> for crate::sim::order::Order {
    fn from(req: OrderRequest) -> Self {
        // Exhaustive: a new order field breaks this build rather than
        // silently dropping the control route's copy of it.
        Self {
            coin: req.coin,
            is_buy: req.is_buy,
            size: req.size,
            limit_px: req.limit_px,
            tif: req.tif,
            reduce_only: req.reduce_only,
            cloid: req.cloid,
            trigger: req.trigger,
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct OrderResponse {
    pub address: Address,
    #[serde(flatten)]
    pub fill: crate::sim::order::Fill,
    /// Whether a remainder (or the whole order) rests in `openOrders`. Absent
    /// on a pure take, present and `true` for an ALO/GTC placement — the
    /// placement's own status, as the venue serves `filled`/`resting`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub resting: bool,
}

pub(crate) async fn order(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<OrderRequest>,
) -> Result<Json<OrderResponse>> {
    let address = req.address;
    let order: crate::sim::order::Order = req.into();
    // **The door's contract is the placement, not only the take.** The tif is
    // advertised here (`ioc|gtc|alo`), but routing every request through the
    // taker path made a non-crossing `alo`/`gtc` refuse "could not immediately
    // match" instead of resting — the wire's own entry (`place`) is what
    // honors the tif (ALO refuses a crossing order with the venue's bbo
    // string; GTC rests its remainder). Measured 2026-11-23: an ALO one tick
    // below the bid refused, and openOrders stayed empty.
    let placed = state.sim.place(&state.feed, address, &order)?;
    let resting = placed.resting.is_some();
    // A resting-only outcome keeps the fill-shaped response (zero size, empty
    // levels, the resting oid) so one consumer shape serves both statuses; a
    // partial fill reports its own size and oid and `resting` names the
    // remainder in `openOrders`, as the venue's `filled`/`resting` do.
    let fill = placed.fill.unwrap_or(crate::sim::order::Fill {
        total_sz: Decimal::ZERO,
        avg_px: Decimal::ZERO,
        consumed: Vec::new(),
        oid: placed.resting.unwrap_or_default(),
    });
    // The fill's provenance, so every fill is self-explaining: the levels it
    // walked (the consumed sizes — the COW analogue) and the served book's
    // own source — `live@<age>` proves the depth was the live venue's,
    // `scripted+...` names a scenario-owned base with its live remainder.
    let mut levels: Vec<String> = fill
        .consumed
        .iter()
        .take(8)
        .map(|c| format!("{}x{}", c.price, c.size))
        .collect();
    let more = fill.consumed.len().saturating_sub(levels.len());
    if more > 0 {
        levels.push(format!("+{more}"));
    }
    let book = {
        let live = match state.feed.stale_ms(&order.coin, crate::now_ms()) {
            Some(age) => format!("live@{age}ms"),
            None => "live@warming".to_string(),
        };
        if state.feed.scripted_book(&order.coin) {
            format!("scripted+{live}")
        } else {
            live
        }
    };
    tracing::info!(
        address = %address,
        coin = %order.coin,
        is_buy = order.side().is_buy(),
        sz = %fill.total_sz,
        avg_px = %fill.avg_px,
        consumed = fill.consumed.len(),
        levels = %levels.join(" "),
        book = %book,
        resting,
        "sim order placed"
    );
    Ok(Json(OrderResponse { address, fill, resting }))
}

// ---- cancel --------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CancelRequest {
    pub address: Address,
    pub coin: String,
    pub oid: u64,
}

#[derive(Debug, Serialize)]
pub(crate) struct CancelResponse {
    pub address: Address,
    pub oid: u64,
    pub canceled: bool,
}

/// One resting order, canceled by oid — the counterpart of a placement that
/// rests. The door could place (and, since the tif fix, genuinely rest) an
/// order but had no way to remove it: a drill's ALO was cleared from the wire
/// path instead (measured 2026-11-23). The venue's own cancel semantics are
/// the body (`Sim::cancel`, normal speed), so the two doors cannot disagree
/// about what a cancel is.
pub(crate) async fn cancel(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<CancelRequest>,
) -> Result<Json<CancelResponse>> {
    state
        .sim
        .cancel(req.address, &req.coin, req.oid, crate::sim::order::CancelSpeed::of(false))?;
    Ok(Json(CancelResponse {
        address: req.address,
        oid: req.oid,
        canceled: true,
    }))
}

// ---- advance -------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AdvanceRequest {
    /// Total simulated seconds to jump (default: `blocks` seconds).
    #[serde(default)]
    pub seconds: Option<u64>,
    /// Liquidation checks inside the jump (default 1).
    #[serde(default)]
    pub n: Option<u64>,
}

#[derive(Debug, Serialize)]
pub(crate) struct AdvanceResponse {
    pub advanced_ms: u64,
    pub blocks: u64,
    pub liquidations: Vec<LiquidationReport>,
}

#[derive(Debug, Serialize)]
pub(crate) struct LiquidationReport {
    pub positions_closed: Vec<String>,
    pub account_value: Decimal,
    pub maintenance: Decimal,
}

/// The scenario clock, on the control plane: the offset from wall time, the
/// scenario instant it produces, and the wall clock it is measured against.
#[derive(Debug, Serialize)]
pub(crate) struct ClockView {
    pub offset_ms: i64,
    pub sim_ms: u64,
    pub wall_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClockRequest {
    /// The scenario clock's offset from wall time, in milliseconds (signed).
    pub offset_ms: i64,
}

fn clock_view(state: &ApiState, offset_ms: i64) -> Result<ClockView> {
    let wall_ms = crate::now_ms();
    Ok(ClockView {
        offset_ms,
        sim_ms: state.sim.clock(wall_ms)?,
        wall_ms,
    })
}

/// Read the scenario clock. Before this route the accumulated offset was
/// invisible: a persisted jump silently moved every funding boundary and
/// liquidation evaluation (measured 2026-11-22: +1,991,000 ms).
pub(crate) async fn get_clock(State(state): State<Arc<ApiState>>) -> Result<Json<ClockView>> {
    Ok(Json(clock_view(&state, state.sim.clock_offset()?)?))
}

/// Set the scenario clock's offset (signed, persisted). `0` returns the sim to
/// wall time without touching accounts — the complement to `/control/reset`,
/// which blanks the venue. A forward jump's crossed boundaries are charged by
/// the next tick; a backward jump cannot re-charge.
pub(crate) async fn set_clock(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<ClockRequest>,
) -> Result<Json<ClockView>> {
    let offset = state.sim.set_clock_offset(req.offset_ms)?;
    Ok(Json(clock_view(&state, offset)?))
}

pub(crate) async fn advance(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<AdvanceRequest>,
) -> Result<Json<AdvanceResponse>> {
    let blocks = req.n.unwrap_or(1);
    let seconds = req.seconds.unwrap_or(blocks);
    let outcome = state.sim.advance(&state.feed, seconds, blocks)?;
    Ok(Json(AdvanceResponse {
        advanced_ms: outcome.advanced_ms,
        blocks: outcome.blocks,
        liquidations: outcome
            .liquidations
            .into_iter()
            .map(|l| LiquidationReport {
                positions_closed: l.positions_closed,
                account_value: l.account_value,
                maintenance: l.maintenance,
            })
            .collect(),
    }))
}

// ---- set_funding / set_book ----------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetFundingRequest {
    pub coin: String,
    /// The hourly rate to own; absent = hand back to live.
    #[serde(default)]
    pub rate: Option<Decimal>,
    /// Absolute epoch-millisecond deadline for the override. A funding-only
    /// scenario that is never handed back would otherwise persist across
    /// restarts and keep paying a synthetic rate forever. Absent keeps the
    /// legacy no-deadline behaviour; a deadline in the past is refused.
    #[serde(default)]
    pub expires_ms: Option<u64>,
}

#[derive(Debug, Serialize)]
pub(crate) struct SetFundingResponse {
    pub coin: String,
    pub owned: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_ms: Option<u64>,
}

pub(crate) async fn set_funding(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<SetFundingRequest>,
) -> Result<Json<SetFundingResponse>> {
    match req.rate {
        None => {
            state.feed.clear_funding(&req.coin)?;
            Ok(Json(SetFundingResponse {
                coin: req.coin,
                owned: false,
                rate: None,
                expires_ms: None,
            }))
        }
        Some(rate) => {
            require_tracked(&state.feed, &req.coin)?;
            // The venue's published rate is clamped to ±4 %/h. A scenario
            // outside that band is not a market state the real venue can
            // produce; admitting it would let a stress test price a risk the
            // venue itself cannot reach.
            let cap = Decimal::new(4, 2);
            if rate.abs() > cap {
                return Err(Error::bad_request(format!(
                    "funding rate {rate} is outside the venue's ±4 %/h band"
                )));
            }
            if let Some(deadline) = req.expires_ms {
                if deadline <= crate::now_ms() {
                    return Err(Error::bad_request(format!(
                        "funding override deadline {deadline} is not in the future"
                    )));
                }
            }
            state.feed.own_funding(&req.coin, rate, req.expires_ms)?;
            tracing::info!(coin = %req.coin, rate = %rate, expires_ms = ?req.expires_ms, "control: funding override");
            Ok(Json(SetFundingResponse {
                coin: req.coin,
                owned: true,
                rate: Some(rate),
                expires_ms: req.expires_ms,
            }))
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetBookRequest {
    pub coin: String,
    /// The scripted levels (`[[bids], [asks]]`, ≤20 per side); absent = hand
    /// back to live depth.
    #[serde(default)]
    pub levels: Option<[Vec<Level>; 2]>,
}

#[derive(Debug, Serialize)]
pub(crate) struct SetBookResponse {
    pub coin: String,
    pub owned: bool,
    pub levels: usize,
}

pub(crate) async fn set_book(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<SetBookRequest>,
) -> Result<Json<SetBookResponse>> {
    match req.levels {
        None => {
            state.feed.clear_book(&req.coin)?;
            Ok(Json(SetBookResponse {
                coin: req.coin,
                owned: false,
                levels: 0,
            }))
        }
        Some(levels) => {
            require_tracked(&state.feed, &req.coin)?;
            for side in &levels {
                if side.len() > 20 {
                    return Err(Error::bad_request(format!(
                        "l2Book serves ≤20 levels per side (got {})",
                        side.len()
                    )));
                }
            }
            let book = L2Book {
                coin: req.coin.clone(),
                time: crate::now_ms(),
                levels,
                spread: None,
            };
            let count = book.levels[0].len() + book.levels[1].len();
            state.feed.own_book(&book)?;
            Ok(Json(SetBookResponse {
                coin: req.coin,
                owned: true,
                levels: count,
            }))
        }
    }
}

// ---- accounts ------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetAccountRequest {
    pub address: Address,
    pub state: AccountSeed,
}

/// The control read shape: the served clearinghouse fields + the spot side +
/// the mode (hl_mock-compatible; the same numbers `/info` serves).
#[derive(Debug, Serialize)]
pub struct StateResponse {
    #[serde(flatten)]
    pub(crate) clearinghouse: ClearinghouseState,
    pub(crate) balances: Vec<SpotBalance>,
    pub(crate) abstraction: UserAbstraction,
}

impl StateResponse {
    fn of(state: &ApiState, address: Address) -> Result<Self> {
        let clearinghouse =
            super::info::clearinghouse_of(state, address)?.ok_or_else(|| Error::NotFound {
                what: format!("{address} is not a simulated account"),
            })?;
        let account = state.sim.account(address)?.ok_or_else(|| Error::NotFound {
            what: format!("{address} is not a simulated account"),
        })?;
        Ok(Self {
            clearinghouse,
            balances: crate::render::spot_balances(&account),
            abstraction: super::info::abstraction_of(&account),
        })
    }
}

pub(crate) async fn set_account(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<SetAccountRequest>,
) -> Result<Json<StateResponse>> {
    state.sim.set_account(req.address, req.state)?;
    Ok(Json(StateResponse::of(&state, req.address)?))
}

#[derive(Debug, Serialize)]
pub(crate) struct ClearAccountResponse {
    pub address: String,
    /// Whether an account existed and was removed.
    pub removed: bool,
    /// True when the request was a `dry_run`: nothing was removed.
    pub dry_run: bool,
}

/// `POST /control/clear_account/{address}`: remove one account entirely —
/// fixture, balances and positions. The explicit recovery door for a control
/// patch that must not survive into the next measurement. Destructive, so it
/// requires `{"confirm":"clear_account"}`; a bare probe is refused.
pub(crate) async fn clear_account(
    State(state): State<Arc<ApiState>>,
    Path(address): Path<Address>,
    Json(request): Json<ConfirmRequest>,
) -> Result<Json<ClearAccountResponse>> {
    request.require("clear_account").map_err(Error::bad_request)?;
    if request.dry_run {
        return Ok(Json(ClearAccountResponse {
            address: format!("{address:#x}"),
            removed: false,
            dry_run: true,
        }));
    }
    let removed = state.sim.clear_account(address)?;
    Ok(Json(ClearAccountResponse {
        address: format!("{address:#x}"),
        removed,
        dry_run: false,
    }))
}

/// `POST /control/clear_fixture/{address}`: drop the control-fixture
/// provenance while keeping the account's balances and positions. Use this
/// after a **setup** patch whose state is the intended live state; a balance
/// patch is cleared with `clear_account` and re-funded.
pub(crate) async fn clear_fixture(
    State(state): State<Arc<ApiState>>,
    Path(address): Path<Address>,
    Json(request): Json<ConfirmRequest>,
) -> Result<Json<ClearAccountResponse>> {
    request.require("clear_fixture").map_err(Error::bad_request)?;
    if request.dry_run {
        return Ok(Json(ClearAccountResponse {
            address: format!("{address:#x}"),
            removed: false,
            dry_run: true,
        }));
    }
    let removed = state.sim.clear_control_fixture(address)?;
    Ok(Json(ClearAccountResponse {
        address: format!("{address:#x}"),
        removed,
        dry_run: false,
    }))
}

// ---- agent ----------------------------------------------------------------

/// `POST /control/agent`'s body: the account plus the agent wallet to register
/// on it. The fields are spelled out and unknown ones refused, like every
/// control: a typo'd address must not silently register on the wrong account.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AgentRequest {
    /// The account the agent operates (the unified margin agent's address).
    pub address: Address,
    /// The agent wallet (the key's derived address).
    pub agent: Address,
    /// The key name HyperCore carries (`trading valid_until …`). Empty means
    /// the real venue's `approveAgent` default (no name).
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct AgentResponse {
    pub address: Address,
    pub agent: Address,
    pub name: String,
    /// The account's agents after the write, in the `extraAgents` shape —
    /// the read-back the caller verifies.
    pub agents: Vec<serde_json::Value>,
}

/// Register one agent wallet on one account — the operations door for the
/// fresh-account CoreWriter race. A creation batch that funds a brand-new
/// unified agent sends its `addApiWallet` in the account's first block, and
/// HyperCore refuses a CoreWriter action from an account that did not exist
/// before the block; the venue never learns the key and every signed order is
/// refused. The real repair is the contract's permissionless
/// `sendAgentRegistration` follow-up (the keeper retries it with an
/// `extraAgents` read-back); on a deployment whose implementation predates that
/// function, this control is the same effect CoreWriter would have accepted —
/// one account, one agent, nothing else touched. It is the `note_agent` the
/// bridge runs for action 9, named as a control so the repair is visible in the
/// control log.
pub(crate) async fn agent(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<AgentRequest>,
) -> Result<Json<AgentResponse>> {
    if state.sim.account(req.address)?.is_none() {
        return Err(Error::NotFound {
            what: format!("{} is not a simulated account", req.address),
        });
    }
    state.sim.note_agent(req.address, req.agent, &req.name)?;
    let agents = state
        .sim
        .agents_of(req.address)
        .into_iter()
        .map(|(wallet, name)| {
            serde_json::json!({
                "address": format!("{wallet:#x}"),
                "name": name,
                "validUntil": 0u64,
            })
        })
        .collect::<Vec<_>>();
    tracing::info!(address = %req.address, agent = %req.agent, name = %req.name, agents = agents.len(), "sim agent registration");
    Ok(Json(AgentResponse {
        address: req.address,
        agent: req.agent,
        name: req.name,
        agents,
    }))
}

/// hl_mock's `POST /control/state/{address}`: the body is the state patch; the
/// answer is the resolved **control view** (the fixture where the scenario owns
/// it, the sim's derivation where it does not). `/info` keeps serving the live
/// view — the two are deliberately different: the control read is "what the
/// scenario set" (the consumer's `resolved_equity` assertions read it), the info read
/// is the venue's live report.
pub(crate) async fn post_state(
    State(state): State<Arc<ApiState>>,
    Path(address): Path<Address>,
    Json(seed): Json<AccountSeed>,
) -> Result<Json<AccountSeed>> {
    state.sim.set_account(address, seed)?;
    control_state(&state, address).map(Json)
}

/// hl_mock's `GET /control/state/{address}`: the resolved control view. An
/// address the sim has never seen answers hl_mock's default (mode `disabled`,
/// the empty account) — a 404 would break the read-back pattern the harness
/// uses (`venue_account()` asserts success).
pub(crate) async fn get_state(
    State(state): State<Arc<ApiState>>,
    Path(address): Path<Address>,
) -> Result<Json<AccountSeed>> {
    control_state(&state, address).map(Json)
}

/// The resolved control view for `address` — `/control/state`'s one builder.
/// Read-time evaluation runs first, like every account-scoped read.
fn control_state(state: &ApiState, address: Address) -> Result<AccountSeed> {
    state.sim.evaluate(&state.feed)?;
    let Some(account) = state.sim.account(address)? else {
        let empty = Account {
            mode: UserAbstraction::Disabled,
            ..Default::default()
        };
        return Ok(control_view(None, &empty, &state.feed, state.sim.rules())?);
    };
    let fixture = state.sim.control_fixture(address)?;
    Ok(control_view(fixture.as_ref(), &account, &state.feed, state.sim.rules())?)
}

