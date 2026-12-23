//! An account's deposit and withdrawal rows: each deposit the gateway
//! credits and each secure withdrawal `sendTx` executes writes one row into
//! the engine's transfer ledger (`diorama_market::engine::transfers`, the
//! ledger Hyperliquid's `userNonFundingLedgerUpdates` rows live in), in the
//! same engine write as the balance it records, so a row is persisted with
//! its move and survives a restart, and a replayed move finds its row. Pure.
use crate::listing::USDC;
use diorama_market::engine::LedgerUpdate;
use rust_decimal::Decimal;
use serde_json::{json, Value};

/// A deposit row's `type` in the transfer ledger.
const DEPOSIT: &str = "lighterDeposit";
/// A secure withdrawal row's `type`.
const WITHDRAW: &str = "lighterWithdraw";

/// The row of a deposit credited from the L1 log `log` (`{l1 tx}:{log
/// index}`; another id, a harness's, has no L1 hash), of `amount` USDC.
#[must_use]
pub fn deposit_row(log: &str, amount: Decimal) -> Value {
    let l1 = log.rsplit_once(':').map(|(tx, _)| tx).filter(|tx| tx.starts_with("0x")).unwrap_or("");
    json!({ "type": DEPOSIT, "log": log, "l1_tx_hash": l1, "amount": text(amount), "asset_id": USDC })
}

/// The row of a secure withdrawal of `amount` USDC requested by the L2
/// transaction `l2_tx_hash`.
#[must_use]
pub fn withdraw_row(l2_tx_hash: &str, amount: Decimal) -> Value {
    json!({ "type": WITHDRAW, "kind": "secure", "l2_tx_hash": l2_tx_hash, "amount": text(amount), "asset_id": USDC })
}

/// Whether `rows` hold the deposit of log `log`.
#[must_use]
pub fn has_deposit(rows: &[LedgerUpdate], log: &str) -> bool {
    rows.iter().any(|r| r.delta["type"] == DEPOSIT && r.delta["log"] == log)
}

/// Whether `rows` hold the withdrawal requested by `l2_tx_hash`.
#[must_use]
pub fn has_withdrawal(rows: &[LedgerUpdate], l2_tx_hash: &str) -> bool {
    rows.iter().any(|r| r.delta["type"] == WITHDRAW && r.delta["l2_tx_hash"] == l2_tx_hash)
}

/// The decimal text of an amount, trimmed.
fn text(amount: Decimal) -> String {
    amount.normalize().to_string()
}
