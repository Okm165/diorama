//! The matching lane: a devnet order fills against the **real book** — the
//! live depth the feed caches — with per-level consumption (the COW
//! analogue), or rests, or arms as a trigger; cancels, modifies, schedule
//! cancels and the isolated-margin moves live here too. The plan's identity
//! (I3): an order moves the *book*, never the *mark*; the pricing oracle
//! moves only by an explicit crash. The trader's own state moves the way the
//! venue's would: size and size-weighted entry update, a reducing fill
//! realizes its PnL into the perp balance (the measured identity
//! `accountValue == totalRawUsd + Σ signed positionValue` stays exact), and
//! the initial margin follows `|szi|·mark/leverage`.
//!
//! Scope, named rather than implied: the signature is accepted but never
//! verified (the devnet has no keys — the anvil-impersonation analogue), and
//! the depth is the served book's (the live book minus what the devnet
//! already consumed, so a second order sees the first one's impact).
use crate::mode::MarginMode;
use crate::id::AccountId;
use crate::instrument::Registry;
use super::ledger::{FillLiquidation, FillRecord, Forced, LiquidationMethod, Liquidity};
use crate::rules::{CloseFee, DeployerScale, FeeSchedule, OrderRules, Rates};
use super::validate::{validate_order, validate_trigger_side};
use super::Sim;
use crate::error::Refusal;
use crate::{Error, Result};
use crate::scope::scope_of;
use crate::book::Consumption;
use crate::market::Market;
use crate::book::Book;
use alloy_primitives::Address;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// The docs' default open-order limit (the rate-limits page); the volume
/// bonus (one per 5M USDC traded, capped at 5000) is not modeled.
const OPEN_ORDER_LIMIT: usize = 1000;

/// One order: the venue's own fields, decoded from either surface (the
/// control route's body or the `/exchange` action).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct Order {
    pub coin: String,
    pub is_buy: bool,
    pub size: Decimal,
    /// The limit price (absent = market: fill whatever the book gives).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_px: Option<Decimal>,
    #[serde(default)]
    pub tif: Tif,
    #[serde(default)]
    pub reduce_only: bool,
    /// The client order id (echoed; it also addresses cancels/modifies and
    /// resting orders, as the venue's does).
    #[serde(default)]
    pub cloid: Option<alloy_primitives::B128>,
    /// A trigger order (`t.trigger`): armed instead of walked, fired by the
    /// tick when the mark crosses.
    #[serde(default)]
    pub trigger: Option<Trigger>,
}

impl Order {
    /// The side, converted from the wire's `is_buy` once.
    pub fn side(&self) -> Side {
        Side::of(self.is_buy)
    }

    /// The reduce-only flag, converted from the wire once.
    pub fn reduce(&self) -> Reduce {
        if self.reduce_only {
            Reduce::Only
        } else {
            Reduce::Any
        }
    }
}

/// Time in force (docs: `"Alo" | "Ioc" | "Gtc"`). The two wire encodings live
/// here, one home each (the venue's `tif` strings and the CoreWriter byte).
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Tif {
    #[default]
    Ioc,
    /// Rests on the book; the crossing part still fills immediately (docs:
    /// "GTC orders have no special behavior").
    Gtc,
    /// Post-only: a crossing order is canceled instead of matching (docs);
    /// the refusal carries the bbo in the venue's own string.
    Alo,
}

impl Tif {
    /// The venue's wire spelling (docs: `"Alo" | "Ioc" | "Gtc"`; an unknown
    /// one is `None`, refused by name at the caller).
    pub fn from_wire(tif: &str) -> Option<Tif> {
        match tif {
            "Ioc" => Some(Tif::Ioc),
            "Gtc" => Some(Tif::Gtc),
            "Alo" => Some(Tif::Alo),
            _ => None,
        }
    }

    /// The CoreWriter byte (docs, action 1: `1` Alo, `2` Gtc, `3` Ioc).
    pub fn from_corewriter(tif: u8) -> Option<Tif> {
        match tif {
            1 => Some(Tif::Alo),
            2 => Some(Tif::Gtc),
            3 => Some(Tif::Ioc),
            _ => None,
        }
    }
}

/// A trigger order's parameters (docs: `t.trigger`).
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Trigger {
    pub is_market: bool,
    pub trigger_px: Decimal,
    pub tpsl: Tpsl,
}

/// Take-profit / stop-loss (docs).
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Tpsl {
    Tp,
    Sl,
}

/// How a cancel is requested: the terminal status to record, and whether the
/// wire's `fast` flag rode it — the venue rejects a fast cancel that refers
/// to a trigger order (docs), checked where the order is known.
#[derive(Clone, Copy)]
struct CancelMode {
    status: TerminalStatus,
    speed: CancelSpeed,
}

/// The wire's `fast` flag, named (docs: a fast cancel must not refer to a
/// trigger order).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CancelSpeed {
    Normal,
    Fast,
}

impl CancelSpeed {
    /// The wire's `fast` flag (the venue's own shape), converted once here.
    pub fn of(fast: bool) -> Self {
        if fast {
            CancelSpeed::Fast
        } else {
            CancelSpeed::Normal
        }
    }
}

/// The wire's `alwaysPlace` flag (the modify actions), converted once here:
/// with [`AlwaysPlace::RequiresCancel`] the cancel must succeed, the new order
/// must be non-trigger and an executable Gtc is overridden to Alo (docs); with
/// [`AlwaysPlace::Regardless`] the placement happens even if the cancel fails.
#[derive(Clone, Copy)]
pub enum AlwaysPlace {
    RequiresCancel,
    Regardless,
}

impl AlwaysPlace {
    /// The wire's `alwaysPlace` flag, converted once at the boundary.
    pub fn of(always: bool) -> Self {
        if always {
            AlwaysPlace::Regardless
        } else {
            AlwaysPlace::RequiresCancel
        }
    }
}

/// The `scheduleCancel` action's time: arm the dead-man's switch, or clear it
/// (the docs' absent-time form).
#[derive(Clone, Copy)]
pub enum ScheduleCancel {
    At(u64),
    Clear,
}

impl ScheduleCancel {
    /// The wire's optional `time`, converted once at the boundary.
    pub fn of(time: Option<u64>) -> Self {
        match time {
            Some(t) => ScheduleCancel::At(t),
            None => ScheduleCancel::Clear,
        }
    }
}

/// Whether an order may only reduce the position (the wire's `reduce_only`,
/// named): a reduce-only order frees margin instead of using it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reduce {
    Only,
    Any,
}

impl<'de> Deserialize<'de> for Reduce {
    /// Reads both spellings: the wire's `reduce_only` flag (the compact
    /// payloads and the pre-enum state files) and the enum's own name.
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Flag(bool),
            Named(String),
        }
        match Wire::deserialize(deserializer)? {
            Wire::Flag(true) => Ok(Reduce::Only),
            Wire::Flag(false) => Ok(Reduce::Any),
            Wire::Named(name) => match name.as_str() {
                "only" => Ok(Reduce::Only),
                "any" => Ok(Reduce::Any),
                other => Err(serde::de::Error::custom(format!(
                    "unknown reduce {other:?}"
                ))),
            },
        }
    }
}

pub use crate::side::Side;

/// The refusal of a post-only order without a limit price (spot and perp
/// alike): a market order cannot rest.
const POST_ONLY_NEEDS_LIMIT: &str = "Post only order needs a limit price (a market order cannot rest).";

/// Move a finished order into the bounded terminal history (`orderStatus`
/// answers for filled and canceled orders, as the venue's does).
fn terminalize(
    terminal: &mut std::collections::BTreeMap<u64, TerminalOrder>,
    order: RestingOrder,
    status: TerminalStatus,
    (limit, now_ms): (usize, u64),
) {
    // The order carries what filled; the terminal row copies it (one source,
    // never a caller-passed figure that can disagree with the order).
    let filled_sz = order.filled_sz;
    let avg = super::account::ratio_or(order.filled_ntl, order.filled_sz, Decimal::ZERO);
    let oid = order.oid;
    terminal.insert(
        oid,
        TerminalOrder {
            order,
            status,
            filled_sz,
            avg_px: avg,
            status_ms: now_ms,
        },
    );
    while terminal.len() > limit {
        let Some(first) = terminal.keys().next().copied() else {
            break;
        };
        terminal.remove(&first);
    }
}

/// The docs' leverage constraints: "Leverage can be set by a user to any
/// integer between 1 and the max leverage" (margining); the exchange
/// endpoint's updateLeverage is "subject to leverage constraints on that
/// coin"; a strict-isolated or no-cross asset "does not allow cross margin".
/// One position's leverage-mode switch: the leverage fields and the initial
/// margin, then the margin moving across the boundary — converting to
/// isolated parks it on the position (an isolated position always carries its
/// margin: the waterfall's per-leg check reads it), converting back returns
/// it to the cross balance.
fn switch_position_mode(
    balance: &mut Decimal,
    p: &mut super::account::Position,
    mode: MarginMode,
    leverage: u32,
) -> Result<()> {
    let was_isolated = p.leverage == MarginMode::Isolated;
    let initial = super::account::div(
        super::account::mul(p.szi.abs(), p.entry_px, "margin notional")?,
        Decimal::from(leverage),
        "margin notional",
    )?;
    p.leverage = mode;
    p.leverage_value = leverage;
    p.margin_used = initial;
    if matches!(mode, MarginMode::Cross) {
        *balance = super::account::add(
            *balance,
            std::mem::take(&mut p.isolated_margin),
            "isolated margin return",
        )?;
    } else if !was_isolated {
        *balance = super::account::sub(*balance, initial, "isolated margin allocation")?;
        p.isolated_margin = initial;
    }
    Ok(())
}

/// The venue's default for a coin the account never set a leverage on
/// (measured on the real `activeAssetData` of accounts with no position, on
/// every dex): cross at the asset's max leverage capped at 20x, and for an
/// isolated-only market (`noCross`/`strictIsolated`) isolated at that value.
/// A market listed with fractions caps it at what its own default initial
/// fraction allows instead (Lighter's `default_initial_margin_fraction`).
pub fn default_leverage(
    coin: &str,
    meta: &Registry,
) -> super::account::LeverageSetting {
    /// The venue's default leverage cap for a new account's coin.
    const DEFAULT_LEVERAGE_CAP: u32 = 20;
    let max = super::account::max_leverage(coin, Some(meta)).unwrap_or(1);
    // A market listed with fractions names its own default (its default
    // initial fraction); an unreadable one falls back to the cap.
    let cap = meta
        .instrument(coin)
        .and_then(|asset| asset.fractions)
        .and_then(|fractions| fractions.default_leverage(coin).ok())
        .unwrap_or(DEFAULT_LEVERAGE_CAP);
    super::account::LeverageSetting {
        mode: if super::account::isolated_only(coin, Some(meta)) {
            MarginMode::Isolated
        } else {
            MarginMode::Cross
        },
        leverage: max.clamp(1, cap),
    }
}

fn validate_leverage(
    coin: &str,
    mode: MarginMode,
    leverage: u32,
    meta: Option<&Registry>,
) -> Result<()> {
    if leverage == 0 {
        return Err(Error::bad_request("leverage must be at least 1"));
    }
    if let Some(max) = super::account::max_leverage(coin, meta) {
        if leverage > max {
            return Err(Error::bad_request(format!(
                "leverage {leverage} exceeds {coin}'s max leverage {max}"
            )));
        }
    }
    if matches!(mode, MarginMode::Cross) && super::account::isolated_only(coin, meta)
    {
        return Err(Error::bad_request(format!(
            "{coin} does not allow cross margin (docs: margin modes)"
        )));
    }
    Ok(())
}

/// One order's initial margin requirement: notional over the account's
/// leverage, the notional at the *mark* (docs, margining: "The margin
/// required to open a position is `position_size * mark_price / leverage`";
/// robust price indices: mark "is used for margining, liquidations,
/// triggering TP/SL, and computing unrealized pnl"). Reduce-only orders free
/// margin instead of using it.
pub fn order_requirement(
    sz: Decimal,
    px: Decimal,
    leverage: u32,
    reduce: Reduce,
) -> Result<Decimal> {
    if matches!(reduce, Reduce::Only) {
        return Ok(Decimal::ZERO);
    }
    Ok(super::account::mul(sz, px, "order notional")? / Decimal::from(leverage.max(1)))
}



/// The fee multiplier of `coin`'s market: its deployer's scale and growth
/// mode as the instrument registry carries them (the meta's
/// `deployerFeeScale` and `growthMode: "enabled"`), under the venue's rule
/// ([`DeployerScale`]). A coin the meta does not carry, or one with no scale,
/// pays the base rates.
pub fn dex_fee_multiplier(
    deployer: &DeployerScale,
    meta: Option<&Registry>,
    coin: &str,
) -> Decimal {
    let asset = meta.and_then(|m| m.instrument(coin));
    let scale = asset.and_then(|a| a.deployer_scale);
    let growth = asset.is_some_and(|a| a.growth_mode);
    deployer.multiplier(scale, growth)
}

/// The perp rates `coin` trades at: the market's own when its listing names
/// them (Lighter's per-market `taker_fee`/`maker_fee`), else the schedule's
/// base rates scaled by the market's deployer ([`dex_fee_multiplier`]).
pub fn perp_rates(fees: &FeeSchedule, meta: Option<&Registry>, coin: &str) -> Rates {
    if let Some(own) = meta.and_then(|m| m.instrument(coin)).and_then(|a| a.fee_rates) {
        return own;
    }
    let scale = dex_fee_multiplier(&fees.deployer, meta, coin);
    Rates {
        taker: fees.perp.taker * scale,
        maker: fees.perp.maker * scale,
    }
}

/// One liquidation close the ladder sends to the book: the coin, the size,
/// the limit (`None`: a market order) and what it is charged.
pub struct LiquidationClose<'a> {
    pub coin: &'a str,
    pub size: Decimal,
    pub limit: Option<Decimal>,
    pub fee: CloseFee,
}

impl LiquidationClose<'_> {
    /// The reduce-only IOC that closes a position held in `direction`: at the
    /// limit, or whatever the book gives (partial fills ok).
    fn order(&self, direction: super::account::Direction) -> Order {
        Order {
            coin: self.coin.to_string(),
            is_buy: direction.entry_side().flip().is_buy(),
            size: self.size,
            limit_px: self.limit,
            tif: Tif::Ioc,
            reduce_only: true,
            cloid: None,
            trigger: None,
        }
    }

    /// The fee on a fill of `size` at `px` by an order on `side`: a rate on
    /// the notional (zero when the rate is: nothing is charged, as a close
    /// with no fee always was), or up to a cap of it out of the fill's
    /// improvement on the limit (none without a limit, none at the limit).
    fn fee_on(&self, size: Decimal, px: Decimal, by: Side) -> Result<Decimal> {
        let rate = match self.fee {
            CloseFee::Notional(rate) | CloseFee::Improvement { cap: rate, .. } => rate,
        };
        if rate.is_zero() || size.is_zero() {
            return Ok(Decimal::ZERO);
        }
        let notional = super::account::mul(size, px, super::account::FILL_NOTIONAL)?;
        let charged = super::account::mul(notional, rate, "liquidation fee")?;
        let CloseFee::Improvement { .. } = self.fee else {
            return Ok(charged);
        };
        let Some(limit) = self.limit else {
            return Ok(Decimal::ZERO);
        };
        let better = match by {
            Side::Sell => super::account::sub(px, limit, "liquidation improvement")?,
            Side::Buy => super::account::sub(limit, px, "liquidation improvement")?,
        };
        let improvement = super::account::mul(better.max(Decimal::ZERO), size, "liquidation improvement")?;
        Ok(charged.min(improvement))
    }

    /// Who the fee is paid to (`None`: no one keeps it).
    fn fee_to(&self) -> Option<AccountId> {
        match self.fee {
            CloseFee::Notional(_) => None,
            CloseFee::Improvement { to, .. } => Some(to),
        }
    }
}

/// Tenths of a basis point per unit: the fee rate is `f / 100_000`.
const BUILDER_FEE_DENOMINATOR: u64 = 100_000;

/// The builder fee an order carries (docs: `{"b": address, "f": tenths of a
/// basis point}`): every fill of the order charges `notional * f / 100_000`
/// on top of the exchange fee. Stored on a resting order too, so a later
/// maker fill charges it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct BuilderFee {
    pub builder: Address,
    pub f: u64,
}

impl BuilderFee {
    /// The charge a fill of `notional` owes this builder.
    pub fn charge(self, notional: Decimal) -> Result<BuilderCharge> {
        let rate = super::account::div(
            Decimal::from(self.f),
            Decimal::from(BUILDER_FEE_DENOMINATOR),
            "builder fee rate",
        )?;
        Ok(BuilderCharge {
            builder: self.builder,
            amount: super::account::mul(notional, rate, "builder fee")?,
        })
    }
}

/// One fill's builder fee, computed: debited from the filled account with the
/// exchange fee, credited to the builder's perp balance when the builder is a
/// simulated account, and recorded on the ledger fill as `builderFee`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuilderCharge {
    pub builder: Address,
    pub amount: Decimal,
}

/// Who is placing, the builder fee their order carries, and the placement's
/// instant (the sim clock, read once: its order row and every fill it makes
/// carry it, QA #25): what every placement step needs, kept as one argument.
#[derive(Debug, Clone, Copy)]
struct Placer {
    address: AccountId,
    builder: Option<BuilderFee>,
    at: u64,
}

/// A resting **spot** order's balance reservation: the `hold` the venue
/// serves in `spotClearinghouseState` while the order rests (a buy reserves
/// quote at its limit, a sell reserves the base it sells). Carried on the
/// order so a cancel can release it without re-resolving the pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpotHold {
    pub token: u32,
    pub amount: Decimal,
}

/// A resting order (the devnet's own book): the venue's openOrders row plus
/// the account that placed it. Persisted with the scenario — a restart keeps
/// the book.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RestingOrder {
    pub oid: u64,
    pub account: AccountId,
    pub coin: String,
    /// The side (a file from before the enum, `isBuy`, lacks it and is
    /// refused: audit X4 item 9).
    pub side: Side,
    /// The limit price (a resting order always has one).
    pub px: Decimal,
    /// The remaining size.
    pub sz: Decimal,
    pub orig_sz: Decimal,
    /// Whether the order may only reduce (a file from before the enum,
    /// `reduceOnly`, lacks it and is refused).
    pub reduce: Reduce,
    pub tif: Tif,
    #[serde(default)]
    pub cloid: Option<alloy_primitives::B128>,
    #[serde(default)]
    pub trigger: Option<Trigger>,
    pub placed_ms: u64,
    /// What has filled so far (the venue reports a partial fill then the
    /// remainder's state in `orderStatus`).
    #[serde(default)]
    pub filled_sz: Decimal,
    #[serde(default)]
    pub filled_ntl: Decimal,
    /// The builder fee the order was placed with: every later fill (a maker
    /// fill on the book or the tick, a fired trigger) charges it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builder: Option<BuilderFee>,
    /// The spot balance reservation (`None` on a perp order). Older state
    /// files read back with none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spot_hold: Option<SpotHold>,
}

/// The venue's terminal order states (orderStatus): what happened to an order
/// that no longer rests.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TerminalStatus {
    Filled,
    Canceled,
    /// The venue's `marginCanceled`: the resting order died at match time
    /// because its account could not carry the fill.
    #[serde(rename = "marginCanceled")]
    MarginCanceled,
    /// The venue's `triggered`: a trigger order that fired. Its own oid ends
    /// here (the resulting market order carries the fill under its cloid); the
    /// real venue serves `triggered`, not `canceled`, for this order.
    Triggered,
    /// Refused at placement, of this kind: Hyperliquid records such an order
    /// under its own `…Rejected` labels (`iocCancelRejected`,
    /// `tickRejected`, `rejected`, …; Info endpoint, orderStatus), nothing
    /// filled ([`Sim::record_rejected`]).
    Rejected(Refusal),
}

/// One terminal order (a bounded history so `orderStatus` can answer for a
/// filled/canceled order, as the venue does).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TerminalOrder {
    pub order: RestingOrder,
    pub status: TerminalStatus,
    /// What actually filled (a partial then canceled, or the full size).
    pub filled_sz: Decimal,
    pub avg_px: Decimal,
    pub status_ms: u64,
}

/// What a fill took (the response shape both surfaces serve).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Fill {
    pub total_sz: Decimal,
    pub avg_px: Decimal,
    /// The levels consumed, as the feed recorded them (the ownership write).
    pub consumed: Vec<Consumption>,
    pub oid: u64,
}

/// What a placement produced: the venue's `filled` status if anything filled
/// (the remainder of a Gtc/Alo rests and shows in `openOrders`), else the
/// `resting` status.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Placed {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fill: Option<Fill>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resting: Option<u64>,
}

/// What a partial take hands to its resting remainder: the order's own oid and
/// what already filled. The venue gives **one order one oid**, so the take's
/// fill and the remainder's resting order are the same order: `origSz` is the
/// whole order, `sz` the remainder, and `filled_sz`/`filled_ntl` carry the take
/// so a later terminal report has the order's true average price.
#[derive(Debug, Clone, Copy)]
struct RestCarry {
    oid: u64,
    filled_sz: Decimal,
    filled_ntl: Decimal,
}

/// A spot order worth less than the venue's $10 (both planes' minimum), in
/// the venue's words: [`Refusal::BelowMinimum`].
fn spot_below_minimum() -> Error {
    Error::refused(Refusal::BelowMinimum, "Order value is too small: the venue's minimum is 10 USD.")
}

/// The resting-only outcome (a trigger armed, an ALO posted): no fill.
fn resting_only(oid: u64) -> Placed {
    Placed {
        fill: None,
        resting: Some(oid),
    }
}

impl Sim {
    /// `place`: the venue's order entry, end to end — validations, the
    /// immediate take against the served book *and* the devnet's own resting
    /// orders (fees on both sides), the remainder resting (Gtc/Alo), or the
    /// trigger armed (no walk; the tick fires it when the mark crosses).
    pub fn place(&self, feed: &dyn Market, address: impl Into<AccountId>, req: &Order) -> Result<Placed> {
        self.place_with_builder(feed, address.into(), req, None)
    }

    /// `place` for an order that carries a builder fee: the approval and the
    /// cap are the caller's gate (`authorize_builder`); here the fee rides the
    /// order into its fills (the immediate take) and its resting remainder
    /// (the later maker fills).
    #[allow(clippy::too_many_lines)] // one placement decision: validate, take, rest the remainder, terminate
    pub fn place_with_builder(
        &self,
        feed: &dyn Market,
        address: AccountId,
        req: &Order,
        builder: Option<BuilderFee>,
    ) -> Result<Placed> {
        let placer = Placer { address, builder, at: self.event_ms()? };
        // A spot pair is a market with its own settlement: no leverage, no
        // funding, no positions — the fill moves tokens in the spot ledger.
        if let Some(pair) = feed.spot_pair(&req.coin) {
            return self.place_spot(feed, placer, req, &pair);
        }
        let meta = feed.registry_for_lookup(&req.coin);
        let position_szi = self.signed_position(address, &req.coin)?;
        let capped = cap_reduce_only(req, position_szi);
        let req = capped.as_ref().unwrap_or(req);
        validate_order(feed, meta.as_ref(), &self.rules().orders, req, position_szi)?;
        self.pre_place_refusals(feed, address, req, meta.as_ref())?;
        // A trigger arms instead of walking.
        if let Some(trigger) = req.trigger {
            if trigger.trigger_px <= Decimal::ZERO {
                return Err(Error::refused(Refusal::TriggerPrice, "Invalid TP/SL price."));
            }
            validate_trigger_side(feed, req, &trigger)?;
            let px = req.limit_px.unwrap_or(trigger.trigger_px);
            self.require_order_margin(feed, address, req, (px, req.size))?;
            let oid = self.rest_order(placer, req, (px, req.size))?;
            self.metrics
                .triggers_armed_total
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::info!(account = %address, coin = %req.coin, oid, "trigger order armed");
            return Ok(resting_only(oid));
        }
        // Post-only: a crossing order is canceled instead of matching (docs).
        if req.tif == Tif::Alo {
            let oid = self.place_alo(feed, placer, req)?;
            return Ok(resting_only(oid));
        }
        // A marketable GTC is refused whole before it trades a slice (see
        // `require_marketable_gtc_margin`).
        self.require_marketable_gtc_margin(feed, address, req)?;
        // The venue's self-trade rule: the taker's own crossing resting orders
        // are expired, not matched.
        self.expire_self_crossing(address, feed, req)?;
        // A Gtc/Alo that does not cross rests without a take (the venue's
        // behavior: nothing to match, so the order simply joins the book).
        let take = req.tif == Tif::Ioc || crosses(feed, req, &self.resting_orders(None)?);
        let fill = if take {
            Some(self.order_with_builder(feed, placer, req)?)
        } else {
            None
        };
        let filled_sz = fill.as_ref().map_or(Decimal::ZERO, |f| f.total_sz);
        let remainder = req.size - filled_sz;
        // **The remainder resumes the same order.** The venue gives one oid to
        // an order, so a marketable order's take and its resting remainder share
        // it. A fresh oid here split one order into two (measured 2026-11-23: a
        // marketable GTC filled under oid 629 and rested under 630, so
        // `orderStatus(629)` -- the oid the client was handed -- answered
        // `unknownOid`). The take's oid is the order's identity.
        let carry = match &fill {
            Some(f) => Some(RestCarry {
                oid: f.oid,
                filled_sz: f.total_sz,
                filled_ntl: super::account::mul(f.total_sz, f.avg_px, "filled notional")?,
            }),
            None => None,
        };
        // A remainder the account can no longer carry is canceled, never
        // reported as a failed order: the take is a fact. With the up-front
        // check above this is the rare intra-order case (a mark moved between
        // the check and the fill), and the client must not be told an order it
        // was filled on did not happen.
        let resting = match self.rest_remainder(feed, placer, req, remainder, carry) {
            Ok(resting) => resting,
            Err(error) if filled_sz > Decimal::ZERO => {
                tracing::warn!(
                    account = %address,
                    coin = %req.coin,
                    %error,
                    "resting remainder canceled: margin no longer available after the take"
                );
                None
            }
            Err(error) => return Err(error),
        };
        // **An order that never rests still ends** (see `record_terminal`).
        if resting.is_none() {
            if let Some(fill) = &fill {
                self.record_terminal(placer, req, fill, remainder)?;
            }
        }
        Ok(Placed { fill, resting })
    }

    /// **The whole order's margin is checked before it matches.** A marketable
    /// GTC fills part and rests the remainder; checking only the remainder after
    /// the take answered "Insufficient margin to place order." to a client that
    /// had already been filled (measured 2026-11-23: a 120-lot SNDK GTC took
    /// 11.988 and then failed). The venue refuses an order it cannot carry
    /// without trading any of it, so the full size is reserved at the order's
    /// own price up front. Only an opening GTC can take and rest: an IOC is
    /// checked on its fill, an ALO never crosses, a reduce-only needs no margin.
    fn require_marketable_gtc_margin(
        &self,
        feed: &dyn Market,
        address: AccountId,
        req: &Order,
    ) -> Result<()> {
        if req.tif == Tif::Gtc && !req.reduce_only {
            if let Some(px) = req.limit_px {
                self.require_order_margin(feed, address, req, (px, req.size))?;
            }
        }
        Ok(())
    }

    /// Record the terminal state of an order that never rested: `Filled` when
    /// the take covered the order (or a GTC filled whole), `Canceled` for an
    /// IOC's unfilled remainder (or a remainder the account could not carry).
    /// The row is what `orderStatus` answers from and what `orderUpdates`
    /// diffs to push `filled`/`canceled`; without it the order is invisible to
    /// both after its fills.
    fn record_terminal(
        &self,
        placer: Placer,
        req: &Order,
        fill: &Fill,
        remainder: Decimal,
    ) -> Result<()> {
        let status = if remainder <= Decimal::ZERO {
            TerminalStatus::Filled
        } else {
            TerminalStatus::Canceled
        };
        let filled_ntl = super::account::mul(fill.total_sz, fill.avg_px, "filled notional")?;
        let order = RestingOrder {
            oid: fill.oid,
            account: placer.address,
            coin: req.coin.clone(),
            side: req.side(),
            px: req.limit_px.unwrap_or(fill.avg_px),
            sz: remainder.max(Decimal::ZERO),
            orig_sz: req.size,
            reduce: req.reduce(),
            tif: req.tif,
            cloid: req.cloid,
            trigger: req.trigger,
            placed_ms: placer.at,
            filled_sz: fill.total_sz,
            filled_ntl,
            builder: placer.builder,
            spot_hold: None,
        };
        let limit = self.terminal_orders;
        self.mutate_state(|st| {
            terminalize(&mut st.terminal, order, status, (limit, placer.at));
            Ok(())
        })
    }

    /// Record an order its venue refused at placement, as Hyperliquid does
    /// (measured 2026-12-10 in a public `historicalOrders`: an IOC that did
    /// not match is one row, status `iocCancelRejected`, its own oid, `sz`
    /// its whole `origSz`, `statusTimestamp` its `timestamp`): a terminal row
    /// under a fresh oid, the order as asked (its cloid kept), nothing
    /// filled, [`TerminalStatus::Rejected`] of `refusal`, bounded with the
    /// rest of the terminal history. Called by the adapter of a venue that
    /// records its refusals; Lighter's keeps its own order records. Returns
    /// the oid. Mutates the sim's state.
    pub fn record_rejected(&self, address: impl Into<AccountId>, req: &Order, refusal: Refusal) -> Result<u64> {
        let oid = self.next_oid()?;
        let at = self.event_ms()?;
        let order = RestingOrder {
            oid,
            account: address.into(),
            coin: req.coin.clone(),
            side: req.side(),
            px: req.limit_px.unwrap_or(Decimal::ZERO),
            sz: req.size,
            orig_sz: req.size,
            reduce: req.reduce(),
            tif: req.tif,
            cloid: req.cloid,
            trigger: req.trigger,
            placed_ms: at,
            filled_sz: Decimal::ZERO,
            filled_ntl: Decimal::ZERO,
            builder: None,
            spot_hold: None,
        };
        let limit = self.terminal_orders;
        self.mutate_state(|st| {
            terminalize(&mut st.terminal, order, TerminalStatus::Rejected(refusal), (limit, at));
            Ok(())
        })?;
        Ok(oid)
    }

    /// `place` for a **spot pair**: the same served book is the executable
    /// depth, but the fill moves tokens in the spot ledger instead of opening
    /// a position. An IOC takes at the taker fee; `Gtc`/`Alo` rest with their
    /// balance held (`spotClearinghouseState.hold`) and fill as makers at the
    /// maker fee when the book crosses them (the tick's passive spot lane).
    #[allow(
        clippy::too_many_lines,
        reason = "one placement path: validate, walk, settle, record, consume — read top to bottom in order"
    )]
    fn place_spot(
        &self,
        feed: &dyn Market,
        placer: Placer,
        req: &Order,
        pair: &crate::market::SpotPair,
    ) -> Result<Placed> {
        if req.trigger.is_some() {
            return Err(Error::bad_request(
                "Trigger orders are not served for spot on this mirror.",
            ));
        }
        if req.reduce_only {
            return Err(Error::bad_request(
                "Reduce-only is a perp order type; a spot sell spends the balance it owns.",
            ));
        }
        if req.size <= Decimal::ZERO {
            return Err(Error::bad_request("Order size must be positive."));
        }
        if let Some(px) = req.limit_px {
            if px <= Decimal::ZERO {
                return Err(Error::bad_request("Order price must be positive."));
            }
        }
        let base = feed
            .spot_token(pair.tokens[0])
            .ok_or(Error::Warming)?;
        let quote = feed
            .spot_token(pair.tokens[1])
            .ok_or(Error::Warming)?;
        if req.size.normalize().scale() > u32::from(base.sz_decimals) {
            return Err(Error::bad_request(format!(
                "Order size has more than {} decimals for {}.",
                base.sz_decimals, pair.name
            )));
        }
        // The venue's price rule, the same body the perp lane applies (8
        // decimals of headroom on a spot pair instead of 6).
        if let Some(px) = req.limit_px {
            super::validate::validate_price(
                &req.coin,
                px,
                u32::from(base.sz_decimals),
                super::validate::SPOT_MAX_DECIMALS,
            )?;
        }
        // Post-only on a spot pair: the point of the order is the maker fee,
        // so an order that would take is refused (the venue's string, with the
        // bbo), never quietly filled as a taker. A non-crossing order rests
        // with its balance held, exactly like a Gtc remainder.
        if req.tif == Tif::Alo {
            let Some(px) = req.limit_px else {
                return Err(Error::refused(Refusal::PostOnly, POST_ONLY_NEEDS_LIMIT));
            };
            let own = self.resting_orders(Some(placer.address))?;
            if crosses(feed, req, &own) {
                let bbo = bbo(feed, &req.coin, req.side())
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "none".into());
                tracing::warn!(coin = %req.coin, bbo = %bbo, "post-only refused");
                return Err(Error::refused(Refusal::PostOnly, format!(
                    "Post only order would have immediately matched, bbo was {bbo}."
                )));
            }
            let value = super::account::mul(req.size, px, "spot order value")?;
            if value < Decimal::from(10) {
                return Err(spot_below_minimum());
            }
            let oid = self
                .rest_spot_remainder(placer, req, req.size, (&base, &quote), None)?
                .ok_or_else(|| Error::refused(Refusal::PostOnly, "Post only order could not rest."))?;
            return Ok(Placed {
                fill: None,
                resting: Some(oid),
            });
        }
        let book = feed.book(&req.coin, self.now()).ok_or(Error::Warming)?;
        // The venue's self-trade rule first (it releases holds via cancel):
        // the taker's own crossing resting orders are expired, not matched.
        self.expire_self_crossing(placer.address, feed, req)?;
        let resting: Vec<RestingOrder> = self
            .resting_orders(None)?
            .into_iter()
            .filter(|r| r.coin == req.coin)
            .collect();
        let (legs, filled, avg_px) = walk(&book, req, &resting)?;
        // An IOC that takes nothing has no remainder to cancel. The venue refuses
        // it with its own no-match vocabulary; leaving it as `(no fill, no rest)`
        // made the wire answer "an internal state" to a perfectly ordinary
        // no-match (measured 2026-11-23 on `@107`, while the same order as Gtc
        // filled).
        if req.tif == Tif::Ioc && filled <= Decimal::ZERO {
            return Err(Error::refused(Refusal::NoLiquidity, match req.limit_px {
                Some(_) => "Order could not immediately match against any resting orders.",
                None => "No liquidity available for market order.",
            }));
        }
        let notional = super::account::mul(filled, avg_px, super::account::FILL_NOTIONAL)?;
        // The venue's minimum order value is $10 (both planes), on the
        // **order**: a non-crossing Gtc takes nothing yet still rests, so its
        // value is its own size at its limit.
        let order_value = if filled > Decimal::ZERO {
            notional
        } else {
            super::account::mul(
                req.size,
                req.limit_px.unwrap_or(Decimal::ONE),
                "spot order value",
            )?
        };
        if order_value < Decimal::from(10) {
            return Err(spot_below_minimum());
        }
        let fee = super::account::mul(notional, self.rules.fees.spot.taker, "spot taker fee")?;
        // The wire pair `fee`/`feeToken` is in the received token's units. A
        // resting (unfilled) order has no price and records no fill; keep the
        // quote figure there so the unfilled path never divides by zero.
        let fee_recorded = if filled.is_zero() {
            fee
        } else {
            super::account::spot_fee_in_received(fee, avg_px, req.side())?
        };
        let builder = placer.builder.map(|b| b.charge(notional)).transpose()?;
        let base_ref = crate::market::TokenRef {
            index: base.index,
            coin: &base.name,
        };
        let quote_ref = crate::market::TokenRef {
            index: quote.index,
            coin: &quote.name,
        };
        let effect = if filled > Decimal::ZERO {
            self.with_account_now(placer.address, feed, |account| {
                super::account::settle_spot_fill(
                    account,
                    base_ref,
                    quote_ref,
                    req.side(),
                    filled,
                    avg_px,
                    fee,
                )
            })?
        } else {
            super::ledger::FillEffect {
                start_position: Decimal::ZERO,
                closed_pnl: Decimal::ZERO,
                dir: "Resting",
            }
        };
        // The resting spot makers this take consumed: their token legs settle
        // here (holds released pro rata), never in the perp path.
        let maker_sz = self.settle_spot_makers(feed, req, &legs, placer.at)?;
        let oid = self.next_oid()?;
        let facts = super::account::FillFacts {
            coin: req.coin.clone(),
            side: req.side(),
            size: filled,
            px: avg_px,
            leverage: 1,
            mode: MarginMode::Cross,
            reduce: Reduce::Any,
            fee: fee_recorded,
            builder,
        };
        if filled > Decimal::ZERO {
            self.record_fill_at(
                placer.address,
                placer.at,
                &FillRecord {
                    forced: None,
                    facts: &facts,
                    effect,
                    oid,
                    cloid: req.cloid,
                    liquidity: Liquidity::Taker,
                    fee_token: if req.side() == Side::Buy { &base.name } else { &quote.name },
                },
            )?;
            for leg in &legs {
                if let Candidate::Live(c) = leg {
                    feed.consume(c.clone())?;
                }
            }
            self.credit_builder(builder, scope_of(&req.coin))?;
            self.metrics
                .orders_filled_total
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.metrics
                .fees_charged_total
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.mark_dirty()?;
        let fill = (filled > Decimal::ZERO).then(|| Fill {
            total_sz: filled,
            avg_px,
            consumed: legs
                .iter()
                .filter_map(|leg| match leg {
                    Candidate::Live(c) => Some(c.clone()),
                    Candidate::Maker { .. } => None,
                })
                .collect(),
            oid,
        });
        // The remainder rests with its balance held: a buy reserves quote at
        // its limit, a sell reserves the base it sells (the venue's spot
        // `hold`, served in spotClearinghouseState).
        let remainder = req.size - filled - maker_sz;
        // The remainder continues the same order: the take's oid and fill ride
        // into it (see `RestCarry`).
        let carry = (filled > Decimal::ZERO).then_some(RestCarry {
            oid,
            filled_sz: filled,
            filled_ntl: notional,
        });
        let resting =
            self.rest_spot_remainder(placer, req, remainder, (&base, &quote), carry)?;
        Ok(Placed { fill, resting })
    }

    /// The maker legs a spot take consumed: each resting order's token legs
    /// settle against its own hold (a buy maker spends its reserved quote and
    /// receives the base net of the maker fee; a sell the reverse), its size
    /// shrinks, and a fully filled order leaves the book. Returns the size
    /// the resting side absorbed (it is not the taker's fill).
    #[allow(
        clippy::too_many_lines,
        reason = "one maker settlement path: shrink the order, settle the tokens, record the fill — read top to bottom"
    )]
    fn settle_spot_makers(
        &self,
        feed: &dyn Market,
        req: &Order,
        legs: &[Candidate],
        at: u64,
    ) -> Result<Decimal> {
        let pair = feed.spot_pair(&req.coin).ok_or(Error::Warming)?;
        let base = feed.spot_token(pair.tokens[0]).ok_or(Error::Warming)?;
        let quote = feed.spot_token(pair.tokens[1]).ok_or(Error::Warming)?;
        let mut absorbed = Decimal::ZERO;
        for leg in legs {
            let Candidate::Maker { oid, maker, px, sz } = leg else {
                continue;
            };
            absorbed += sz;
            let notional = super::account::mul(*sz, *px, "spot maker notional")?;
            // The order's own side decides the token flow; its traits are the
            // resting order's, not the taker's.
            let (side, hold, reduce, cloid, builder) = self.with_state(|st| {
                let r = st.resting.get_mut(oid).filter(|r| r.account == *maker).ok_or_else(|| {
                    Error::bad_request("the maker's resting order vanished mid-match")
                })?;
                r.sz -= sz;
                r.filled_sz += sz;
                r.filled_ntl += notional;
                let out = (r.side, r.spot_hold, r.reduce, r.cloid, r.builder);
                // The reservation follows the remaining size (the settlement
                // below releases the filled slice from the account's hold).
                if let Some(hold) = r.spot_hold {
                    r.spot_hold = Some(SpotHold {
                        token: hold.token,
                        amount: if r.side == Side::Buy {
                            super::account::mul(r.sz, r.px, "spot hold notional")?
                        } else {
                            r.sz
                        },
                    });
                }
                if r.sz <= Decimal::ZERO {
                    let done = st.resting.remove(oid).expect("just read");
                    terminalize(&mut st.terminal, done, TerminalStatus::Filled, (self.terminal_orders, at));
                }
                Ok(out)
            })?;
            let fee = super::account::mul(notional, self.rules.fees.spot.maker, "spot maker fee")?;
            let fee_recorded = super::account::spot_fee_in_received(fee, *px, side)?;
            let builder = builder.map(|b| b.charge(notional)).transpose()?;
            let effect = self.with_account_now(*maker, feed, |account| {
                super::account::settle_spot_maker(
                    account,
                    side,
                    hold,
                    *px,
                    notional,
                    *sz,
                    fee,
                    crate::market::TokenRef { index: base.index, coin: &base.name },
                    crate::market::TokenRef { index: quote.index, coin: &quote.name },
                )
            })?;
            let facts = super::account::FillFacts {
                coin: req.coin.clone(),
                side,
                size: *sz,
                px: *px,
                leverage: 1,
                mode: MarginMode::Cross,
                reduce,
                fee: fee_recorded,
                builder,
            };
            self.record_fill_at(
                *maker,
                at,
                &FillRecord {
                    forced: None,
                    facts: &facts,
                    effect,
                    oid: *oid,
                    cloid,
                    liquidity: Liquidity::Maker,
                    fee_token: if side == Side::Buy { &base.name } else { &quote.name },
                },
            )?;
            self.credit_builder(builder, scope_of(&req.coin))?;
            self.metrics
                .orders_filled_total
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.metrics
                .fees_charged_total
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(absorbed)
    }

    /// Reserve the remainder's balance and rest it (a Gtc or post-only spot
    /// order). The tokens carry their served names: the reserve creates the
    /// entry when the account never held the token.
    #[allow(clippy::too_many_arguments)] // one hold-and-rest call: the pair's tokens and the carried take are distinct inputs
    fn rest_spot_remainder(
        &self,
        placer: Placer,
        req: &Order,
        remainder: Decimal,
        tokens: (&crate::market::SpotToken, &crate::market::SpotToken),
        carry: Option<RestCarry>,
    ) -> Result<Option<u64>> {
        if !matches!(req.tif, Tif::Gtc | Tif::Alo) || remainder <= Decimal::ZERO {
            return Ok(None);
        }
        let Some(px) = req.limit_px else {
            return Ok(None); // a market order cannot rest
        };
        let reserved = match req.side() {
            Side::Buy => super::account::mul(remainder, px, "spot hold notional")?,
            Side::Sell => remainder,
        };
        let token = match req.side() {
            Side::Buy => crate::market::TokenRef { index: tokens.1.index, coin: &tokens.1.name },
            Side::Sell => crate::market::TokenRef { index: tokens.0.index, coin: &tokens.0.name },
        };
        self.with_account(placer.address, |account| {
            super::account::spot_reserve(account, token, reserved)
        })?;
        let oid = self.rest_order_at(placer, req, (px, remainder), carry)?;
        self.with_state(|st| {
            if let Some(r) = st.resting.get_mut(&oid) {
                r.spot_hold = Some(SpotHold { token: token.index, amount: reserved });
            }
            Ok(())
        })?;
        Ok(Some(oid))
    }

    /// The pre-place refusals (reduce-only, the open-order limit, the
    /// open-interest cap, the margin-tier limit): each gate's reason is the
    /// venue's refusal envelope.
    fn pre_place_refusals(
        &self,
        feed: &dyn Market,
        address: AccountId,
        req: &Order,
        meta: Option<&Registry>,
    ) -> Result<()> {
        self.reduce_only_refusal(address, req)?;
        if let Some(reason) = self.open_order_limit_refusal(address)? {
            tracing::warn!(coin = %req.coin, "order refused: open-order limit");
            return Err(Error::bad_request(reason));
        }
        if let Some(reason) = self.oi_cap_refusal(feed, address, req)? {
            tracing::warn!(coin = %req.coin, "order refused: open interest cap");
            return Err(Error::bad_request(reason));
        }
        if let Some(reason) = self.tier_limit_refusal(feed, meta, address, req)? {
            tracing::warn!(coin = %req.coin, "order refused: margin tier limit");
            return Err(Error::refused(Refusal::Margin, reason));
        }
        Ok(())
    }

    /// The venue's reduce-only placement rule (docs, error responses: `Order /
    /// ReduceOnly`): an order that cannot reduce the position it names is
    /// refused now rather than resting into a fill it could never make. A
    /// flat account has nothing to reduce, and the position's own side would
    /// increase it.
    fn reduce_only_refusal(&self, address: AccountId, req: &Order) -> Result<()> {
        if !req.reduce_only {
            return Ok(());
        }
        let old = self.position_szi(address, &req.coin)?;
        let signed = req.size * req.side().sign();
        if super::account::same_direction(old, signed) {
            tracing::warn!(coin = %req.coin, "order refused: reduce-only cannot reduce");
            return Err(Error::refused(
                Refusal::ReduceOnly,
                "Reduce only order would increase position.",
            ));
        }
        Ok(())
    }

    /// The account's signed position in `coin` (0 when none): the reduce-only
    /// guard's and the passive-fill lane's shared read.
    pub fn position_szi(&self, address: impl Into<AccountId>, coin: &str) -> Result<Decimal> {
        let address: AccountId = address.into();
        Ok(self
            .account(address)?
            .and_then(|a| a.positions.get(coin).map(|p| p.szi))
            .unwrap_or(Decimal::ZERO))
    }

    /// The match-time re-margin: the maker's *current* available
    /// margin (value minus the positions' margin minus the account's other
    /// open orders' reservations) must cover the order's own requirement.
    pub fn remargin_ok(&self, feed: &dyn Market, r: &RestingOrder) -> Result<bool> {
        let meta = feed.registry_for_lookup(&r.coin);
        let leverage = self.leverage_for(r.account, &r.coin, meta.as_ref())?;
        let requirement = order_requirement(r.sz, feed.mark_or(&r.coin, r.px), leverage, r.reduce)?;
        let Some(available) =
            self.available_for(feed, r.account, scope_of(&r.coin), Some(r.oid))?
        else {
            // A resting order whose account vanished has nothing to re-margin
            // against: cancel it at match time, never fill it unmargined.
            return Ok(false);
        };
        Ok(available >= requirement)
    }

    /// A Gtc remainder rests (after the venue's order-margin check); anything
    /// else, or a filled order, rests nothing.
    #[allow(clippy::too_many_arguments)] // the market, the placer, the order, its remainder and the carried take are distinct inputs
    fn rest_remainder(
        &self,
        feed: &dyn Market,
        placer: Placer,
        req: &Order,
        remainder: Decimal,
        carry: Option<RestCarry>,
    ) -> Result<Option<u64>> {
        if req.tif != Tif::Gtc || remainder <= Decimal::ZERO {
            return Ok(None);
        }
        let Some(px) = req.limit_px else {
            return Ok(None); // a market order cannot rest
        };
        self.require_order_margin(feed, placer.address, req, (px, remainder))?;
        Ok(Some(self.rest_order_at(placer, req, (px, remainder), carry)?))
    }

    /// The venue's order margin (docs: `availableToTrade` accounts for open
    /// orders): a resting order reserves its own initial margin at its price,
    /// and the placement is refused with the venue's own string when the
    /// account cannot carry it.
    pub fn require_order_margin(
        &self,
        feed: &dyn Market,
        address: impl Into<AccountId>,
        req: &Order,
        resting_at: (Decimal, Decimal),
    ) -> Result<()> {
        let address: AccountId = address.into();
        if req.reduce_only {
            return Ok(());
        }
        let (px, sz) = resting_at;
        let meta = feed.registry_for_lookup(&req.coin);
        let leverage = self.leverage_for(address, &req.coin, meta.as_ref())?;
        let requirement =
            order_requirement(sz, feed.mark_or(&req.coin, px), leverage, Reduce::Any)?;
        let Some(available) = self.available_for(feed, address, scope_of(&req.coin), None)?
        else {
            return Err(Error::bad_request(format!(
                "account {address} is not simulated (deal or seed it before placing orders)"
            )));
        };
        if available < requirement {
            return Err(Error::refused(Refusal::Margin, "Insufficient margin to place order."));
        }
        Ok(())
    }

    /// The account's free margin on one dex (the venue's `availableToTrade`):
    /// value minus the positions' margin minus the open orders' reservations
    /// at the marks, all of that dex. One home: the placement check, the
    /// match-time re-margin and the served `activeAssetData` read the same
    /// figure. `exclude_oid` skips one resting order (the re-margin's own);
    /// `None` = no account state.
    pub fn available_for(
        &self,
        feed: &dyn Market,
        address: impl Into<AccountId>,
        dex: &str,
        exclude_oid: Option<u64>,
    ) -> Result<Option<Decimal>> {
        let address: AccountId = address.into();
        let Some(account) = self.account(address)? else {
            return Ok(None);
        };
        let v = super::account::view(&account, feed, &self.rules, dex)?;
        let reserved = self.reserved_margin(address, exclude_oid, feed, dex)?;
        // A unified account's spot collateral is margin even though the served
        // perp summary excludes it; `available_margin` is the one fold.
        let available = super::account::available_margin(&account, feed, dex, &v)?;
        Ok(Some(super::account::sub(
            available,
            reserved,
            "available margin",
        )?))
    }

    /// The account's open orders' reserved margin (their notional over the
    /// account's leverage, at the *mark* — the margining price; a warming mark
    /// falls back to the order's own price; reduce-only orders reserve
    /// nothing). `exclude_oid` skips the order under check; only the dex's own
    /// orders reserve against its ledger.
    pub fn reserved_margin(
        &self,
        account: impl Into<AccountId>,
        exclude_oid: Option<u64>,
        feed: &dyn Market,
        dex: &str,
    ) -> Result<Decimal> {
        let account: AccountId = account.into();
        let mut total = Decimal::ZERO;
        for r in self.resting_orders(Some(account))? {
            if Some(r.oid) == exclude_oid || r.reduce == Reduce::Only || scope_of(&r.coin) != dex
            {
                continue;
            }
            let leverage =
                self.leverage_for(account, &r.coin, feed.registry_for_lookup(&r.coin).as_ref())?;
            let px = feed.mark_or(&r.coin, r.px);
            total = super::account::add(
                total,
                order_requirement(r.sz, px, leverage, Reduce::Any)?,
                "reserved margin",
            )?;
        }
        Ok(total)
    }

    /// A liquidation's book close: the same walk as an order, at the
    /// ladder's limit (`None`: a market order) and fee (Hyperliquid's: none —
    /// docs: "there is no clearance fee on liquidations"), with no opening
    /// probe (the venue closes regardless of the resulting margin).
    #[allow(clippy::too_many_lines)] // the walk and its liquidation-ledger record: one close
    pub fn liquidate_position(
        &self,
        feed: &dyn Market,
        address: AccountId,
        close: &LiquidationClose<'_>,
    ) -> Result<Fill> {
        let coin = close.coin;
        let meta = feed.registry_for_lookup(coin);
        let direction = self
            .account(address)?
            .and_then(|a| {
                a.positions
                    .get(coin)
                    .map(super::account::Position::direction)
            })
            .ok_or_else(|| Error::NotFound {
                what: format!("position {coin} for {address} (liquidation)"),
            })?;
        let req = close.order(direction);
        // The venue's self-trade rule reaches this close too: the account's
        // own crossed resting orders are expired, not matched (the same
        // docs sentence; the close is a market order to the book).
        self.expire_self_crossing(address, feed, &req)?;
        let resting = self.resting_orders(None)?;
        let held = self.signed_position(address, coin)?;
        let checks = (meta.as_ref(), &self.rules().orders);
        let (legs, filled, avg_px) = walk_served_book(feed, checks, &req, &resting, held)?;
        let leverage = self.leverage_for(address, coin, meta.as_ref())?;
        let mut facts =
            super::account::FillFacts::close(coin, req.side(), filled, avg_px, leverage);
        facts.fee = close.fee_on(filled, avg_px, req.side())?;
        let effect = self.with_account_now(address, feed, |account| {
            super::account::apply_fill(account, &facts, meta.as_ref())
        })?;
        let oid = self.next_oid()?;
        let at = self.event_ms()?;
        self.record_fill_at(
            address,
            at,
            &FillRecord {
                forced: Some(Forced::Liquidation(FillLiquidation::new(
                    address,
                    feed.mark_or(coin, avg_px),
                    LiquidationMethod::Market,
                ))),
                facts: &facts,
                effect,
                oid,
                cloid: None,
                liquidity: Liquidity::Taker,
                fee_token: &feed.fee_token_of_coin(coin),
            },
        )?;
        self.settle_legs(feed, &req, &legs, (meta.as_ref(), at))?;
        self.pay_close_fee(close, facts.fee)?;
        self.mark_dirty()?;
        Ok(Fill {
            total_sz: filled,
            avg_px,
            consumed: Vec::new(),
            oid,
        })
    }

    /// Pay a liquidation close's fee to whoever the close names (no one: it
    /// was only charged).
    fn pay_close_fee(&self, close: &LiquidationClose<'_>, fee: Decimal) -> Result<()> {
        let Some(to) = close.fee_to().filter(|_| !fee.is_zero()) else {
            return Ok(());
        };
        self.with_account(to, |a| a.credit_perp(scope_of(close.coin), fee, "liquidation fee"))?;
        Ok(())
    }

    /// Drop the resting orders whose makers cannot carry their fill right
    /// now, canceling them (the venue's `marginCanceled` status).
    fn remargin_makers(
        &self,
        feed: &dyn Market,
        req: &Order,
        resting: Vec<RestingOrder>,
    ) -> Result<Vec<RestingOrder>> {
        let mut kept = Vec::with_capacity(resting.len());
        for r in resting {
            let crosses = r.coin == req.coin
                && r.side != req.side()
                && r.trigger.is_none()
                && match req.limit_px {
                    None => true,
                    Some(limit) => match req.side() {
                        Side::Buy => r.px <= limit,
                        Side::Sell => r.px >= limit,
                    },
                };
            if !crosses {
                kept.push(r);
                continue;
            }
            if self.remargin_ok(feed, &r)? {
                kept.push(r);
            } else {
                tracing::warn!(account = %r.account, oid = r.oid, coin = %r.coin, "resting order canceled at match time (marginCanceled)");
                self.margin_cancel(r.account, &r.coin, r.oid)?;
            }
        }
        Ok(kept)
    }

    /// A post-only placement: refuses with the venue's own string (and the
    /// bbo) when it would cross, or when the account cannot margin it
    /// (`require_order_margin`), else rests.
    fn place_alo(&self, feed: &dyn Market, placer: Placer, req: &Order) -> Result<u64> {
        let Some(px) = req.limit_px else {
            return Err(Error::refused(Refusal::PostOnly, POST_ONLY_NEEDS_LIMIT));
        };
        let resting = self.resting_orders(Some(placer.address))?;
        if crosses(feed, req, &resting) {
            let bbo = bbo(feed, &req.coin, req.side())
                .map(|p| p.to_string())
                .unwrap_or_else(|| "none".into());
            tracing::warn!(coin = %req.coin, bbo = %bbo, "post-only refused");
            return Err(Error::refused(Refusal::PostOnly, format!(
                "Post only order would have immediately matched, bbo was {bbo}."
            )));
        }
        // It rests, so it reserves its initial margin like any resting order.
        self.require_order_margin(feed, placer.address, req, (px, req.size))?;
        self.rest_order(placer, req, (px, req.size))
    }

    /// `order`: the immediate take — fill `req` for `address` against the
    /// served book plus the devnet's resting orders. The taker pays the taker
    /// fee; each maker's account is settled at their own price with the maker
    /// fee (no opening probe: the venue reserves margin at placement).
    pub fn order(&self, feed: &dyn Market, address: impl Into<AccountId>, req: &Order) -> Result<Fill> {
        let address: AccountId = address.into();
        self.order_with_builder(
            feed,
            Placer {
                address,
                builder: None,
                at: self.event_ms()?,
            },
            req,
        )
    }

    /// `order` for a placer whose order carries a builder fee: the fee is
    /// charged on this take's notional with the taker fee, and credited to
    /// the builder when it is a simulated account.
    #[allow(clippy::too_many_lines)] // one placement: validate, take, charge, credit
    fn order_with_builder(&self, feed: &dyn Market, placer: Placer, req: &Order) -> Result<Fill> {
        let address = placer.address;
        let meta = feed.registry_for_lookup(&req.coin);
        let resting = self.resting_orders(None)?;
        // The plan's rule: resting orders are re-margined at match time (the
        // oracle moves after placement). A maker whose account cannot carry
        // the fill is canceled (the venue's `marginCanceled`), never filled.
        let resting = self.remargin_makers(feed, req, resting)?;
        let position_szi = self.signed_position(address, &req.coin)?;
        let checks = (meta.as_ref(), &self.rules().orders);
        let (legs, filled, avg_px) = walk_served_book(feed, checks, req, &resting, position_szi)?;
        let setting = self.leverage_setting_for(address, &req.coin, meta.as_ref())?;
        let notional = super::account::mul(filled, avg_px, super::account::FILL_NOTIONAL)?;
        let facts = super::account::FillFacts {
            coin: req.coin.clone(),
            side: req.side(),
            size: filled,
            px: avg_px,
            leverage: setting.leverage,
            mode: setting.mode,
            reduce: req.reduce(),
            fee: super::account::mul(
                notional,
                perp_rates(&self.rules.fees, meta.as_ref(), &req.coin).taker,
                "taker fee",
            )?,
            builder: placer.builder.map(|b| b.charge(notional)).transpose()?,
        };
        let effect = self.land_fill(feed, address, &facts, meta.as_ref())?;
        self.credit_builder(facts.builder, scope_of(&req.coin))?;
        let oid = self.next_oid()?;
        self.record_fill_at(
            address,
            placer.at,
            &FillRecord {
                forced: None,
                facts: &facts,
                effect,
                oid,
                cloid: req.cloid,
                liquidity: Liquidity::Taker,
                fee_token: &feed.fee_token_of_coin(&req.coin),
            },
        )?;
        let consumed = self.settle_legs(feed, req, &legs, (meta.as_ref(), placer.at))?;
        self.metrics
            .orders_filled_total
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.metrics
            .fees_charged_total
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.mark_dirty()?;
        Ok(Fill {
            total_sz: filled,
            avg_px,
            consumed,
            oid,
        })
    }

    /// Settle the walk's legs: live levels are consumed (the impact lane);
    /// makers are paid their fill and their resting size reduced. Returns the
    /// live consumptions (the response's `consumed`).
    fn settle_legs(
        &self,
        feed: &dyn Market,
        req: &Order,
        legs: &[Candidate],
        (meta, at): (Option<&Registry>, u64),
    ) -> Result<Vec<Consumption>> {
        let mut consumed = Vec::new();
        for leg in legs {
            match leg {
                Candidate::Live(c) => {
                    feed.consume(c.clone())?;
                    consumed.push(c.clone());
                }
                Candidate::Maker { oid, maker, px, sz } => {
                    let setting = self.leverage_setting_for(*maker, &req.coin, meta)?;
                    let notional = super::account::mul(*sz, *px, "maker notional")?;
                    let (reduce, cloid, builder) = self.resting_traits(*oid)?;
                    let facts = super::account::FillFacts {
                        coin: req.coin.clone(),
                        side: req.side().flip(),
                        size: *sz,
                        px: *px,
                        leverage: setting.leverage,
                        mode: setting.mode,
                        reduce,
                        fee: super::account::mul(
                            notional,
                            perp_rates(&self.rules.fees, meta, &req.coin).maker,
                            "maker fee",
                        )?,
                        builder: builder.map(|b| b.charge(notional)).transpose()?,
                    };
                    let effect = self.with_account_now(*maker, feed, |account| {
                        super::account::apply_fill(account, &facts, meta)
                    })?;
                    self.credit_builder(facts.builder, scope_of(&req.coin))?;
                    self.record_fill_at(
                        *maker,
                        at,
                        &FillRecord {
                            forced: None,
                            facts: &facts,
                            effect,
                            oid: *oid,
                            cloid,
                            liquidity: Liquidity::Maker,
                            fee_token: &feed.fee_token_of_coin(&req.coin),
                        },
                    )?;
                    self.fill_resting(*oid, *sz, *px, at)?;
                    tracing::info!(maker = %maker, oid, "resting order filled");
                }
            }
        }
        Ok(consumed)
    }

    /// Reduce a resting order by a fill; a fully filled order moves to the
    /// terminal history (`orderStatus` reports it, as the venue does).
    fn fill_resting(&self, oid: u64, sz: Decimal, px: Decimal, at: u64) -> Result<()> {
        self.with_state(|st| {
            let Some(order) = st.resting.get_mut(&oid) else {
                return Ok(());
            };
            order.sz = order.sz.saturating_sub(sz);
            order.filled_sz = super::account::add(order.filled_sz, sz, "filled size")?;
            order.filled_ntl = super::account::add(
                order.filled_ntl,
                super::account::mul(sz, px, "filled notional")?,
                "filled notional",
            )?;
            if order.sz > Decimal::ZERO {
                // The reservation follows the remaining size: a maker
                // settlement releases the filled slice from the account's
                // hold, so a cancel of the remainder must release only what
                // the order still covers.
                if let Some(hold) = order.spot_hold {
                    order.spot_hold = Some(SpotHold {
                        token: hold.token,
                        amount: if order.side == Side::Buy {
                            super::account::mul(order.sz, order.px, "spot hold notional")?
                        } else {
                            order.sz
                        },
                    });
                }
                return Ok(());
            }
            let Some(done) = st.resting.remove(&oid) else {
                return Ok(());
            };
            terminalize(
                &mut st.terminal,
                done,
                TerminalStatus::Filled,
                (self.terminal_orders, at),
            );
            Ok(())
        })
    }

    /// The taker's own crossing resting orders are expired (the venue's
    /// self-trade rule: expire-maker, never a self-match).
    fn expire_self_crossing(&self, account: AccountId, feed: &dyn Market, req: &Order) -> Result<()> {
        let mine = self.resting_orders(Some(account))?;
        for r in mine {
            if r.coin != req.coin || r.side == req.side() || r.trigger.is_some() {
                continue;
            }
            let crosses = match req.limit_px {
                None => true,
                Some(limit) => match req.side() {
                    Side::Buy => r.px <= limit,
                    Side::Sell => r.px >= limit,
                },
            };
            if crosses {
                let _ = feed; // (the feed is the caller's context; no read needed)
                tracing::info!(account = %account, oid = r.oid, "self-crossing resting order expired (expire-maker)");
                self.cancel(account, &r.coin, r.oid, CancelSpeed::Normal)?;
            }
        }
        Ok(())
    }

    /// A resting order's reduce-only flag (a maker fill's reduce-only
    /// semantics), client id (its ledger entry's) and builder fee (a maker
    /// fill charges it too).
    fn resting_traits(&self, oid: u64) -> Result<RestingTraits> {
        Ok(self
            .state
            .lock()?
            .resting
            .get(&oid)
            .map_or((Reduce::Any, None, None), |r| {
                (r.reduce, r.cloid, r.builder)
            }))
    }

    /// Credit a fill's builder fee to the builder's ledger of the fill's dex
    /// (the fee is paid in that dex's collateral token). The builder is paid
    /// only when it is a simulated account (a touched address); an
    /// unsimulated builder is outside the sim, so the fee has already left the
    /// payer and is credited nowhere (the venue's builder wallet is not
    /// modeled). Never creates an account.
    pub fn credit_builder(&self, charge: Option<BuilderCharge>, dex: &str) -> Result<()> {
        let Some(charge) = charge else {
            return Ok(());
        };
        self.with_state(|st| {
            if let Some(account) = st.accounts.get_mut(&AccountId::from(charge.builder)) {
                account.credit_perp(dex, charge.amount, "builder fee credit")?;
            }
            Ok(())
        })?;
        self.touch();
        Ok(())
    }

    /// `updateLeverage`: the account's per-coin setting (docs: "subject to
    /// leverage constraints on that coin") — applied to an open position
    /// immediately, and kept for the next one.
    pub fn set_leverage(
        &self,
        address: impl Into<AccountId>,
        coin: &str,
        setting: super::account::LeverageSetting,
        meta: Option<&Registry>,
    ) -> Result<()> {
        let address: AccountId = address.into();
        let super::account::LeverageSetting { mode, leverage } = setting;
        validate_leverage(coin, mode, leverage, meta)?;
        self.with_account(address, |account| {
            account.leverage_settings.insert(
                coin.to_string(),
                super::account::LeverageSetting { mode, leverage },
            );
            if let Some(p) = account.positions.get_mut(coin) {
                // The mode switch moves margin to or from the coin's own dex
                // ledger (a disjoint borrow of the account's `perps`).
                let ledger = account
                    .perps
                    .entry(crate::scope::Scope::from(scope_of(coin)))
                    .or_default();
                switch_position_mode(&mut ledger.balance, p, mode, leverage)?;
            }
            Ok(())
        })
    }

    /// The venue's margin-tier cap (docs' string): at the position's current
    /// leverage the resulting notional must stay below the next tier down's
    /// lower bound.
    fn tier_limit_refusal(
        &self,
        feed: &dyn Market,
        meta: Option<&Registry>,
        address: AccountId,
        req: &Order,
    ) -> Result<Option<&'static str>> {
        let Some(table) = meta.and_then(|m| m.margin_table(&req.coin)) else {
            return Ok(None);
        };
        let leverage = self.leverage_for(address, &req.coin, meta)?;
        let bound = table
            .iter()
            .filter(|(_, max_leverage)| *max_leverage < leverage)
            .map(|(lower_bound, _)| *lower_bound)
            .min();
        let Some(bound) = bound else {
            return Ok(None);
        };
        let old = self
            .account(address)?
            .and_then(|a| a.positions.get(&req.coin).map(|p| p.szi.abs()))
            .unwrap_or(Decimal::ZERO);
        let Some(mark) = feed.mark(&req.coin) else {
            return Ok(None);
        };
        let resulting = super::account::mul(old.saturating_add(req.size), mark, "tier notional")?;
        Ok((resulting > bound).then_some(
            "Order would cause position to exceed margin tier limit at current leverage",
        ))
    }

    /// The venue's OI-cap refusal: a coin at its cap accepts only orders that
    /// reduce the position (the venue's own string).
    /// The docs' open-order limit (the rate-limits page: "Each user has a
    /// default open order limit of 1000 plus one additional order for every
    /// 5M USDC of volume, capped at a total of 5000 open orders"): the base
    /// 1000 is enforced; the volume bonus is not modeled (a named
    /// simplification — without it the limit subsumes the page's rule that a
    /// reduce-only or trigger order is rejected once 1000 others are open).
    fn open_order_limit_refusal(&self, address: AccountId) -> Result<Option<String>> {
        let open = self.resting_orders(Some(address))?.len();
        if open >= OPEN_ORDER_LIMIT {
            return Ok(Some(format!(
                "venue-sim: the open-order limit is {OPEN_ORDER_LIMIT} (docs: the default limit; the volume bonus is not modeled). See docs/INTEGRATION.md."
            )));
        }
        Ok(None)
    }

    fn oi_cap_refusal(
        &self,
        feed: &dyn Market,
        address: AccountId,
        req: &Order,
    ) -> Result<Option<&'static str>> {
        let old = self
            .account(address)?
            .and_then(|a| a.positions.get(&req.coin).map(|p| p.szi))
            .unwrap_or(Decimal::ZERO);
        let signed = req.size * req.side().sign();
        let increases = super::account::same_direction(old, signed);
        let Some(caps) = feed.open_interest_caps_of(scope_of(&req.coin)) else {
            // The cap set is unknown until the venue answers. Fail closed for
            // orders that could increase open interest; a risk-reducing order
            // cannot be the one the cap refuses.
            if !increases {
                return Ok(None);
            }
            return Ok(Some(
                "venue-sim: open-interest caps are not known yet (the market plane is warming); refusing an order that could increase open interest. See docs/INTEGRATION.md.",
            ));
        };
        if !caps.iter().any(|c| c == &req.coin) || !increases {
            return Ok(None);
        }
        // A price more aggressive than the oracle gets the docs' own string.
        let aggressive = req
            .limit_px
            .zip(feed.oracle(&req.coin))
            .is_some_and(|(px, oracle)| match req.side() {
                Side::Buy => px > oracle,
                Side::Sell => px < oracle,
            });
        Ok(Some(if aggressive {
            "Order rejected due to price more aggressive than oracle while at open interest cap"
        } else {
            "Order would increase open interest while open interest is capped"
        }))
    }

    /// The tick's passive fill (`fill_resting`, one implementation).
    pub fn fill_resting_pub(&self, oid: u64, sz: Decimal, px: Decimal) -> Result<()> {
        let at = self.event_ms()?;
        self.fill_resting(oid, sz, px, at)
    }

    /// Every resting order, or one account's (`openOrders`).
    pub fn resting_orders(&self, account: Option<AccountId>) -> Result<Vec<RestingOrder>> {
        self.with_state(|st| {
            Ok(st
                .resting
                .values()
                .filter(|r| account.is_none_or(|a| r.account == a))
                .cloned()
                .collect())
        })
    }

    /// Insert a resting order under a fresh oid.
    fn rest_order(&self, placer: Placer, req: &Order, at: (Decimal, Decimal)) -> Result<u64> {
        self.rest_order_at(placer, req, at, None)
    }

    /// Rest an order. `carry` is `Some` when this continues a marketable order's
    /// partial take: the remainder keeps the order's oid, `origSz` stays the
    /// whole order, and the take's filled size/notional ride along (so the
    /// order's terminal average is its true one). `None` allocates a fresh oid
    /// for a brand-new resting order.
    fn rest_order_at(
        &self,
        placer: Placer,
        req: &Order,
        at: (Decimal, Decimal),
        carry: Option<RestCarry>,
    ) -> Result<u64> {
        let (px, sz) = at;
        let account = placer.address;
        let (oid, orig_sz, filled_sz, filled_ntl) = match carry {
            Some(c) => (c.oid, req.size, c.filled_sz, c.filled_ntl),
            None => (self.next_oid()?, sz, Decimal::ZERO, Decimal::ZERO),
        };
        let order = RestingOrder {
            oid,
            account,
            coin: req.coin.clone(),
            side: req.side(),
            px,
            sz,
            orig_sz,
            reduce: req.reduce(),
            tif: req.tif,
            cloid: req.cloid,
            trigger: req.trigger,
            placed_ms: placer.at,
            filled_sz,
            filled_ntl,
            builder: placer.builder,
            spot_hold: None,
        };
        self.mutate_state(|st| {
            st.resting.insert(oid, order);
            Ok(())
        })?;
        tracing::info!(account = %account, coin = %req.coin, oid, px = %px, sz = %sz, "order resting");
        Ok(oid)
    }

    /// `cancel`: the venue's own refusal when the order is unknown to the
    /// caller (`Order was never placed, already canceled, or filled.`).
    /// A cancel; `fast` is the wire flag — the venue rejects a fast cancel
    /// that refers to a trigger order (docs), so the flag is checked where
    /// the order is known.
    pub fn cancel(
        &self,
        account: impl Into<AccountId>,
        coin: &str,
        oid: u64,
        speed: CancelSpeed,
    ) -> Result<()> {
        let account: AccountId = account.into();
        self.cancel_with(
            account,
            coin,
            oid,
            CancelMode {
                status: TerminalStatus::Canceled,
                speed,
            },
        )
    }

    /// The match-time margin cancel (the venue's `marginCanceled` status).
    pub fn margin_cancel(&self, account: impl Into<AccountId>, coin: &str, oid: u64) -> Result<()> {
        let account: AccountId = account.into();
        self.cancel_with(
            account,
            coin,
            oid,
            CancelMode {
                status: TerminalStatus::MarginCanceled,
                speed: CancelSpeed::Normal,
            },
        )
    }

    /// A trigger that fires ends its own oid with the venue's `triggered`
    /// status (docs' order-status list); the fill belongs to the resulting
    /// market order, which carries the trigger's cloid. Serving `canceled`
    /// here would read as the user's cancel on every fired stop.
    pub fn mark_triggered(&self, account: impl Into<AccountId>, coin: &str, oid: u64) -> Result<()> {
        let account: AccountId = account.into();
        self.cancel_with(
            account,
            coin,
            oid,
            CancelMode {
                status: TerminalStatus::Triggered,
                speed: CancelSpeed::Normal,
            },
        )
    }

    /// The cancel's one home: move the resting order to the terminal history
    /// under the given status.
    fn cancel_with(&self, account: AccountId, coin: &str, oid: u64, mode: CancelMode) -> Result<()> {
        let CancelMode { status, speed } = mode;
        let at = self.event_ms()?;
        self.with_state(|st| match st.resting.get(&oid) {
            Some(r) if r.account == account && r.coin == coin => {
                if matches!(speed, CancelSpeed::Fast) && r.trigger.is_some() {
                    return Err(Error::bad_request(
                        "Fast cancel cannot cancel a trigger order.",
                    ));
                }
                let Some(done) = st.resting.remove(&oid) else {
                    return Ok(());
                };
                // A spot order's reservation releases with the order: the
                // hold is the account's, keyed by the token the order stored.
                if let Some(h) = done.spot_hold {
                    if let Some(account) = st.accounts.get_mut(&done.account) {
                        if let Some(entry) = account.spot.get_mut(&h.token) {
                            entry.hold -= h.amount;
                            if entry.hold < Decimal::ZERO {
                                entry.hold = Decimal::ZERO;
                            }
                        }
                    }
                }
                terminalize(
                    &mut st.terminal,
                    done,
                    status,
                    (self.terminal_orders, at),
                );
                Ok(())
            }
            _ => Err(Error::bad_request(
                "Order was never placed, already canceled, or filled.",
            )),
        })?;
        self.mark_dirty()?;
        Ok(())
    }

    /// `cancelByCloid`: the same, addressed by the client id.
    pub fn cancel_by_cloid(
        &self,
        account: impl Into<AccountId>,
        coin: &str,
        cloid: alloy_primitives::B128,
        speed: CancelSpeed,
    ) -> Result<()> {
        let account: AccountId = account.into();
        let oid = self.with_state(|st| {
            Ok(st
                .resting
                .values()
                .find(|r| r.account == account && r.coin == coin && r.cloid == Some(cloid))
                .map(|r| r.oid))
        })?;
        match oid {
            Some(oid) => self.cancel(account, coin, oid, speed),
            None => Err(Error::bad_request(
                "Order was never placed, already canceled, or filled.",
            )),
        }
    }

    /// The resting order a status read may find (open), or its terminal
    /// record (filled/canceled).
    pub fn resting_by_oid(
        &self,
        account: impl Into<AccountId>,
        oid: u64,
    ) -> Result<Option<RestingOrder>> {
        let account: AccountId = account.into();
        self.with_state(|st| {
            Ok(st
                .resting
                .get(&oid)
                .filter(|r| r.account == account)
                .cloned())
        })
    }

    pub fn terminal_by_oid(
        &self,
        account: impl Into<AccountId>,
        oid: u64,
    ) -> Result<Option<TerminalOrder>> {
        let account: AccountId = account.into();
        self.with_state(|st| {
            Ok(st
                .terminal
                .get(&oid)
                .filter(|t| t.order.account == account)
                .cloned())
        })
    }

    /// The account's open orders and its terminal history: what
    /// `historicalOrders` serves (the handler puts them newest first).
    pub fn order_history(
        &self,
        account: impl Into<AccountId>,
    ) -> Result<(Vec<RestingOrder>, Vec<TerminalOrder>)> {
        let account: AccountId = account.into();
        self.with_state(|st| {
            Ok((
                st.resting
                    .values()
                    .filter(|r| r.account == account)
                    .cloned()
                    .collect(),
                st.terminal
                    .values()
                    .filter(|t| t.order.account == account)
                    .cloned()
                    .collect(),
            ))
        })
    }

    pub fn resting_by_cloid(
        &self,
        account: impl Into<AccountId>,
        cloid: alloy_primitives::B128,
    ) -> Result<Option<RestingOrder>> {
        let account: AccountId = account.into();
        self.with_state(|st| {
            Ok(st
                .resting
                .values()
                .find(|r| r.account == account && r.cloid == Some(cloid))
                .cloned())
        })
    }

    pub fn terminal_by_cloid(
        &self,
        account: impl Into<AccountId>,
        cloid: alloy_primitives::B128,
    ) -> Result<Option<TerminalOrder>> {
        let account: AccountId = account.into();
        self.with_state(|st| {
            Ok(st
                .terminal
                .values()
                .find(|t| t.order.account == account && t.order.cloid == Some(cloid))
                .cloned())
        })
    }

    /// `scheduleCancel`: a dead-man's switch — at `time` (ms) every resting
    /// order of the account is canceled (the tick enforces it).
    pub fn schedule_cancel(&self, account: impl Into<AccountId>, when: ScheduleCancel) -> Result<u64> {
        let account: AccountId = account.into();
        let now = self.now();
        let t = self.mutate_state(|st| match when {
            ScheduleCancel::Clear => {
                st.scheduled_cancels.remove(&account);
                Ok(0)
            }
            ScheduleCancel::At(t) => {
                if t < now + 5_000 {
                    return Err(Error::bad_request(
                        "Scheduled cancel time must be at least 5 seconds in the future.",
                    ));
                }
                // The venue caps scheduled-cancel triggers at 10 per UTC day
                // (docs; the count increments when one fires, reset at 00:00
                // UTC — the day of the *fire* is what counts, so the cap is
                // checked against today's).
                let day = now / 86_400_000;
                let fires = st
                    .accounts
                    .get(&account)
                    .map(|a| {
                        if a.schedule_fire_day == day {
                            a.schedule_fires
                        } else {
                            0
                        }
                    })
                    .unwrap_or(0);
                if fires >= 10 {
                    return Err(Error::bad_request(
                        "The maximum number of scheduled cancel triggers per day is 10.",
                    ));
                }
                st.scheduled_cancels.insert(account, t);
                Ok(t)
            }
        })?;
        Ok(t)
    }

    /// The fill's landing: the opening check runs on a clone, so a refused
    /// order leaves no trace (all-or-nothing).
    fn land_fill(
        &self,
        feed: &dyn Market,
        address: AccountId,
        facts: &super::account::FillFacts,
        meta: Option<&Registry>,
    ) -> Result<super::ledger::FillEffect> {
        let coin = facts.coin.clone();
        // The venue settles funding at the trade: accrue to now on the
        // *pre-fill* size, then the size change restarts since-change. The
        // all-or-nothing accrual leaves the stamp where it is when a position
        // lacks a live context (the shared rule).
        self.with_account_now(address, feed, |account| {
            let mut probe = account.clone();
            super::account::apply_fill(&mut probe, facts, meta)?;
            let dex = scope_of(&coin);
            let view = super::account::view(&probe, feed, &self.rules, dex)?;
            // The post-fill check reads the same unified fold as placement:
            // the perp summary alone is zero for a unified account whose
            // collateral is entirely spot.
            let available = super::account::available_margin(&probe, feed, dex, &view)?;
            if available < Decimal::ZERO {
                // The venue's own string; the numbers ride the log (a client
                // matching on the vocabulary sees exactly the venue's).
                tracing::warn!(
                    account = %address,
                    coin,
                    needs = %view.margin_summary.total_margin_used,
                    worth = %view.margin_summary.account_value,
                    spot = ?probe.spot,
                    "order refused: insufficient margin"
                );
                return Err(Error::refused(Refusal::Margin, "Insufficient margin to place order."));
            }
            super::account::apply_fill(account, facts, meta)
        })
    }

    /// The leverage a fill uses: the position's own, else the account's
    /// per-coin setting, else the venue's default for a new position on a
    /// known coin ([`default_leverage`]). A missing live meta is warming and an
    /// unknown asset (or a zero max leverage) is a named refusal: the old 20×
    /// fallback fabricated a margin bound for a coin the venue never
    /// described.
    pub fn leverage_for(
        &self,
        address: impl Into<AccountId>,
        coin: &str,
        meta: Option<&Registry>,
    ) -> Result<u32> {
        let address: AccountId = address.into();
        Ok(self.leverage_setting_for(address, coin, meta)?.leverage)
    }

    /// [`Self::leverage_for`] with the margin mode: a new position opens in
    /// the mode and at the leverage the account last set for the coin (the
    /// venue keeps the setting beyond the position), else the venue's default.
    pub fn leverage_setting_for(
        &self,
        address: impl Into<AccountId>,
        coin: &str,
        meta: Option<&Registry>,
    ) -> Result<super::account::LeverageSetting> {
        let address: AccountId = address.into();
        let state = self.state.lock()?;
        let account = state.accounts.get(&address);
        if let Some(p) = account.and_then(|a| a.positions.get(coin)) {
            return Ok(super::account::LeverageSetting {
                mode: p.leverage,
                leverage: p.leverage_value,
            });
        }
        if let Some(s) = account.and_then(|a| a.leverage_settings.get(coin)) {
            return Ok(super::account::LeverageSetting {
                mode: s.mode,
                leverage: s.leverage.max(1),
            });
        }
        drop(state);
        let meta = meta.ok_or(Error::Warming)?;
        let asset = meta
            .instrument(coin)
            .ok_or_else(|| Error::NotFound {
                what: format!("asset `{coin}` in the live meta (leverage)"),
            })?;
        if asset.max_leverage == 0 {
            return Err(Error::NotFound {
                what: format!("a positive max leverage for `{coin}` in the live meta"),
            });
        }
        Ok(default_leverage(coin, meta))
    }

    /// The next order id (the venue's own numbering; monotonic across the
    /// scenario, persisted with the state).
    fn next_oid(&self) -> Result<u64> {
        self.with_state(|state| {
            state.next_oid = state.next_oid.saturating_add(1);
            Ok(state.next_oid)
        })
    }
}

/// A resting order's fill-time traits: reduce-only flag, client id, builder.
type RestingTraits = (Reduce, Option<alloy_primitives::B128>, Option<BuilderFee>);

/// One candidate the taker's walk can take: a live level (external liquidity,
/// recorded as a consumption) or a devnet resting order (an internal trade
/// that updates its maker's account).
#[derive(Debug, Clone)]
pub enum Candidate {
    Live(Consumption),
    Maker {
        oid: u64,
        maker: AccountId,
        px: Decimal,
        sz: Decimal,
    },
}

/// The best opposite price the served book shows (the `bbo` in the venue's
/// post-only refusal): the cheapest ask for a buy, the richest bid for a sell.
pub fn bbo(feed: &dyn Market, coin: &str, side: Side) -> Option<Decimal> {
    let book = feed.book(coin, feed.now_ms())?;
    book.levels[side.book_index()].first().map(|l| l.px)
}

/// Whether `req` would cross anything the served book (live levels *and*
/// devnet resting orders) currently offers.
pub fn crosses(feed: &dyn Market, req: &Order, resting: &[RestingOrder]) -> bool {
    let Some(limit) = req.limit_px else {
        return true; // a market order always crosses
    };
    if let Some(book) = feed.book(&req.coin, feed.now_ms()) {
        let side = req.side().book_index();
        if let Some(level) = book.levels[side].first() {
            let crosses = match req.side() {
                Side::Buy => level.px <= limit,
                Side::Sell => level.px >= limit,
            };
            if crosses {
                return true;
            }
        }
    }
    resting.iter().any(|r| {
        r.coin == req.coin && r.side != req.side() && {
            match req.side() {
                Side::Buy => r.px <= limit,
                Side::Sell => r.px >= limit,
            }
        }
    })
}

impl Sim {
    /// The account's signed position on the coin, or `None` when the account
    /// is unknown or flat — the input the minimum-value exception reads.
    fn signed_position(&self, address: AccountId, coin: &str) -> Result<Option<Decimal>> {
        Ok(self
            .account(address)?
            .and_then(|account| account.positions.get(coin).map(|p| p.szi)))
    }
}

/// The venue's reduce-only cap: an order may only ever reduce the position it
/// names, so a larger size is cut to it (the real venue's capped orders carry
/// `origSz` = requested and `sz` = what the position allowed). Without the cap
/// a flatten sized from a stale read — `size = balance` — walked the requested
/// size and the fill-time guard then refused the *whole* order, so a strategy
/// could not close until a fresh read happened to agree.
fn cap_reduce_only(req: &Order, position_szi: Option<Decimal>) -> Option<Order> {
    let szi = position_szi.filter(|szi| !szi.is_zero())?;
    if !req.reduce_only || req.size <= szi.abs() {
        return None;
    }
    Some(Order {
        size: szi.abs(),
        ..req.clone()
    })
}

/// Walk the served book (the live depth minus what the devnet already
/// consumed) and validate the request against the listing and the venue's
/// order rules (`checks`): positive size, real depth within the limit (an
/// `Ioc`; a resting tif takes the rest path instead).
fn walk_served_book(
    feed: &dyn Market,
    (meta, orders): (Option<&Registry>, &OrderRules),
    req: &Order,
    resting: &[RestingOrder],
    position_szi: Option<Decimal>,
) -> Result<(Vec<Candidate>, Decimal, Decimal)> {
    let capped = cap_reduce_only(req, position_szi);
    let req = capped.as_ref().unwrap_or(req);
    validate_order(feed, meta, orders, req, position_szi)?;
    let now = feed.now_ms();
    let book = feed.book(&req.coin, now).ok_or(Error::Warming)?;
    let (legs, filled, avg_px) = walk(&book, req, resting)?;
    if filled <= Decimal::ZERO {
        // The venue's two depth refusals, by order type: a limit that cannot
        // match, and a market order with no liquidity.
        return Err(Error::refused(Refusal::NoLiquidity, match req.limit_px {
            Some(_) => "Order could not immediately match against any resting orders.",
            None => "No liquidity available for market order.",
        }));
    }
    Ok((legs, filled, avg_px))
}

/// Where a merged candidate comes from: a live book level, or the devnet's
/// own resting order.
///
/// At an equal price the **live level goes first**: the venue's price-time
/// priority gives the orders already displayed precedence over one that rested
/// afterwards, and a devnet maker that joined an occupied price is behind that
/// queue. Measured 2026-11-22 on `@151`: a maker rested `0.1` behind a live ask
/// of `0.9755`, a `0.1` taker buy filled the **maker** (`crossed: false`) and
/// left the live level untouched — the mirror gave the maker a fill the real
/// queue could not. A maker that rested in an empty price (inside the spread)
/// is the one case where the book level at its price formed later; that maker
/// is then conservatively treated as behind (a sim must not manufacture fills).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Origin {
    Book,
    Resting,
}

/// The merged opposite side, price-ordered: (px, origin, oid, maker, sz).
fn merge_candidates(
    book: &Book,
    req: &Order,
    resting: &[RestingOrder],
) -> Vec<(Decimal, Origin, u64, AccountId, Decimal)> {
    let side = req.side().book_index();
    let mut candidates: Vec<(Decimal, Origin, u64, AccountId, Decimal)> = book.levels[side]
        .iter()
        .map(|l| (l.px, Origin::Book, 0u64, AccountId::Evm(Address::ZERO), l.sz))
        .collect();
    for r in resting
        .iter()
        .filter(|r| r.coin == book.coin && r.side != req.side() && r.trigger.is_none())
    {
        candidates.push((r.px, Origin::Resting, r.oid, r.account, r.sz));
    }
    candidates.sort_by(|a, b| {
        let by_px = match req.side() {
            Side::Buy => a.0.cmp(&b.0),
            Side::Sell => b.0.cmp(&a.0),
        };
        // Equal price: the live level first (it was displayed before the devnet
        // order rested), then the devnet makers in time order (oid ascending).
        by_px
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    candidates
}

/// Walk a book in price order: asks ascending for a buy, bids descending for
/// a sell; the limit stops the walk. Returns (the consumed candidates, the
/// filled size, the size-weighted average).
fn walk(
    book: &Book,
    req: &Order,
    resting: &[RestingOrder],
) -> Result<(Vec<Candidate>, Decimal, Decimal)> {
    let candidates = merge_candidates(book, req, resting);
    let mut remaining = req.size;
    let mut notional = Decimal::ZERO;
    let mut legs = Vec::new();
    for (px, origin, oid, maker, sz) in candidates {
        if remaining <= Decimal::ZERO {
            break;
        }
        if let Some(limit) = req.limit_px {
            let within = match req.side() {
                Side::Buy => px <= limit,
                Side::Sell => px >= limit,
            };
            if !within {
                break;
            }
        }
        let take = remaining.min(sz);
        if take <= Decimal::ZERO {
            continue;
        }
        remaining -= take;
        notional = super::account::add(
            notional,
            super::account::mul(take, px, super::account::FILL_NOTIONAL)?,
            "fill total",
        )?;
        if origin == Origin::Resting {
            legs.push(Candidate::Maker {
                oid,
                maker,
                px,
                sz: take,
            });
        } else {
            legs.push(Candidate::Live(Consumption {
                coin: book.coin.clone(),
                side: req.side().book_index() as u8,
                price: px,
                size: take,
            }));
        }
    }
    let filled = req.size - remaining;
    let avg_px = super::account::ratio_or(notional, filled, Decimal::ZERO);
    Ok((legs, filled, avg_px))
}
