//! What the Lighter venue keeps beside its engine: the accounts Lighter keys
//! by index with the L1 address that owns each, the next nonce of each
//! (account, API key), the transactions `sendTx` executed, the orders they
//! placed, the secure withdrawals waiting for the L1 batch, and the deposit
//! logs the gateway credited. Persisted as one JSON file; the engine's own
//! accounts (balances, positions, fills) and the gateway's cursor persist in
//! the engine's (`diorama_devnet::venue_store`).
use alloy_primitives::Address;
use diorama_market::signer::{NonceBook, NonceRule};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

/// How many transactions `GET /api/v1/tx` can still answer for.
pub const TX_HISTORY: usize = 10_000;
/// How many deposit logs the gateway remembers having credited.
pub const DEPOSIT_HISTORY: usize = 10_000;
/// How many orders per account `accountOrders` can still answer for
/// (Lighter's docs: "the last 10K active orders").
pub const ORDER_HISTORY: usize = 10_000;

/// The venue's state (see the module docs).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct LighterState {
    #[serde(default)]
    pub accounts: BTreeMap<u64, AccountRow>,
    /// The nonces each (account, API key) signer spent, under the venue's
    /// `NonceRule` (an older file's bare next nonce reads as its book).
    #[serde(default)]
    pub nonces: BTreeMap<u64, BTreeMap<u8, NonceBook>>,
    /// The public key (33 bytes, compressed ECDSA) registered at each account
    /// and API key index: a transaction signed by an index with none is
    /// refused (Lighter's `21108`).
    #[serde(default)]
    pub api_keys: BTreeMap<u64, BTreeMap<u8, Vec<u8>>>,
    #[serde(default)]
    pub txs: BTreeMap<String, TxRecord>,
    /// The hashes in execution order (the history's bound).
    #[serde(default)]
    pub tx_order: VecDeque<String>,
    /// The orders per account, oldest first.
    #[serde(default)]
    pub orders: BTreeMap<u64, VecDeque<OrderRecord>>,
    #[serde(default)]
    pub withdrawals: Vec<Withdrawal>,
    /// The last sequence index handed out (a transaction's and an order's).
    #[serde(default)]
    pub sequence: u64,
    /// The gateway's cursor as a file written before the engine's file
    /// carried it holds it: read once by `Venue::load`, never written (the
    /// cursor is `Venue::cursor`, saved with the engine).
    #[serde(default, skip_serializing)]
    pub gateway_block: Option<u64>,
    /// The deposit logs credited (`tx hash:log index`), so a rescan never
    /// credits one twice.
    #[serde(default)]
    pub deposits: VecDeque<String>,
    /// The real venue's `withdrawalDelay` as last read (`crate::delay`): the
    /// delay in force, kept across restarts and through an upstream that
    /// cannot be read; `None` until the first read.
    #[serde(default)]
    pub withdrawal_delay: Option<DelayRead>,
    /// The read-only tokens the venue issued (`crate::tokens`), revoked ones
    /// included: a token is valid because the venue keeps it.
    #[serde(default)]
    pub read_tokens: Vec<crate::tokens::ReadToken>,
    /// The last read-only token id handed out.
    #[serde(default)]
    pub last_token_id: u64,
}

/// One read of the real venue's `withdrawalDelay`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct DelayRead {
    pub seconds: u64,
    /// When it was read (ms).
    pub read_at_ms: u64,
}

/// One account: the L1 address that owns it and when it was created.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountRow {
    pub l1_address: Address,
    pub created_at: u64,
}

/// One executed transaction, as `GET /api/v1/tx` serves it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TxRecord {
    pub hash: String,
    pub tx_type: u8,
    /// The `tx_info` as sent.
    pub info: String,
    /// What the execution did, as JSON text.
    pub event_info: String,
    /// Lighter's status: 0 failed, 2 executed.
    pub status: u8,
    pub account_index: u64,
    pub l1_address: Address,
    pub nonce: i64,
    pub expire_at: i64,
    pub api_key_index: u8,
    pub sequence_index: u64,
    pub at_ms: u64,
}

/// One order a `CreateOrder` placed: the static fields Lighter serves that the
/// engine's order does not carry (the client's index, the order type, the
/// nonce and expiry, when it was created). The order's **live state** — open,
/// filled, canceled and the filled amounts — is the engine's
/// `RestingOrder`/`TerminalOrder`, found by the client id (`cloid`) the engine
/// stores; this row is the projection of the static fields beside it, never a
/// second status.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OrderRecord {
    pub order_index: i64,
    pub client_order_index: i64,
    pub market_id: u16,
    pub symbol: String,
    pub initial_base: Decimal,
    pub price: Decimal,
    pub nonce: i64,
    pub is_ask: bool,
    /// Lighter's order type (0 limit, 1 market).
    pub kind: u8,
    /// Lighter's time in force (0 IOC, 1 GTT, 2 post-only).
    pub time_in_force: u8,
    pub reduce_only: bool,
    pub order_expiry: i64,
    /// Lighter's order status (`open`, `filled`, `canceled-…`), the fallback
    /// for an IOC that never rested (the engine keeps no terminal row for the
    /// direct take path); a resting or canceled order reads the engine's.
    pub status: String,
    pub filled_base: Decimal,
    pub filled_quote: Decimal,
    pub created_at: u64,
    pub updated_at: u64,
}

/// One secure withdrawal: debited on the exchange, claimable on L1 once the
/// withdrawal delay in force when it was requested has passed (the gateway
/// then writes it into ZkLighter's pending balance).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Withdrawal {
    pub account_index: u64,
    pub l1_address: Address,
    pub asset_index: u16,
    /// In the asset's exchange units (USDC: 10⁻⁶).
    pub amount: u64,
    pub claimable_at_ms: u64,
    pub tx_hash: String,
    /// Written into the pending balance on the fork.
    pub credited: bool,
}

impl LighterState {
    /// The account owned by `address` (the first, if several).
    #[must_use]
    pub fn index_of(&self, address: Address) -> Option<u64> {
        self.accounts
            .iter()
            .find(|(_, row)| row.l1_address == address)
            .map(|(index, _)| *index)
    }

    /// The nonces the account's API key spent (none for a key never used).
    #[must_use]
    pub fn nonce_book(&self, account: u64, api_key: u8) -> NonceBook {
        self.nonces
            .get(&account)
            .and_then(|keys| keys.get(&api_key))
            .cloned()
            .unwrap_or_default()
    }

    /// The next nonce of the account's API key under the venue's sequence
    /// (0 for a key never used: Lighter's `MinNonce`).
    #[must_use]
    pub fn next_nonce(&self, account: u64, api_key: u8) -> i64 {
        let next = NonceRule::Sequential.next(&self.nonce_book(account, api_key)).unwrap_or_default();
        i64::try_from(next).unwrap_or(i64::MAX)
    }

    /// The key registered at the account's index, if one is.
    #[must_use]
    pub fn api_key(&self, account: u64, api_key: u8) -> Option<Vec<u8>> {
        self.api_keys.get(&account).and_then(|keys| keys.get(&api_key)).cloned()
    }

    /// Register `public` at the account's key index, replacing one there.
    pub fn set_api_key(&mut self, account: u64, api_key: u8, public: Vec<u8>) {
        self.api_keys.entry(account).or_default().insert(api_key, public);
    }

    /// Spend `nonce` for the key under `rule` (checked first).
    pub fn spend_nonce(&mut self, (account, api_key): (u64, u8), rule: NonceRule, nonce: u64) {
        rule.spend(self.nonces.entry(account).or_default().entry(api_key).or_default(), nonce);
    }

    /// The next sequence index.
    pub fn next_sequence(&mut self) -> u64 {
        self.sequence = self.sequence.saturating_add(1);
        self.sequence
    }

    /// Record an executed transaction (the oldest past the bound is
    /// forgotten).
    pub fn record_tx(&mut self, tx: TxRecord) {
        self.tx_order.push_back(tx.hash.clone());
        self.txs.insert(tx.hash.clone(), tx);
        while self.tx_order.len() > TX_HISTORY {
            if let Some(old) = self.tx_order.pop_front() {
                self.txs.remove(&old);
            }
        }
    }

    /// Record an order (the account's oldest past the bound is forgotten).
    pub fn record_order(&mut self, account: u64, order: OrderRecord) {
        let orders = self.orders.entry(account).or_default();
        orders.push_back(order);
        while orders.len() > ORDER_HISTORY {
            orders.pop_front();
        }
    }

    /// Note the deposit log `id` as credited: `false` when it already was.
    pub fn credit_once(&mut self, id: &str) -> bool {
        if self.deposits.iter().any(|seen| seen == id) {
            return false;
        }
        self.deposits.push_back(id.to_string());
        while self.deposits.len() > DEPOSIT_HISTORY {
            self.deposits.pop_front();
        }
        true
    }

    /// The account's order with `client_order_index` (the latest, if the
    /// index was reused).
    #[must_use]
    pub fn order_by_client(&self, account: u64, client_order_index: i64) -> Option<&OrderRecord> {
        self.orders
            .get(&account)?
            .iter()
            .rev()
            .find(|o| o.client_order_index == client_order_index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nonces run per (account, API key) from zero; a state file round-trips.
    #[test]
    fn nonces_run_per_key_and_the_state_round_trips() {
        let mut state = LighterState::default();
        assert_eq!(state.next_nonce(7, 3), 0);
        state.spend_nonce((7, 3), NonceRule::Sequential, 0);
        state.spend_nonce((7, 4), NonceRule::Sequential, 41);
        assert_eq!((state.next_nonce(7, 3), state.next_nonce(7, 4)), (1, 42));
        state.accounts.insert(
            7,
            AccountRow {
                l1_address: Address::repeat_byte(0xab),
                created_at: 1,
            },
        );
        assert_eq!(state.index_of(Address::repeat_byte(0xab)), Some(7));
        let text = serde_json::to_string(&state).unwrap();
        assert_eq!(serde_json::from_str::<LighterState>(&text).unwrap(), state);
    }
}
