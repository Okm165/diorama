//! `POST /api/v1/sendTx` (<https://docs.lighter.xyz/api/transactions/sendtx>):
//! a form with `tx_type` and `tx_info`, the signed transaction as the JSON of
//! lighter-go's `txtypes` structs (Go's default encoding: the field names as
//! declared, `OrderInfo`'s promoted into `CreateOrder`;
//! <https://github.com/elliottech/lighter-go/tree/main/types/txtypes>).
//!
//! Four types execute: `CreateOrder` (14), `CancelAllOrders` (16),
//! `Withdraw` (13, the secure withdrawal) and `ChangeECDSAPubKey` (54, an
//! ECDSA API key registered at an account). Every one is checked as Lighter
//! checks it before it queues — the account exists, the nonce is the API
//! key's next, `ExpiredAt` has not passed — and refused in Lighter's codes
//! otherwise; every type but the registration also needs the key already
//! registered at its index (`21108`). A `CreateOrder` is also held to Lighter's order checks at the
//! API: the market's minimums for an order that may rest, and the fat-finger
//! band for a limit order (the rules' `Admission`, which the engine
//! evaluates). With the deployment's `verify_signatures` (on by default) the
//! transaction's `Sig` must be its key's signature of its hash
//! (`crate::signature`; `21120`), and a registration's L1 signature its
//! owner's (`21504`), before its nonce is spent. An admitted transaction executes
//! at once and is final: its record serves status 2 (executed), its nonce is
//! spent, and an order the engine refuses is the order's own `canceled-…`
//! status, not a refused transaction, but for a resting order the account
//! cannot margin: the venue checks that at the API, so it is `21739` and
//! spends no nonce.
use crate::error::{
    Error, Result, FAT_FINGER_PRICE, INACTIVE_ORDER_BOOK, INVALID_EXPIRE_TIME, INVALID_NONCE, INVALID_ORDER_AMOUNT,
    INVALID_PUB_KEY, INVALID_TX_INFO, NOT_ENOUGH_ORDER_MARGIN, PRE_LIQUIDATION, RESTRICTED_WITHDRAWAL, UNSUPPORTED_TX_TYPE, WITHDRAWAL_TOO_HIGH,
    WITHDRAWAL_TOO_LOW,
};
use crate::listing::{MarketDetail, USDC};
use crate::state::{AccountRow, OrderRecord, TxRecord, Withdrawal};
use crate::venue::Venue;
use alloy_primitives::B128;
use diorama_market::engine::admission::Priced;
use diorama_market::engine::order::{CancelSpeed, Order, Tif};
use diorama_market::id::AccountId;
use diorama_market::signer::NonceRefusal;
use diorama_market::Refusal;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::json;
use crate::signature::{check_l1_signature, decode_sig, is_valid_ecdsa, is_valid_schnorr, ApiKey, Attributes};

/// `TxTypeL2Withdraw`.
pub const WITHDRAW: u8 = 13;
/// `TxTypeL2CreateOrder`.
pub const CREATE_ORDER: u8 = 14;
/// `TxTypeL2CancelAllOrders`.
pub const CANCEL_ALL_ORDERS: u8 = 16;
/// `TxTypeChangeECDSAPubKey`: an ECDSA API key registered at an account.
pub const CHANGE_ECDSA_PUB_KEY: u8 = 54;
/// `TxTypeL2ChangePubKey`: a Schnorr API key registered at an account.
pub const CHANGE_PUB_KEY: u8 = 8;

/// Order types (`LimitOrder`, `MarketOrder`); the trigger and TWAP types are
/// not simulated.
const LIMIT: u8 = 0;
const MARKET: u8 = 1;
/// Time in force (`ImmediateOrCancel`, `GoodTillTime`, `PostOnly`).
const IOC: u8 = 0;
const GTT: u8 = 1;
const POST_ONLY: u8 = 2;
/// `ImmediateCancelAll` (the scheduled forms are not simulated).
const IMMEDIATE_CANCEL_ALL: u8 = 0;
/// `AttributeTypeCancelAllMarketIndex`: a cancel-all scoped to one market.
const CANCEL_ALL_MARKET: &str = "5";
/// `AssetRouteType_Perps`.
const ROUTE_PERPS: u8 = 0;
/// `MinOrderIndex = MaxClientOrderIndex + 1 = 2^48`: order indexes start
/// above every client order index.
const MIN_ORDER_INDEX: i64 = 1 << 48;
/// The least secure withdrawal: 1 USDC (docs, Deposits, Transfers and
/// Withdrawals: "Minimum 1 USDC equiv."), in exchange units.
const MIN_WITHDRAWAL: u64 = 1_000_000;

/// `L2CreateOrderTxInfo` with its `OrderInfo` (the fields executed).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CreateOrder {
    pub account_index: i64,
    pub api_key_index: u8,
    pub market_index: i64,
    pub client_order_index: i64,
    pub base_amount: i64,
    pub price: u32,
    pub is_ask: u8,
    #[serde(rename = "Type")]
    pub kind: u8,
    pub time_in_force: u8,
    pub reduce_only: u8,
    #[serde(default)]
    pub trigger_price: u32,
    #[serde(default)]
    pub order_expiry: i64,
    pub expired_at: i64,
    pub nonce: i64,
    /// The API key's signature (Go's base64 of its bytes).
    #[serde(default)]
    pub sig: String,
    #[serde(default, rename = "L2TxAttributes")]
    pub attributes: Option<Attributes>,
}

/// `L2CancelAllOrdersTxInfo`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CancelAllOrders {
    pub account_index: i64,
    pub api_key_index: u8,
    pub time_in_force: u8,
    #[serde(default)]
    pub time: i64,
    pub expired_at: i64,
    pub nonce: i64,
    #[serde(default)]
    pub sig: String,
    #[serde(default, rename = "L2TxAttributes")]
    pub attributes: Option<Attributes>,
}

/// `L2WithdrawTxInfo`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Withdraw {
    pub from_account_index: i64,
    pub api_key_index: u8,
    pub asset_index: i16,
    pub route_type: u8,
    pub amount: u64,
    pub expired_at: i64,
    pub nonce: i64,
    #[serde(default)]
    pub sig: String,
    #[serde(default, rename = "L2TxAttributes")]
    pub attributes: Option<Attributes>,
}

/// `L2ChangePubKeyTxInfo`: a Schnorr key (40 bytes, an ECgFp5 point's
/// encoding) installed at the account's index, with its L2 signature (`Sig`)
/// and the owner's L1 one (`L1Sig`), both verified (`crate::signature`).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ChangePubKey {
    pub account_index: i64,
    pub api_key_index: u8,
    pub pub_key: Vec<u8>,
    #[serde(default, rename = "L1Sig")]
    pub l1_sig: String,
    pub expired_at: i64,
    pub nonce: i64,
    #[serde(default)]
    pub sig: String,
    #[serde(default, rename = "L2TxAttributes")]
    pub attributes: Option<Attributes>,
}

/// `ChangeECDSAPubKeyTxInfo`: the key installed at the account's index, with
/// its L2 signature (`Sig`) and the owner's L1 one (`L1Sig`).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ChangeEcdsaPubKey {
    pub account_index: i64,
    pub api_key_index: u8,
    pub pub_key: Vec<u8>,
    /// The owner's signature of the registration message, in hex.
    #[serde(default, rename = "L1Sig")]
    pub l1_sig: String,
    pub expired_at: i64,
    pub nonce: i64,
    #[serde(default)]
    pub sig: String,
    #[serde(default, rename = "L2TxAttributes")]
    pub attributes: Option<Attributes>,
}

/// A key registration of either scheme, as its transaction carries it.
struct Registration<'a> {
    key: ApiKey,
    /// The transaction's signed hash.
    hash: [u8; 40],
    /// The installed key's signature of it (the current key's, revoking).
    sig: &'a str,
    /// The owner's L1 signature and the message it signs.
    l1: (&'a str, String),
}

/// The fields every transaction is admitted on.
#[derive(Debug, Clone, Copy)]
struct Signer {
    account: u64,
    api_key: u8,
    nonce: i64,
    expired_at: i64,
}

/// What `sendTx` answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub tx_hash: String,
    pub executed_at: u64,
}

/// What one execution did, for the transaction's `event_info`.
struct Executed {
    event: serde_json::Value,
}

impl Venue {
    /// Admit and execute one transaction (see the module docs).
    pub fn send_tx(&self, tx_type: u8, tx_info: &str) -> Result<Sent> {
        let chain_id = self.settings.signatures.chain_id;
        let sent = (tx_type, tx_info);
        match tx_type {
            CREATE_ORDER => {
                let tx: CreateOrder = parse(tx_info)?;
                let signer = signer(tx.account_index, tx.api_key_index, tx.nonce, tx.expired_at)?;
                let row = self.admit(signer)?;
                let hash = tx.signed_hash(chain_id)?;
                self.check_signature(self.require_key(signer)?, &hash, &tx.sig)?;
                let executed = self.create_order(&tx, signer.account)?;
                self.commit((sent, hash), signer, row, &executed)
            }
            CANCEL_ALL_ORDERS => {
                let tx: CancelAllOrders = parse(tx_info)?;
                let signer = signer(tx.account_index, tx.api_key_index, tx.nonce, tx.expired_at)?;
                let row = self.admit(signer)?;
                let hash = tx.signed_hash(chain_id)?;
                self.check_signature(self.require_key(signer)?, &hash, &tx.sig)?;
                let executed = self.cancel_all(&tx, signer.account)?;
                self.commit((sent, hash), signer, row, &executed)
            }
            WITHDRAW => {
                let tx: Withdraw = parse(tx_info)?;
                let signer = signer(tx.from_account_index, tx.api_key_index, tx.nonce, tx.expired_at)?;
                let row = self.admit(signer)?;
                let hash = tx.signed_hash(chain_id)?;
                self.check_signature(self.require_key(signer)?, &hash, &tx.sig)?;
                self.withdraw(&tx, signer, row, (sent, hash))
            }
            CHANGE_PUB_KEY | CHANGE_ECDSA_PUB_KEY => self.key_registration(sent),
            _ => Err(Error::rejected(UNSUPPORTED_TX_TYPE)),
        }
    }

    /// A key registration: a Schnorr key (`ChangePubKey`, 8) or an ECDSA key
    /// (`ChangeECDSAPubKey`, 54), each checked as a point of its scheme (or
    /// its scheme's zero key) before anything else (`21108`).
    fn key_registration(&self, sent: (u8, &str)) -> Result<Sent> {
        let chain_id = self.settings.signatures.chain_id;
        let invalid = || Error::rejected(INVALID_PUB_KEY);
        if sent.0 == CHANGE_PUB_KEY {
            let tx: ChangePubKey = parse(sent.1)?;
            let key = <[u8; 40]>::try_from(tx.pub_key.as_slice()).ok().filter(is_valid_schnorr).ok_or_else(invalid)?;
            let signer = signer(tx.account_index, tx.api_key_index, tx.nonce, tx.expired_at)?;
            let registration = Registration {
                key: ApiKey::Schnorr(key),
                hash: tx.signed_hash(chain_id, &key)?,
                sig: &tx.sig,
                l1: (&tx.l1_sig, tx.l1_message(&key)),
            };
            return self.registration(sent, signer, &registration);
        }
        let tx: ChangeEcdsaPubKey = parse(sent.1)?;
        let key = <[u8; 33]>::try_from(tx.pub_key.as_slice()).ok().filter(is_valid_ecdsa).ok_or_else(invalid)?;
        let signer = signer(tx.account_index, tx.api_key_index, tx.nonce, tx.expired_at)?;
        let registration = Registration {
            key: ApiKey::Ecdsa(key),
            hash: tx.signed_hash(chain_id, &key)?,
            sig: &tx.sig,
            l1: (&tx.l1_sig, tx.l1_message(chain_id, &key)),
        };
        self.registration(sent, signer, &registration)
    }

    /// A key registration of either scheme: admitted, its signatures checked
    /// (`check_registration`), the key installed, the transaction recorded.
    fn registration(&self, sent: (u8, &str), signer: Signer, registration: &Registration<'_>) -> Result<Sent> {
        let row = self.admit(signer)?;
        self.check_registration(signer, row, registration)?;
        let executed = self.register(registration, signer)?;
        // Lighter shows a type-54 registration's `PubKey` in `info` as an
        // empty string, and the key's address as `event_info.x`
        let shown = if sent.0 == CHANGE_ECDSA_PUB_KEY { without_key(sent.1) } else { sent.1.to_owned() };
        self.commit(((sent.0, &shown), registration.hash), signer, row, &executed)
    }

    /// Lighter's checks before a transaction queues: the account, the
    /// expiry, the nonce.
    fn admit(&self, signer: Signer) -> Result<AccountRow> {
        let row = self.account_row(signer.account)?;
        let now = i64::try_from(crate::now_ms()).unwrap_or(i64::MAX);
        if signer.expired_at != 0 && signer.expired_at < now {
            return Err(Error::rejected(INVALID_EXPIRE_TIME));
        }
        let book = self.read_state(|s| s.nonce_book(signer.account, signer.api_key));
        let refused = |expected: String| {
            Error::rejected_with(INVALID_NONCE, &format!("expected {expected}, got {}", signer.nonce))
        };
        let nonce = u64::try_from(signer.nonce).map_err(|_| refused("a nonce of at least 0".into()))?;
        match self.sim.rules().nonces.check(&book, nonce, crate::now_ms()) {
            Ok(()) => Ok(row),
            Err(NonceRefusal::NotNext { expected }) => Err(refused(expected.to_string())),
            Err(other) => Err(refused(format!("{other:?}"))),
        }
    }

    /// The key registered at the signer's index: one the venue does not
    /// show, or a revoked one, cannot sign (Lighter's `21108`).
    fn require_key(&self, signer: Signer) -> Result<ApiKey> {
        self.read_state(|s| s.api_key(signer.account, signer.api_key))
            .and_then(|bytes| ApiKey::from_bytes(&bytes))
            .filter(|key| !key.is_revoked())
            .ok_or_else(|| Error::rejected(INVALID_PUB_KEY))
    }

    /// Whether `sig` is `key`'s signature of the transaction's hash
    /// (Lighter's `21120` otherwise), when the deployment verifies
    /// signatures. Refused before the nonce is spent.
    fn check_signature(&self, key: ApiKey, hash: &[u8; 40], sig: &str) -> Result<()> {
        if !self.settings.signatures.verify {
            return Ok(());
        }
        key.verify(hash, &decode_sig(sig)?).map_err(crate::signature::Fault::refusal)
    }

    /// A registration's signatures, when the deployment verifies them: the
    /// installed key signs the transaction (it proves the key is held) and the
    /// account's owner signs Lighter's registration message (`21504`). A
    /// revocation (the scheme's zero key) is signed by the key it revokes and
    /// needs no L1 signature (ECDSA API keys guide, "Revoking a key").
    fn check_registration(&self, signer: Signer, row: AccountRow, registration: &Registration<'_>) -> Result<()> {
        if !self.settings.signatures.verify {
            return Ok(());
        }
        if registration.key.is_revoked() {
            let current = self.require_key(signer)?;
            return self.check_signature(current, &registration.hash, registration.sig);
        }
        self.check_signature(registration.key, &registration.hash, registration.sig)?;
        let (l1_sig, message) = &registration.l1;
        check_l1_signature(l1_sig, message, row.l1_address)
    }

    /// Install the registration's key at its index.
    fn register(&self, registration: &Registration<'_>, signer: Signer) -> Result<Executed> {
        let bytes = registration.key.bytes();
        self.with_state(|s| {
            s.set_api_key(signer.account, signer.api_key, bytes);
            Ok(())
        })?;
        Ok(Executed {
            event: json!({
                "type": if registration.key.key_type() == 0 { "ChangePubKey" } else { "ChangeEcdsaPubKey" },
                "account_index": signer.account,
                "api_key_index": signer.api_key,
                "x": registration.key.shown()
            }),
        })
    }

    /// Spend the nonce and record the executed transaction.
    fn commit(&self, ((tx_type, info), digest): ((u8, &str), [u8; 40]), signer: Signer, row: AccountRow, executed: &Executed) -> Result<Sent> {
        let at_ms = crate::now_ms();
        self.with_state(|s| {
            let nonce = u64::try_from(signer.nonce).unwrap_or_default();
            s.spend_nonce((signer.account, signer.api_key), self.sim.rules().nonces, nonce);
            let sequence_index = s.next_sequence();
            let hash = alloy_primitives::hex::encode(digest);
            s.record_tx(TxRecord {
                hash: hash.clone(),
                tx_type,
                info: info.to_string(),
                event_info: executed.event.to_string(),
                status: 2,
                account_index: signer.account,
                l1_address: row.l1_address,
                nonce: signer.nonce,
                expire_at: signer.expired_at,
                api_key_index: signer.api_key,
                sequence_index,
                at_ms,
            });
            Ok(Sent {
                tx_hash: hash,
                executed_at: at_ms,
            })
        })
    }

    /// A `CreateOrder`: the order goes to the engine, and its outcome is the
    /// order's record.
    fn create_order(&self, tx: &CreateOrder, account: u64) -> Result<Executed> {
        let detail = self.listed_market(tx.market_index)?;
        let order = engine_order(tx, &detail)?;
        let priced = if tx.kind == LIMIT { Priced::Limit } else { Priced::Worst };
        self.sim.admit(&*self.market, &order, priced).map_err(admission_refusal)?;
        self.pre_liquidation(account, &order)?;
        let outcome = self.place(account, &order, tx.time_in_force);
        // A resting order is margin-checked before it is placed: the venue
        // refuses it at the API (`21739`) and spends no nonce. A taker (IOC)
        // is not; matching cancels it (`canceled-margin-not-allowed`). Lighter
        // Core Concepts, "When a rejected transaction consumes its nonce".
        if tx.time_in_force != IOC && matches!(outcome, Outcome::Refused(Some(Refusal::Margin))) {
            return Err(Error::rejected(NOT_ENOUGH_ORDER_MARGIN));
        }
        let now = crate::now_ms();
        let record = self.with_state(|s| {
            let order_index = MIN_ORDER_INDEX + i64::try_from(s.next_sequence()).unwrap_or(i64::MAX - MIN_ORDER_INDEX);
            let record = order_record(tx, &detail, (order_index, now), &outcome);
            s.record_order(account, record.clone());
            Ok(record)
        })?;
        Ok(Executed {
            event: json!({
                "order_index": record.order_index,
                "client_order_index": record.client_order_index,
                "status": record.status,
                "filled_base_amount": record.filled_base.to_string(),
                "filled_quote_amount": record.filled_quote.to_string(),
            }),
        })
    }

    /// Lighter's pre-liquidation rule (`21111`): while the account's value sits
    /// between its initial and maintenance requirements, an order may only
    /// leave every position no larger and not lower the value to maintenance
    /// ratio. The engine computes the rule (`pre_liquidation_refusal`); this
    /// names Lighter's refusal so the API serves `21111` and the nonce is not
    /// spent.
    fn pre_liquidation(&self, account: u64, order: &Order) -> Result<()> {
        if self
            .sim
            .pre_liquidation_refusal(&*self.market, AccountId::Index(account), order)?
        {
            return Err(Error::rejected(PRE_LIQUIDATION));
        }
        Ok(())
    }

    /// The listed market with id `market_index`, or Lighter's refusal.
    fn listed_market(&self, market_index: i64) -> Result<MarketDetail> {
        let listing = self.market.listing().ok_or(diorama_market::Error::Warming)?;
        u16::try_from(market_index)
            .ok()
            .and_then(|id| listing.by_id(id))
            .map(|m| m.detail.clone())
            .ok_or_else(|| Error::rejected(INACTIVE_ORDER_BOOK))
    }

    /// The order to the engine: an IOC takes, a GTT or post-only order may
    /// rest. A refusal is the outcome, not a fault.
    fn place(&self, account: u64, order: &Order, time_in_force: u8) -> Outcome {
        let who = AccountId::Index(account);
        let market = &*self.market;
        let placed = if time_in_force == IOC {
            self.sim.order(market, who, order).map(|fill| (Some(fill), None))
        } else {
            self.sim.place(market, who, order).map(|placed| (placed.fill, placed.resting))
        };
        match placed {
            Ok((fill, resting)) => Outcome::Placed {
                filled: fill.map(|f| (f.total_sz, f.avg_px)),
                resting,
            },
            Err(e) => Outcome::Refused(e.refusal()),
        }
    }

    /// A `CancelAllOrders` (immediate): every resting order of the account,
    /// or of one market when the transaction names it.
    fn cancel_all(&self, tx: &CancelAllOrders, account: u64) -> Result<Executed> {
        if tx.time_in_force != IMMEDIATE_CANCEL_ALL {
            return Err(Error::rejected_with(INVALID_TX_INFO, "a scheduled cancel-all is not simulated"));
        }
        let only = match tx.attributes.as_ref().and_then(|a| a.get(CANCEL_ALL_MARKET)) {
            Some(id) => Some(self.listed_market(*id)?.symbol),
            None => None,
        };
        let who = AccountId::Index(account);
        let mut canceled = Vec::new();
        for order in self.sim.resting_orders(Some(who))? {
            if only.as_ref().is_some_and(|symbol| *symbol != order.coin) {
                continue;
            }
            self.sim.cancel(who, &order.coin, order.oid, CancelSpeed::Normal)?;
            canceled.push(order.oid);
        }
        Ok(Executed {
            event: json!({ "canceled_orders": canceled.len() }),
        })
    }

    /// A secure withdrawal (USDC, from the perps route): debited now, paid on
    /// L1 to the account's owner once the withdrawal delay in force now (the
    /// real venue's, [`Venue::withdrawal_delay_ms`]) has passed. Less
    /// than 1 USDC, or more than the served `available_balance` (and the
    /// collateral itself: unrealized gains stay), are Lighter's refusals.
    fn withdraw(&self, tx: &Withdraw, signer: Signer, row: AccountRow, sent: ((u8, &str), [u8; 40])) -> Result<Sent> {
        if u32::try_from(tx.asset_index).ok() != Some(USDC) || tx.route_type != ROUTE_PERPS {
            return Err(Error::rejected(RESTRICTED_WITHDRAWAL));
        }
        if tx.amount < MIN_WITHDRAWAL {
            return Err(Error::rejected(WITHDRAWAL_TOO_LOW));
        }
        let amount = crate::venue::usdc(u128::from(tx.amount))?;
        let who = AccountId::Index(signer.account);
        let account = self.sim.account(who)?.unwrap_or_default();
        // What the account document serves as available: the cross value
        // above the initial requirement (a healthy account stays healthy).
        let (_, figures) = self.figures(&account)?;
        if amount > figures.available.min(figures.collateral) {
            return Err(Error::rejected(WITHDRAWAL_TOO_HIGH));
        }
        self.sim.with_account(who, |a| a.credit_perp("", -amount, "lighter withdrawal"))?;
        self.sim.mark_dirty()?;
        let executed = Executed {
            event: json!({ "asset_index": tx.asset_index, "amount": tx.amount, "to": row.l1_address }),
        };
        let out = self.commit(sent, signer, row, &executed)?;
        let delay_ms = self.withdrawal_delay_ms();
        let claimable_at_ms = out.executed_at.saturating_add(delay_ms);
        tracing::info!(
            tx_hash = %out.tx_hash,
            account = signer.account,
            owner = %row.l1_address,
            amount = tx.amount,
            delay_secs = delay_ms / 1000,
            claimable_at_ms,
            "lighter: secure withdrawal queued; claimable on L1 after the venue's withdrawal delay"
        );
        self.with_state(|s| {
            s.withdrawals.push(Withdrawal {
                account_index: signer.account,
                l1_address: row.l1_address,
                asset_index: USDC as u16,
                amount: tx.amount,
                claimable_at_ms,
                tx_hash: out.tx_hash.clone(),
                credited: false,
            });
            Ok(())
        })?;
        self.record_transfer(signer.account, out.executed_at, &crate::history::withdraw_row(&out.tx_hash, amount))?;
        Ok(out)
    }
}

/// What the engine did with an order: placed, or refused with the kind the
/// engine named (`None`: a fault that is not a refusal).
enum Outcome {
    Placed {
        filled: Option<(Decimal, Decimal)>,
        resting: Option<u64>,
    },
    Refused(Option<Refusal>),
}

/// The transaction's JSON, or Lighter's refusal.
/// A registration's `tx_info` as Lighter shows it back: its `PubKey` an
/// empty string (the key is shown as its address in `event_info.x`).
fn without_key(tx_info: &str) -> String {
    let mut info: serde_json::Value = serde_json::from_str(tx_info).unwrap_or_default();
    if let Some(fields) = info.as_object_mut() {
        fields.insert("PubKey".into(), serde_json::Value::String(String::new()));
    }
    info.to_string()
}

fn parse<T: serde::de::DeserializeOwned>(tx_info: &str) -> Result<T> {
    serde_json::from_str(tx_info).map_err(|e| Error::rejected_with(INVALID_TX_INFO, &e.to_string()))
}

/// The signer fields, the account index in range.
fn signer(account: i64, api_key: u8, nonce: i64, expired_at: i64) -> Result<Signer> {
    let account = u64::try_from(account).map_err(|_| Error::rejected(crate::error::INVALID_ACCOUNT_INDEX))?;
    Ok(Signer {
        account,
        api_key,
        nonce,
        expired_at,
    })
}


/// The engine's admission refusal in Lighter's code, so it spends no nonce
/// (Core Concepts, "When a rejected transaction consumes its nonce"): an
/// order that may rest below the market's minimums is `21706`, a limit
/// outside the fat-finger band `21733`; any other fault is itself.
fn admission_refusal(fault: diorama_market::Error) -> Error {
    match fault.refusal() {
        Some(Refusal::BelowMinimum) => Error::rejected(INVALID_ORDER_AMOUNT),
        Some(Refusal::FatFinger) => Error::rejected(FAT_FINGER_PRICE),
        _ => Error::from(fault),
    }
}

/// The engine's order of a `CreateOrder`: the integer size and price at the
/// market's decimals, the client order index as the order's client id.
fn engine_order(tx: &CreateOrder, detail: &MarketDetail) -> Result<Order> {
    if !matches!(tx.kind, LIMIT | MARKET) || !matches!(tx.time_in_force, IOC | GTT | POST_ONLY) {
        let what = format!("order type {} with time in force {} is not simulated", tx.kind, tx.time_in_force);
        return Err(Error::rejected_with(INVALID_TX_INFO, &what));
    }
    let tif = match tx.time_in_force {
        GTT => Tif::Gtc,
        POST_ONLY => Tif::Alo,
        _ => Tif::Ioc,
    };
    Ok(Order {
        coin: detail.symbol.clone(),
        is_buy: tx.is_ask == 0,
        size: detail.size_of(tx.base_amount),
        limit_px: Some(detail.price_of(tx.price)),
        tif,
        reduce_only: tx.reduce_only != 0,
        cloid: client_id(tx.client_order_index),
        trigger: None,
    })
}

/// A client order index as the engine's client id (`None`: the nil index).
#[must_use]
pub fn client_id(client_order_index: i64) -> Option<B128> {
    let index = u64::try_from(client_order_index).ok().filter(|i| *i > 0)?;
    let mut bytes = [0u8; 16];
    bytes[8..].copy_from_slice(&index.to_be_bytes());
    Some(B128::from(bytes))
}

/// The order's record from its outcome.
fn order_record(tx: &CreateOrder, detail: &MarketDetail, (order_index, now): (i64, u64), outcome: &Outcome) -> OrderRecord {
    let initial_base = detail.size_of(tx.base_amount);
    let (status, filled_base, filled_quote) = match outcome {
        Outcome::Placed { filled, resting } => {
            let (size, avg) = filled.unwrap_or((Decimal::ZERO, Decimal::ZERO));
            let status = match (resting, size == initial_base) {
                (Some(_), _) => "open",
                (None, true) => "filled",
                (None, false) => "canceled-not-enough-liquidity",
            };
            (status.to_string(), size, size * avg)
        }
        Outcome::Refused(refusal) => (refusal_status(*refusal).to_string(), Decimal::ZERO, Decimal::ZERO),
    };
    OrderRecord {
        order_index,
        client_order_index: tx.client_order_index,
        market_id: detail.market_id,
        symbol: detail.symbol.clone(),
        initial_base,
        price: detail.price_of(tx.price),
        nonce: tx.nonce,
        is_ask: tx.is_ask != 0,
        kind: tx.kind,
        time_in_force: tx.time_in_force,
        reduce_only: tx.reduce_only != 0,
        order_expiry: tx.order_expiry,
        status,
        filled_base,
        filled_quote,
        created_at: now,
        updated_at: now,
    }
}

/// The order status of an engine refusal, in Lighter's names: one per kind
/// the engine names, `canceled` for every other.
#[must_use]
pub fn refusal_status(refusal: Option<Refusal>) -> &'static str {
    match refusal {
        Some(Refusal::ReduceOnly) => "canceled-reduce-only",
        Some(Refusal::Margin) => "canceled-margin-not-allowed",
        Some(Refusal::PostOnly) => "canceled-post-only",
        Some(Refusal::NoLiquidity) => "canceled-not-enough-liquidity",
        Some(
            Refusal::Request
            | Refusal::OracleBand
            | Refusal::BelowMinimum
            | Refusal::FatFinger
            | Refusal::Tick
            | Refusal::TriggerPrice
            | Refusal::SpotBalance,
        )
        | None => "canceled",
    }
}
