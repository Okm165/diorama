//! The per-account fill and funding ledger: what the venue's `userFills` and
//! `userFunding` reads (and the `userFills` / `userFundings` streams) serve.
//!
//! The ledger is **history, never state**: it is written beside every fill and
//! every funding payment the sim already makes and read by nothing in the
//! account math, so no balance, position or served figure depends on it. It
//! lives inside the [`Account`] (persisted with it, bounded at
//! [`LEDGER_BOUND`] entries per list, oldest dropped) behind an `Arc`: the
//! account is cloned on many reads and the waterfall's snapshot, and a bounded
//! 10k-entry ledger must not be copied each time (a write copies it only when
//! a snapshot is still alive).
//!
//! Touched is the registry's notion: an address the sim holds an account for.
//! An untouched address answers `None` (the API layer passes the read through
//! to the real venue, the same copy-on-write rule as every account read).
//!
//! Time is the **sim clock**, like funding's boundaries: a scripted `advance`
//! moves fills and funding payments together, so a reader orders them on one
//! axis.
use crate::mode::MarginMode;
use crate::id::AccountId;
use super::account::{Account, FillFacts};
use super::order::Side;
use super::Sim;
use crate::text as decimal_nano;
use alloy_primitives::B128;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::Arc;

/// The most fills (and, separately, funding payments) kept per account; the
/// oldest entries drop first.
pub const LEDGER_BOUND: usize = 10_000;

/// One fill, as the venue's `userFills` serves it (camelCase; decimals are
/// the wire's nano-trimmed strings).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UserFill {
    pub coin: String,
    #[serde(serialize_with = "decimal_nano::serialize")]
    pub px: Decimal,
    #[serde(serialize_with = "decimal_nano::serialize")]
    pub sz: Decimal,
    /// `"B"` (buy) or `"A"` (sell).
    pub side: String,
    /// Milliseconds on the sim clock.
    pub time: u64,
    /// The signed position size before this fill.
    #[serde(serialize_with = "decimal_nano::serialize")]
    pub start_position: Decimal,
    /// `Open Long` | `Close Long` | `Open Short` | `Close Short` |
    /// `Long > Short` | `Short > Long`.
    pub dir: String,
    /// The realized PnL of the closed part (zero for a pure open), the amount
    /// the fill realized into the balance before the fee.
    #[serde(serialize_with = "decimal_nano::serialize")]
    pub closed_pnl: Decimal,
    /// `0x` + 64 hex digits, deterministic from `tid`.
    pub hash: String,
    pub oid: u64,
    /// Taker true, maker (passive) false.
    pub crossed: bool,
    /// Signed; negative is a rebate.
    #[serde(serialize_with = "decimal_nano::serialize")]
    pub fee: Decimal,
    /// The builder fee the fill charged on top of `fee` (the order's
    /// `builder`); omitted when the fill carried none, as the venue's is.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_opt_nano"
    )]
    pub builder_fee: Option<Decimal>,
    /// Unique and strictly increasing across the sim.
    pub tid: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloid: Option<String>,
    /// Present on a liquidation's fills (the liquidated user's own closes and
    /// the backstop's takeover), absent on every other fill, as the venue's is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liquidation: Option<FillLiquidation>,
    /// Present on the two fills of an auto-deleveraging close and on no
    /// other ([`FillAdl`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adl: Option<FillAdl>,
    pub fee_token: String,
    /// Always `None` (no TWAP orders), served as `null`.
    pub twap_id: Option<u64>,
}

/// How a liquidation was executed (the venue's `liquidation.method`): a market
/// order to the book, or the backstop liquidator taking the position over.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum LiquidationMethod {
    Market,
    Backstop,
}

/// The `liquidation` object of a liquidation's fill (measured live):
/// `{liquidatedUser, markPx, method}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FillLiquidation {
    /// The liquidated account, `0x` + lowercase hex.
    pub liquidated_user: String,
    /// The mark the liquidation was decided at.
    #[serde(serialize_with = "decimal_nano::serialize")]
    pub mark_px: Decimal,
    pub method: LiquidationMethod,
}

impl FillLiquidation {
    pub fn new(user: impl Into<AccountId>, mark_px: Decimal, method: LiquidationMethod) -> Self {
        let user: AccountId = user.into();
        Self {
            liquidated_user: format!("{user:#x}"),
            mark_px,
            method,
        }
    }
}

/// An auto-deleveraging close, recorded on both of its fills (the underwater
/// account's and the ranked counterparty's): the explicit event that the
/// venue itself closed the position, apart from an order's fill and from a
/// liquidation's. A profitable position closing is not this event; only the
/// waterfall's ADL rung writes it.
///
/// It names what a holder of the closed position has to act on: the mark
/// the close **executed** at, which is the fill's `px` and the rung's price
/// (`crate::rules::AdlPrice`: on Hyperliquid the *previous* mark, never the
/// current one), and the position the fill's own account is **left** with,
/// the exposure it must reprice or hedge again.
///
/// Fixture-only on the wire. No fill of a real auto-deleveraging was ever
/// captured, so how a venue marks one in its fill history (a `dir` of its
/// own, an object like `liquidation`) is not known here: this object is the
/// sim's own statement, served beside the venue's fields. Falsifier: a
/// captured fill of a real ADL close, whose shape this then takes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FillAdl {
    /// The account whose negative value forced the close, `0x` + lowercase
    /// hex.
    pub underwater_user: String,
    /// The mark the close executed at (the fill's `px`).
    #[serde(serialize_with = "decimal_nano::serialize")]
    pub mark_px: Decimal,
    /// The signed position the fill's account holds after the close.
    #[serde(serialize_with = "decimal_nano::serialize")]
    pub position_after: Decimal,
}

/// The venue's `dir` for the backstop liquidator's takeover fill: the
/// liquidated position's own label, `Liquidated Cross Long` and its three
/// siblings (measured live on the liquidator's fills), not an `Open`. The
/// backstop takeover's fill record adopts it with the liquidation-ledger step.
#[allow(dead_code)]
pub fn liquidated_dir(
    leverage: MarginMode,
    direction: super::account::Direction,
) -> &'static str {
    use super::account::Direction::{Long, Short};
    use MarginMode::{Cross, Isolated};
    match (leverage, direction) {
        (Cross, Long) => "Liquidated Cross Long",
        (Cross, Short) => "Liquidated Cross Short",
        (Isolated, Long) => "Liquidated Isolated Long",
        (Isolated, Short) => "Liquidated Isolated Short",
    }
}

/// The wire's nano-trimmed decimal string for an optional decimal (only
/// written when present: the field's `skip_serializing_if` omits `None`).
fn serialize_opt_nano<S: serde::Serializer>(
    value: &Option<Decimal>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(v) => decimal_nano::serialize(v, serializer),
        None => serializer.serialize_none(),
    }
}

/// One funding payment, as the venue's `userFunding` delta carries it: the
/// info route wraps it as `{time, hash, delta}`, the stream serves it flat.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UserFunding {
    /// The hour boundary (ms) the payment is stamped with.
    pub time: u64,
    pub coin: String,
    /// The signed balance delta (negative = paid).
    #[serde(serialize_with = "decimal_nano::serialize")]
    pub usdc: Decimal,
    /// The signed position size at the payment.
    #[serde(serialize_with = "decimal_nano::serialize")]
    pub szi: Decimal,
    #[serde(serialize_with = "decimal_nano::serialize")]
    pub funding_rate: Decimal,
    /// Always `None`, served as `null`.
    pub n_samples: Option<u32>,
}

impl UserFunding {
    /// One hourly payment of `(usdc, rate)` on a position of `szi`, not yet
    /// stamped (`time` 0: the boundary is the caller's).
    pub fn hourly(coin: &str, szi: Decimal, payment: (Decimal, Decimal)) -> Self {
        Self {
            time: 0,
            coin: coin.to_string(),
            usdc: payment.0,
            szi,
            funding_rate: payment.1,
            n_samples: None,
        }
    }
}

/// The `Arc`-shared list's serde shim: the persisted shape is the plain list,
/// so a state file written before the ledger existed (or by a build that
/// stored it plainly) reads the same.
pub mod shared {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::VecDeque;
    use std::sync::Arc;

    pub fn serialize<S, T>(list: &Arc<VecDeque<T>>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
        T: Serialize,
    {
        list.as_ref().serialize(serializer)
    }

    pub fn deserialize<'de, D, T>(deserializer: D) -> Result<Arc<VecDeque<T>>, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de>,
    {
        VecDeque::<T>::deserialize(deserializer).map(Arc::new)
    }

    /// Whether the list is empty (an empty ledger is not written, so an
    /// account that never traded persists exactly as before).
    pub fn is_empty<T>(list: &Arc<VecDeque<T>>) -> bool {
        list.is_empty()
    }
}

/// What one applied fill did to the position: the facts the ledger needs that
/// only the account math knows (computed there, never re-derived).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FillEffect {
    /// The signed size before the fill.
    pub start_position: Decimal,
    /// The realized PnL of the closed part (zero for an open).
    pub closed_pnl: Decimal,
    /// The venue's direction label.
    pub dir: &'static str,
}

impl FillEffect {
    /// The effect of a fill of signed size `signed` on a position of `old`
    /// that realized `closed_pnl`.
    pub fn of(old: Decimal, signed: Decimal, closed_pnl: Decimal) -> Self {
        Self {
            start_position: old,
            closed_pnl,
            dir: direction_label(old, signed),
        }
    }
}

/// The venue's `dir` for a fill of signed size `signed` on a position of
/// `old`: an open or an add on the same side, a reduction, or a flip through
/// zero.
fn direction_label(old: Decimal, signed: Decimal) -> &'static str {
    let buy = signed > Decimal::ZERO;
    if old.is_zero() || (old > Decimal::ZERO) == buy {
        return if buy { "Open Long" } else { "Open Short" };
    }
    let long = old > Decimal::ZERO;
    let new = old + signed;
    let flips = !new.is_zero() && (new > Decimal::ZERO) != long;
    match (long, flips) {
        (true, true) => "Long > Short",
        (true, false) => "Close Long",
        (false, true) => "Short > Long",
        (false, false) => "Close Short",
    }
}

/// Which side of the match a fill was on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liquidity {
    /// The aggressor (`crossed: true`): an immediate take, a liquidation
    /// close, a settlement.
    Taker,
    /// The resting order that was matched (`crossed: false`).
    Maker,
}

/// Why the venue itself made a fill that no order of the account asked for.
#[derive(Debug, Clone, PartialEq)]
pub enum Forced {
    /// A liquidation's fill: the liquidated account's own close, or the
    /// backstop's takeover (the fill's [`FillLiquidation`]).
    Liquidation(FillLiquidation),
    /// An auto-deleveraging close, forced by this underwater account (the
    /// fill's [`FillAdl`] is built from it when the fill is recorded).
    Adl(AccountId),
}

/// One applied fill, ready to record: the facts the account math took, what
/// it did to the position, and the order-side facts only the caller knows.
#[derive(Debug, Clone)]
pub struct FillRecord<'a> {
    /// `Some` on a fill the venue itself forced (see [`Forced`]).
    pub forced: Option<Forced>,
    pub facts: &'a FillFacts,
    pub effect: FillEffect,
    /// The order's id (0 for a fill that no order made: a delisting
    /// settlement, a backstop takeover, an ADL close).
    pub oid: u64,
    pub cloid: Option<B128>,
    pub liquidity: Liquidity,
    /// The token the fee was paid in. The sim's perp clearinghouse is USDC
    /// (the default dex's collateral); a builder dex's own collateral token
    /// lands with the per-dex ledger.
    pub fee_token: &'a str,
}

/// A deterministic transaction hash from the trade id: `0x` + 64 hex digits.
pub fn hash_of(tid: u64) -> String {
    format!("0x{tid:064x}")
}

fn push_bounded<T: Clone>(list: &mut Arc<VecDeque<T>>, entry: T) {
    let list = Arc::make_mut(list);
    list.push_back(entry);
    while list.len() > LEDGER_BOUND {
        list.pop_front();
    }
}

/// Append one fill to the account's ledger under a fresh trade id (`next_tid`
/// is the sim's counter; the caller holds the state lock) stamped `time` (the
/// sim clock, ms).
pub fn record_fill(
    account: &mut Account,
    next_tid: &mut u64,
    time: u64,
    fill: &FillRecord<'_>,
) {
    *next_tid = next_tid.saturating_add(1);
    let tid = *next_tid;
    let facts = fill.facts;
    let (liquidation, adl) = match &fill.forced {
        Some(Forced::Liquidation(tag)) => (Some(tag.clone()), None),
        Some(Forced::Adl(underwater)) => {
            let position_after = fill.effect.start_position + facts.size * facts.side.sign();
            (None, Some(FillAdl { underwater_user: format!("{underwater:#x}"), mark_px: facts.px, position_after }))
        }
        None => (None, None),
    };
    push_bounded(
        &mut account.fills,
        UserFill {
            coin: facts.coin.clone(),
            px: facts.px,
            sz: facts.size,
            side: match facts.side {
                Side::Buy => "B",
                Side::Sell => "A",
            }
            .to_string(),
            time,
            start_position: fill.effect.start_position,
            dir: fill.effect.dir.to_string(),
            closed_pnl: fill.effect.closed_pnl,
            hash: hash_of(tid),
            oid: fill.oid,
            crossed: fill.liquidity == Liquidity::Taker,
            fee: facts.fee,
            builder_fee: facts.builder.map(|b| b.amount),
            tid,
            cloid: fill
                .cloid
                .map(|c| format!("0x{}", alloy_primitives::hex::encode(c))),
            liquidation,
            adl,
            fee_token: fill.fee_token.to_string(),
            twap_id: None,
        },
    );
}

/// Append one funding payment to a funding list.
pub fn record_funding(list: &mut Arc<VecDeque<UserFunding>>, payment: UserFunding) {
    push_bounded(list, payment);
}

impl Sim {
    /// The account's fills, oldest first; `None` when the sim never touched
    /// the address (the caller passes the read through to the real venue).
    /// A poisoned state lock also answers `None`: `is_poisoned` is the
    /// health signal, and no fill is guessed. The `/info` and ws reads adopt
    /// it with the API steps.
    #[allow(dead_code)]
    pub fn user_fills(&self, user: impl Into<AccountId>) -> Option<Vec<UserFill>> {
        let user: AccountId = user.into();
        let state = self.state.lock().ok()?;
        let account = state.accounts.get(&user)?;
        Some(account.fills.iter().cloned().collect())
    }

    /// The account's funding payments stamped at or after `start_ms`, oldest
    /// first; `None` when the sim never touched the address. The `/info` and
    /// ws reads adopt it with the API steps.
    #[allow(dead_code)]
    pub fn user_fundings(&self, user: impl Into<AccountId>, start_ms: u64) -> Option<Vec<UserFunding>> {
        let user: AccountId = user.into();
        let state = self.state.lock().ok()?;
        let account = state.accounts.get(&user)?;
        Some(
            account
                .fundings
                .iter()
                .filter(|f| f.time >= start_ms)
                .cloned()
                .collect(),
        )
    }

    /// Record one applied fill on `address`'s ledger (a no-op for an address
    /// the sim holds no account for: nothing to attribute it to), stamped at
    /// the sim clock now ([`Self::event_ms`]): a fill no order row stands
    /// beside (a tick's, a liquidation's).
    pub fn record_fill(
        &self,
        address: impl Into<AccountId>,
        fill: &FillRecord<'_>,
    ) -> crate::Result<()> {
        let at = self.event_ms()?;
        self.record_fill_at(address, at, fill)
    }

    /// Record one applied fill stamped `time`: a placement's fills take the
    /// placement's own instant, the one its order row carries (QA #25: the
    /// order's timestamp came after its fills', by the milliseconds between
    /// two clock reads and by the sim clock's offset).
    pub fn record_fill_at(
        &self,
        address: impl Into<AccountId>,
        time: u64,
        fill: &FillRecord<'_>,
    ) -> crate::Result<()> {
        let address: AccountId = address.into();
        self.with_state(|st| {
            if let Some(account) = st.accounts.get_mut(&address) {
                record_fill(account, &mut st.next_tid, time, fill);
            }
            Ok(())
        })?;
        self.touch();
        Ok(())
    }
}
