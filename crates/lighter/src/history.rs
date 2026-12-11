//! An account's deposit and withdrawal history, as Lighter serves it:
//! `GET /api/v1/deposit/history` and `GET /api/v1/withdraw/history`
//! (<https://docs.lighter.xyz/api/transactions/deposit_history>,
//! `withdraw_history`). Built from the sim's own account plane, never relayed:
//! each deposit the gateway credits and each secure withdrawal `sendTx`
//! executes writes one row into the engine's transfer ledger
//! (`diorama_market::engine::transfers`, the ledger Hyperliquid's
//! `userNonFundingLedgerUpdates` rows live in), in the same engine write as the
//! balance it records, so a row is persisted with its move and survives a
//! restart. A row is history: its status is read at serve time (a withdrawal
//! is `claimable` once the gateway has paid it into the owner's pending
//! balance on L1).
//!
//! What the docs leave unsaid, chosen here and named in
//! `docs/market-core.md`: `timestamp` is Unix **seconds** (the docs' example
//! is 1640995200, 2022-01-01); `amount` is the asset's decimal text, trimmed
//! (the example `"0.1"`); `id` is the row's number in the venue's ledger, as
//! decimal text (an SDK reads it as an integer); a page is the newest
//! [`PAGE`] items first, as the venue's other paged reads; `cursor` is opaque
//! (base64 of the last item's `{"index", "timestamp"}`) and empty after the
//! last page. A secure withdrawal's `l1_tx_hash` is empty (the sim writes the
//! pending balance without an L1 batch transaction), and so are
//! `l1_claim_tx_hash` and `l1_claim_amount`: claims are not indexed, which the
//! docs allow ("empty … for withdrawals executed before claim indexing
//! started"). Pure.
use crate::listing::USDC;
use crate::wire::{DepositHistoryItem, WithdrawHistoryItem};
use diorama_market::engine::transfers::row_number;
use diorama_market::engine::LedgerUpdate;
use rust_decimal::Decimal;
use serde_json::{json, Value};

/// The items one page holds.
pub const PAGE: usize = 100;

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

/// The records a read selects (docs: `all`, `pending`, `claimable`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    All,
    Pending,
    Claimable,
}

impl Filter {
    /// The parameter's filter (absent is `all`); `None` for another value.
    #[must_use]
    pub fn parse(value: Option<&str>) -> Option<Self> {
        match value {
            None | Some("all") => Some(Self::All),
            Some("pending") => Some(Self::Pending),
            Some("claimable") => Some(Self::Claimable),
            Some(_) => None,
        }
    }

    fn keeps(self, status: &str) -> bool {
        match self {
            Self::All => true,
            Self::Pending => status == "pending",
            Self::Claimable => status == "claimable",
        }
    }
}

/// Where a page starts: the items older than this one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Cursor {
    time: u64,
    number: u64,
}

impl Cursor {
    /// The opaque text a page hands back.
    fn encode(self) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(json!({ "index": self.number, "timestamp": self.time }).to_string())
    }

    /// A cursor this venue handed out; `None` for any other text.
    #[must_use]
    pub fn decode(text: &str) -> Option<Self> {
        use base64::Engine as _;
        let bytes = base64::engine::general_purpose::STANDARD.decode(text).ok()?;
        let value: Value = serde_json::from_slice(&bytes).ok()?;
        Some(Self {
            number: value["index"].as_u64()?,
            time: value["timestamp"].as_u64()?,
        })
    }
}

/// One row of a kind, with its place in the order.
struct Entry<'a> {
    at: Cursor,
    delta: &'a Value,
}

/// The rows of `kind`, newest first (by time, then by number: a row
/// written late for an older move, a backfilled one, sits at its time).
fn entries<'a>(rows: &'a [LedgerUpdate], kind: &str) -> Vec<Entry<'a>> {
    let mut out: Vec<Entry<'a>> = rows
        .iter()
        .filter(|r| r.delta["type"] == kind)
        .filter_map(|r| Some(Entry { at: Cursor { time: r.time, number: row_number(&r.hash)? }, delta: &r.delta }))
        .collect();
    out.sort_by_key(|e| std::cmp::Reverse(e.at));
    out
}

/// The page after `after`: at most [`PAGE`] of the items `item` keeps, and
/// the next page's cursor (empty when none is left).
fn page<T>(entries: &[Entry<'_>], after: Option<Cursor>, item: impl Fn(&Entry<'_>) -> Option<T>) -> (Vec<T>, String) {
    let mut kept = entries.iter().filter(|e| after.is_none_or(|after| e.at < after)).filter_map(|e| item(e).map(|t| (e.at, t)));
    let items: Vec<(Cursor, T)> = kept.by_ref().take(PAGE).collect();
    let more = kept.next().is_some();
    let cursor = match items.last() {
        Some((at, _)) if more => at.encode(),
        _ => String::new(),
    };
    (items.into_iter().map(|(_, t)| t).collect(), cursor)
}

fn field(delta: &Value, name: &str) -> String {
    delta[name].as_str().unwrap_or_default().to_string()
}

fn asset(delta: &Value) -> i16 {
    delta["asset_id"].as_i64().and_then(|a| i16::try_from(a).ok()).unwrap_or_default()
}

fn seconds(at: Cursor) -> i64 {
    i64::try_from(at.time / 1000).unwrap_or(i64::MAX)
}

/// A page of the deposit history. A credited deposit is `completed`.
#[must_use]
pub fn deposits(rows: &[LedgerUpdate], filter: Filter, after: Option<Cursor>) -> (Vec<DepositHistoryItem>, String) {
    page(&entries(rows, DEPOSIT), after, |e| {
        filter.keeps("completed").then(|| DepositHistoryItem {
            id: e.at.number.to_string(),
            amount: field(e.delta, "amount"),
            timestamp: seconds(e.at),
            status: "completed".into(),
            l1_tx_hash: field(e.delta, "l1_tx_hash"),
            asset_id: asset(e.delta),
        })
    })
}

/// A page of the withdrawal history: a secure withdrawal is `claimable` once
/// `paid` says the gateway paid it on L1, `pending` before.
#[must_use]
pub fn withdraws(rows: &[LedgerUpdate], filter: Filter, after: Option<Cursor>, paid: impl Fn(&str) -> bool) -> (Vec<WithdrawHistoryItem>, String) {
    page(&entries(rows, WITHDRAW), after, |e| {
        let l2 = field(e.delta, "l2_tx_hash");
        let status = if paid(&l2) { "claimable" } else { "pending" };
        filter.keeps(status).then(|| WithdrawHistoryItem {
            id: e.at.number.to_string(),
            amount: field(e.delta, "amount"),
            timestamp: seconds(e.at),
            status: status.into(),
            kind: field(e.delta, "kind"),
            l1_tx_hash: String::new(),
            l2_tx_hash: l2,
            l1_claim_tx_hash: String::new(),
            l1_claim_amount: String::new(),
            asset_id: asset(e.delta),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use diorama_market::engine::SimState;
    use diorama_market::id::AccountId;

    /// Law: a history pages newest first, a page at most [`PAGE`] items, the
    /// cursor handing over to the next page with nothing repeated or skipped,
    /// and empty after the last; a row written late for an older move sits
    /// at its time.
    #[test]
    fn a_history_pages_newest_first_with_nothing_repeated_or_skipped() {
        let mut state = SimState::default();
        let who = AccountId::Index(7);
        for n in 0..(PAGE as u64 + 5) {
            state.record_transfer(&[who], 10_000 + n * 1_000, &deposit_row(&format!("0x{n:064x}:0"), Decimal::from(n + 1)));
        }
        state.record_transfer(&[who], 1_000, &deposit_row("0xold:0", Decimal::new(5, 1)));
        let rows = state.transfer_rows(who, (0, None)).unwrap();
        let (first, cursor) = deposits(&rows, Filter::All, None);
        assert_eq!(first.len(), PAGE);
        assert_eq!(first[0].amount, (PAGE + 5).to_string(), "the newest first");
        assert_eq!(first[0].timestamp, i64::try_from((10_000 + (PAGE as u64 + 4) * 1_000) / 1000).unwrap(), "seconds");
        let (second, end) = deposits(&rows, Filter::All, Cursor::decode(&cursor));
        assert_eq!(second.len(), 6);
        assert_eq!(second.last().unwrap().amount, "0.5", "the late row sits at its time: the oldest");
        assert_eq!(end, "", "no page after the last");
        let mut ids: Vec<String> = first.iter().chain(&second).map(|d| d.id.clone()).collect();
        ids.dedup();
        assert_eq!(ids.len(), PAGE + 6, "nothing repeated");
        assert!(deposits(&rows, Filter::Pending, None).0.is_empty(), "a credited deposit is completed");
    }

    /// A withdrawal is pending until paid, then claimable; the filters select
    /// by that status.
    #[test]
    fn a_withdrawal_is_pending_until_paid_then_claimable() {
        let mut state = SimState::default();
        let who = AccountId::Index(7);
        state.record_transfer(&[who], 1_000, &withdraw_row("aa", Decimal::from(5)));
        state.record_transfer(&[who], 2_000, &withdraw_row("bb", Decimal::from(6)));
        let rows = state.transfer_rows(who, (0, None)).unwrap();
        let paid = |l2: &str| l2 == "aa";
        let (all, _) = withdraws(&rows, Filter::All, None, paid);
        assert_eq!(all.iter().map(|w| (w.l2_tx_hash.as_str(), w.status.as_str())).collect::<Vec<_>>(), [("bb", "pending"), ("aa", "claimable")]);
        assert_eq!(all[0].kind, "secure");
        assert_eq!(withdraws(&rows, Filter::Claimable, None, paid).0.len(), 1);
        assert_eq!(withdraws(&rows, Filter::Pending, None, paid).0[0].l2_tx_hash, "bb");
        assert!(deposits(&rows, Filter::All, None).0.is_empty(), "a withdrawal is no deposit");
    }
}
