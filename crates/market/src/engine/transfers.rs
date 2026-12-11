//! The transfer ledger: each account's moves in and out of the venue, as the
//! venue describes them (`SimState::transfer_ledger`). Every venue writes its
//! own rows here and serves them in its own shape: Hyperliquid's
//! `userNonFundingLedgerUpdates` (a send, a spot transfer, a deposit), and
//! Lighter's deposit and withdrawal history. One ledger, one bound, one row
//! numbering, whichever venue writes it.
//!
//! Like the fill and funding ledger it is **history, never state**: written
//! beside the move the sim already makes (in the same engine write, so it is
//! persisted with the balance it records), read by nothing in the account
//! math, bounded at [`LEDGER_BOUND`] rows per account, oldest dropped. Pure.
use super::ledger::LEDGER_BOUND;
use super::{LedgerUpdate, SimState};
use crate::id::AccountId;
use std::collections::VecDeque;

impl SimState {
    /// Append `delta` to the ledger of every party (once each), stamped
    /// `time`. The row's hash names its number in this venue's ledger (`0x`
    /// and 64 hex digits, counting from 1); the number is returned.
    pub fn record_transfer(&mut self, parties: &[AccountId], time: u64, delta: &serde_json::Value) -> u64 {
        self.next_ledger_id = self.next_ledger_id.saturating_add(1);
        let row = LedgerUpdate {
            time,
            hash: format!("0x{:064x}", self.next_ledger_id),
            delta: delta.clone(),
        };
        let mut seen: Vec<AccountId> = Vec::new();
        for party in parties {
            if seen.contains(party) {
                continue;
            }
            seen.push(*party);
            let list = self.transfer_ledger.entry(*party).or_default();
            list.push_back(row.clone());
            while list.len() > LEDGER_BOUND {
                list.pop_front();
            }
        }
        self.next_ledger_id
    }

    /// `who`'s rows from `start_ms` (and up to `end_ms`), oldest first;
    /// `None` when the sim never held an account for it nor wrote it a row.
    #[must_use]
    pub fn transfer_rows(&self, who: AccountId, (start_ms, end_ms): (u64, Option<u64>)) -> Option<Vec<LedgerUpdate>> {
        if !self.accounts.contains_key(&who) && !self.transfer_ledger.contains_key(&who) {
            return None;
        }
        let empty = VecDeque::new();
        let list = self.transfer_ledger.get(&who).unwrap_or(&empty);
        Some(list.iter().filter(|r| r.time >= start_ms && end_ms.is_none_or(|end| r.time <= end)).cloned().collect())
    }
}

/// The number a row's hash names (`None` for a hash this ledger did not
/// write). Pure.
#[must_use]
pub fn row_number(hash: &str) -> Option<u64> {
    u64::from_str_radix(hash.strip_prefix("0x")?.trim_start_matches('0'), 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Law: a row goes to each party once, numbered in order, its number read
    /// back from its hash; the ledger keeps the newest `LEDGER_BOUND`.
    #[test]
    fn rows_are_numbered_once_per_party_and_bounded() {
        let mut state = SimState::default();
        let (a, b) = (AccountId::Index(1), AccountId::Index(2));
        let first = state.record_transfer(&[a, b, a], 10, &serde_json::json!({"n": 1}));
        assert_eq!(first, 1);
        let rows = state.transfer_rows(a, (0, None)).unwrap();
        assert_eq!(rows.len(), 1, "once for a party named twice");
        assert_eq!(row_number(&rows[0].hash), Some(1));
        assert_eq!(state.transfer_rows(b, (0, None)).unwrap().len(), 1);
        assert_eq!(state.transfer_rows(AccountId::Index(3), (0, None)), None);
        for n in 0..LEDGER_BOUND + 5 {
            state.record_transfer(&[a], 11 + n as u64, &serde_json::json!({}));
        }
        let rows = state.transfer_rows(a, (0, None)).unwrap();
        assert_eq!(rows.len(), LEDGER_BOUND);
        assert_eq!(row_number(&rows[LEDGER_BOUND - 1].hash), Some(LEDGER_BOUND as u64 + 6), "the newest kept");
        assert_eq!(state.transfer_rows(a, (10, Some(15))).unwrap().len(), 0, "the six oldest were dropped");
        assert_eq!(state.transfer_rows(a, (16, Some(17))).unwrap().len(), 2, "a window of kept rows");
    }
}
