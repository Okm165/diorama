//! Hyperliquid's rendering of the engine's account figures: the neutral
//! views ([`diorama_market::view`]) in the venue's served shapes —
//! `clearinghouseState` (its margin summaries and `assetPositions`), the spot
//! balances with their served hold, and `tokenToAvailableAfterMaintenance`
//! summed from the terms as the wire carries them.
use crate::sim::account::{pool_after_maintenance, served_hold, unified_balances, view, Account};
use crate::sim::rules::Rules;
use crate::wire::{
    decimal_nano, AssetPosition, ClearinghouseState, CumFunding, Leverage, MarginSummary,
    Position as WirePosition, PositionKind, SpotBalance,
};
use diorama_market::market::Market;
use diorama_market::scope::scope_of;
use diorama_market::view::{PositionView, Summary};
use diorama_market::Result;
use rust_decimal::Decimal;

/// A scope's summary in the wire's shape.
pub(crate) fn margin_summary(summary: &Summary) -> MarginSummary {
    MarginSummary {
        account_value: summary.account_value,
        total_ntl_pos: summary.total_ntl_pos,
        total_raw_usd: summary.total_raw_usd,
        total_margin_used: summary.total_margin_used,
    }
}

/// One position row in the wire's shape (`oneWay`).
pub(crate) fn asset_position(row: PositionView) -> AssetPosition {
    AssetPosition {
        kind: PositionKind::OneWay,
        position: WirePosition {
            coin: row.coin,
            entry_px: Some(row.entry_px),
            leverage: Leverage {
                kind: row.mode,
                value: row.leverage,
                raw_usd: row.raw_usd,
            },
            liquidation_px: row.liquidation_px,
            margin_used: row.margin_used,
            max_leverage: row.max_leverage,
            position_value: row.position_value,
            return_on_equity: row.return_on_equity,
            szi: row.szi,
            unrealized_pnl: row.unrealized_pnl,
            // The venue's wire field is a **cost** accumulator (positive =
            // paid); the engine's figure is the balance delta (positive =
            // received). The two must not be conflated: the equity is correct
            // either way, but a consumer that reads `cumFunding` as a cost
            // would invert every funding attribution.
            cum_funding: CumFunding {
                all_time: -row.funding.all_time,
                since_open: -row.funding.since_open,
                since_change: -row.funding.since_change,
            },
        },
    }
}

/// The served `clearinghouseState` of one dex (fresh `time` from the caller's
/// wall clock).
pub(crate) fn clearinghouse(
    account: &Account,
    feed: &dyn Market,
    rules: &Rules,
    dex: &str,
    time_ms: u64,
) -> Result<ClearinghouseState> {
    let v = view(account, feed, rules, dex)?;
    // The account's figures are a simulation when either a mark behind them is
    // scenario-owned **or** the account's balances were written by the control
    // plane. The old derivation read only the marks, so a balance patch on a
    // flat account (5195) and a cash debit on a live one (4a) were served as
    // ordinary market observations. A mode-only setup patch is not a balance
    // write and keeps market provenance.
    let control_owned = account.scripted
        || account
            .positions
            .keys()
            .any(|coin| scope_of(coin) == dex && feed.market_is_owned(coin, crate::now_ms()));
    Ok(ClearinghouseState {
        margin_summary: margin_summary(&v.margin_summary),
        cross_margin_summary: margin_summary(&v.cross_margin_summary),
        cross_maintenance_margin_used: v.cross_maintenance_margin_used,
        withdrawable: v.withdrawable,
        asset_positions: v.asset_positions.into_iter().map(asset_position).collect(),
        time: time_ms,
        control_owned,
    })
}

/// The client's own gate, re-checked at the boundary: the served identity
/// `|accountValue − (totalRawUsd + Σ sign(szi)·positionValue)| ≤ 1e-6`. The
/// construction makes it hold by definition — the counter exists so a
/// regression in the construction is *visible* instead of silently failing
/// The identity gate (the invariant counter).
pub(crate) fn identity_holds(state: &ClearinghouseState) -> bool {
    let mut signed = Decimal::ZERO;
    for asset in &state.asset_positions {
        let value = if asset.position.szi.is_sign_negative() {
            -asset.position.position_value
        } else {
            asset.position.position_value
        };
        match signed.checked_add(value) {
            Some(sum) => signed = sum,
            None => return false,
        }
    }
    let Some(expected) = state.margin_summary.total_raw_usd.checked_add(signed) else {
        return false;
    };
    state
        .margin_summary
        .account_value
        .checked_sub(expected)
        .map(|diff| diff.abs() <= Decimal::new(1, 6))
        .unwrap_or(false)
}

/// The spot balances as `/info` and the websocket serve them: each row's `hold`
/// is [`served_hold`], and a unified account's collateral row's `total` is the
/// token's equity at the served marks ([`unified_balances`]: it moves with the
/// positions' unrealised profit, and the served
/// `tokenToAvailableAfterMaintenance` plus the requirement is that total).
/// The control plane and the seed read [`spot_balances`], the stored state.
/// Pure.
pub(crate) fn served_spot_balances(
    account: &Account,
    feed: &dyn Market,
    rules: &Rules,
) -> Result<Vec<SpotBalance>> {
    let mut rows = spot_balances(account);
    let totals = unified_balances(account, feed, rules, decimal_nano::served)?;
    for row in &mut rows {
        if let Some(entry) = account.spot.get(&row.token) {
            row.hold = served_hold(account, feed, entry, row.token)?;
        }
        if let Some((_, total)) = totals.iter().find(|(token, _)| *token == row.token) {
            row.total = *total;
        }
    }
    Ok(rows)
}

/// The stored spot balances (USDC token 0 sorts first, like the venue's).
pub(crate) fn spot_balances(account: &Account) -> Vec<SpotBalance> {
    let mut rows: Vec<SpotBalance> = account
        .spot
        .iter()
        .map(|(token, e)| SpotBalance {
            coin: e.coin.clone(),
            token: *token,
            hold: e.hold,
            total: e.total,
            entry_ntl: e.entry_ntl,
        })
        .collect();
    rows.sort_by_key(|b| b.token);
    rows
}

/// The unified account's `tokenToAvailableAfterMaintenance`: the collateral
/// token's balance (the served `total`, [`served_spot_balances`]) minus the
/// perp maintenance — the identity the consumer
/// reconciles (`available + maintenance == the token's balance`, its hard
/// gate, measured live against the venue). Standard accounts serve none: their
/// spot side is not read for equity.
///
/// Every collateral token the account holds in spot is reported (the default
/// dex's USDC and any builder dex's own token), net of the maintenance of
/// every dex that margins against that token.
///
/// **Each term enters as the wire carries it** ([`decimal_nano::served`]). The
/// venue's figure closes over its own served numbers to the digit, and a
/// consumer checks it against exactly those: a figure summed from the exact
/// terms differs from the sum of the served ones by the digits the wire drops,
/// which on an account whose balance is dust — or zero, under a perp deficit —
/// is the whole tolerance.
pub(crate) fn available_after_maintenance(
    account: &Account,
    feed: &dyn Market,
    rules: &Rules,
) -> Result<Vec<(u32, Decimal)>> {
    pool_after_maintenance(account, feed, rules, decimal_nano::served)
}
