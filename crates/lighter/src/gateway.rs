//! The venue's Ethereum boundary, on the mirror's fork of Ethereum, against
//! Lighter's real contracts (<https://github.com/elliottech/lighter-contracts>,
//! the `ZkLighter` proxy at `0x3B4D794a66304F130a4Db8F2551B0070dfCf5ca7`).
//!
//! - **Deposits.** `ZkLighter.deposit(_to, _assetIndex, _routeType, _amount)`
//!   runs on the fork as on mainnet: it takes the tokens, gives a new L1
//!   address its account index, and emits `Deposit(toAccountIndex,
//!   toAddress, assetIndex, routeType, baseAmount)` (`IEvents.sol`). The
//!   gateway scans those logs and credits the account, once per log: USDC
//!   (asset 3) to the perps route (0), `baseAmount × tickSize` of the asset's
//!   `assetConfigs` in exchange units. Another asset or route is named in the
//!   log and not credited.
//! - **Secure withdrawals.** Once a withdrawal's delay (the real venue's
//!   `withdrawalDelay` in force when it was requested, `crate::delay`) has passed
//!   the gateway adds it to `pendingAssetBalances[asset][account]` in the
//!   proxy's storage — what Lighter's batch execution does through
//!   `increaseBalanceToWithdraw` — and reads it back through
//!   `getPendingBalance`; the owner claims it with
//!   `withdrawPendingBalance(owner, asset, amount)`, which pays from the
//!   proxy's real token balance. The mapping sits at storage slot 498
//!   (`ExtendableStorage`: after `__gap[420]` from slot 73; checked on
//!   mainnet against `assetConfigs` at 496 and `coreMessaging` at 500), its
//!   `PendingBalance {uint128 balanceToWithdraw; uint8 gasReserveValue}`
//!   packed in one word, the reserve written `0xff`
//!   (`FILLED_GAS_RESERVE_VALUE`).
//!
//! The mirror's fork applies mainnet's storage changes for a watch-list and
//! replays no transactions: the deposits it logs are the mirror's own. The
//! blocks at or below the fork's pin are mainnet's own history (anvil answers
//! their logs from its source), so they are never scanned.
//!
//! **Where a scan starts** ([`scan_start`]). The cursor is the last block
//! scanned, kept with the engine across restarts, and it belongs to one chain
//! instance. A cursor above the head means the chain is not the one it was
//! taken on (a re-fork at a new epoch, a rewind): the scan starts again at
//! the fork's pin, every deposit on this chain is seen, and each log is
//! credited once. The cursor used to be trusted as it was: after the epoch of
//! 2026-12-09 14:20Z it stood at the old fork's 26,599,826 over a new chain
//! whose head was 26,593,319, every pass found "nothing new", and a deposit at
//! 26,593,261 waited for a height 21 h away with no line in the log.
//!
//! Lighter documents a direct Ethereum deposit as credited "in a few minutes"
//! (no fixed number of blocks or seconds); the gateway credits at its next
//! pass after the deposit's block, every `gateway_poll_interval_ms`.
//!
//! **The history's backfill.** Each credit writes the account's deposit
//! history row (`crate::history`). A deposit credited before the history
//! existed has none: the gateway's first pass after a start reads the
//! already-scanned range's `Deposit` logs again (from the pin to the cursor)
//! and gives each credited one its row, at its block's time, oldest first;
//! one that has its row is skipped, so a restart adds nothing. A deposit made
//! on an earlier chain instance (before a re-fork) has no log here and gets
//! no row.
use crate::error::{Error, Result};
use crate::listing::USDC;
use crate::state::Withdrawal;
use crate::venue::Venue;
use alloy_primitives::{keccak256, Address, B256, U256};
use alloy_rpc_types_eth::{Filter, Log};
use alloy_sol_types::{sol, SolEvent};
use diorama_anvil::Rpc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

sol! {
    /// `IEvents.Deposit` (the route an enum, encoded as `uint8`).
    event Deposit(uint48 toAccountIndex, address toAddress, uint16 assetIndex, uint8 routeType, uint128 baseAmount);
    /// `Storage.assetConfigs` (the public getter of `AssetConfig`).
    function assetConfigs(uint16 assetIndex) external view returns (address tokenAddress, uint8 withdrawalsEnabled, uint56 extensionMultiplier, uint128 tickSize, uint64 depositCapTicks, uint64 minDepositTicks);
    /// `ZkLighter.getPendingBalance`.
    function getPendingBalance(address owner, uint16 assetIndex) external view returns (uint128);
}

/// The first block a scan reads, given the cursor (the last block scanned, 0
/// before any), the chain's head and its fork pin (`None`: not known):
/// `None` when there is nothing new. A cursor of 0 or above the head (another
/// chain instance) starts again at the block after the pin; without a pin,
/// at the head (a scan must never read the source's history). Never at or
/// below the pin.
#[must_use]
pub fn scan_start(cursor: u64, head: u64, pin: Option<u64>) -> Option<u64> {
    let start = match (cursor == 0 || cursor > head, pin) {
        (true, Some(pin)) => pin + 1,
        (true, None) => head,
        (false, _) => cursor + 1,
    };
    let start = pin.map_or(start, |pin| start.max(pin + 1));
    (start <= head).then_some(start)
}

/// `pendingAssetBalances`' storage slot in the `ZkLighter` proxy.
pub const PENDING_BALANCES_SLOT: u64 = 498;
/// `FILLED_GAS_RESERVE_VALUE`.
const GAS_RESERVE: u8 = 0xff;
/// The perps route (`AssetRouteType_Perps`).
const ROUTE_PERPS: u8 = 0;

/// The storage slot of `pendingAssetBalances[asset][account]`.
#[must_use]
pub fn pending_slot(asset: u16, account: u64) -> U256 {
    let inner = keccak256([U256::from(asset).to_be_bytes::<32>(), U256::from(PENDING_BALANCES_SLOT).to_be_bytes::<32>()].concat());
    let outer = keccak256([U256::from(account).to_be_bytes::<32>(), inner.0].concat());
    U256::from_be_bytes(outer.0)
}

/// A pending-balance word: the balance in the low 128 bits, the gas reserve
/// above it.
#[must_use]
pub fn pending_word(balance: u128) -> B256 {
    B256::from((U256::from(GAS_RESERVE) << 128) | U256::from(balance))
}

/// The balance of a pending-balance word.
#[must_use]
pub fn pending_balance(word: B256) -> u128 {
    let value = U256::from_be_bytes(word.0);
    u128::try_from(value & U256::from(u128::MAX)).unwrap_or(0)
}

/// The gateway (see the module docs).
pub struct Gateway {
    rpc: Rpc,
    zklighter: Address,
    venue: Arc<Venue>,
    poll: Duration,
    /// Whether this process has backfilled the deposit history.
    backfilled: AtomicBool,
}

/// A deposit log's id (`{tx}:{log index}`): what a credit is remembered by,
/// once per log. Pure.
fn log_id(log: &Log) -> String {
    format!("{:?}:{}", log.transaction_hash.unwrap_or_default(), log.log_index.unwrap_or_default())
}

impl Gateway {
    pub fn new(rpc: Rpc, zklighter: Address, venue: Arc<Venue>, poll: Duration) -> Self {
        Self {
            rpc,
            zklighter,
            venue,
            poll,
            backfilled: AtomicBool::new(false),
        }
    }

    /// One pass per interval, for ever; a failed pass is logged and retried.
    pub async fn run(self) {
        loop {
            if let Err(e) = self.pass().await {
                tracing::warn!(error = %e, "lighter gateway: pass failed; will retry");
            }
            tokio::time::sleep(self.poll).await;
        }
    }

    /// One pass: the history's backfill (the first pass of a process), the
    /// new deposits, then the withdrawals due. IO: the fork.
    pub async fn pass(&self) -> Result<()> {
        if !self.backfilled.load(Ordering::Relaxed) {
            self.backfill().await?;
            self.backfilled.store(true, Ordering::Relaxed);
        }
        self.deposits().await?;
        for withdrawal in self.venue.due_withdrawals(crate::now_ms()) {
            self.pay(&withdrawal).await?;
        }
        Ok(())
    }

    /// The deposit logs since the last scanned block ([`scan_start`]).
    async fn deposits(&self) -> Result<()> {
        let head = self.rpc.block_number().await?;
        let pin = self.rpc.fork_block().await?;
        let last = self.venue.cursor.get();
        let Some(from) = scan_start(last, head, pin) else {
            return Ok(());
        };
        if last > head {
            tracing::warn!(
                cursor = last, head, pin = ?pin, from,
                "lighter gateway: the cursor is above the chain's head (a re-fork or a rewind): scanning this chain again from its pin; each deposit log is credited once"
            );
        }
        let filter = Filter::new().address(self.zklighter).event_signature(Deposit::SIGNATURE_HASH);
        let logs = self.rpc.logs_range(&filter, from, head).await?;
        let tick = if logs.is_empty() { 1 } else { self.tick_size(USDC).await? };
        for log in &logs {
            self.credit(log, tick)?;
        }
        self.venue.cursor.set(head);
        self.venue.sim.mark_dirty()?;
        Ok(())
    }

    /// The deposit history's rows of deposits credited before it existed (see
    /// the module docs). IO: the fork's logs and, for a log without its
    /// block's time, the block.
    async fn backfill(&self) -> Result<()> {
        let (head, pin) = (self.rpc.block_number().await?, self.rpc.fork_block().await?);
        let (Some(pin), to) = (pin, self.venue.cursor.get().min(head)) else {
            return Ok(());
        };
        if to <= pin {
            return Ok(());
        }
        let filter = Filter::new().address(self.zklighter).event_signature(Deposit::SIGNATURE_HASH);
        let logs = self.rpc.logs_range(&filter, pin + 1, to).await?;
        if logs.is_empty() {
            return Ok(());
        }
        let tick = self.tick_size(USDC).await?;
        let mut found: Vec<(u64, String, u64, u128)> = Vec::new();
        for log in &logs {
            let Ok(event) = Deposit::decode_log_data(log.data()) else {
                continue;
            };
            if u32::from(event.assetIndex) != USDC || event.routeType != ROUTE_PERPS {
                continue;
            }
            let time = self.log_time(log).await?;
            found.push((time, log_id(log), event.toAccountIndex.to(), event.baseAmount.saturating_mul(tick)));
        }
        found.sort();
        let mut given = 0;
        for (time, id, account, amount) in &found {
            if self.venue.backfill_deposit(id, *account, *amount, *time)? {
                given += 1;
            }
        }
        if given > 0 {
            tracing::info!(deposits = given, "lighter gateway: deposits credited before the history existed given their rows");
            self.venue.sim.save()?;
        }
        Ok(())
    }

    /// When `log`'s block was made (ms): the log's own stamp, else its
    /// block's.
    async fn log_time(&self, log: &Log) -> Result<u64> {
        let seconds = match log.block_timestamp {
            Some(seconds) => seconds,
            None => self.rpc.block_by_number(log.block_number.unwrap_or_default(), diorama_anvil::Txs::Hashes).await?.header.timestamp,
        };
        Ok(seconds.saturating_mul(1000))
    }

    /// Credit one deposit log: a line when it is seen, one when it is
    /// credited (or why it is not).
    fn credit(&self, log: &Log, tick: u128) -> Result<()> {
        let tx = log.transaction_hash.unwrap_or_default();
        let (block, log_index) = (log.block_number.unwrap_or_default(), log.log_index.unwrap_or_default());
        let Ok(event) = Deposit::decode_log_data(log.data()) else {
            tracing::warn!(%tx, block, log_index, "lighter gateway: a Deposit log did not decode; not credited");
            return Ok(());
        };
        let index: u64 = event.toAccountIndex.to();
        let (asset, route) = (u32::from(event.assetIndex), event.routeType);
        tracing::info!(
            %tx, block, log_index, account = index, to = %event.toAddress, asset, route, base_amount = %event.baseAmount,
            "lighter gateway: deposit seen"
        );
        if asset != USDC || route != ROUTE_PERPS {
            tracing::warn!(%tx, block, account = index, asset, route, "lighter gateway: deposit of an asset or route not simulated; not credited");
            return Ok(());
        }
        let id = log_id(log);
        let amount = event.baseAmount.saturating_mul(tick);
        if let Some(usdc) = self.venue.deposit(&id, (index, event.toAddress), amount)? {
            tracing::info!(%tx, block, account = index, to = %event.toAddress, %usdc, "lighter gateway: deposit credited");
        } else {
            tracing::debug!(%tx, block, account = index, "lighter gateway: deposit already credited");
        }
        Ok(())
    }

    /// The asset's tick size (`assetConfigs`).
    async fn tick_size(&self, asset: u32) -> Result<u128> {
        let asset = u16::try_from(asset).map_err(|_| diorama_market::Error::Overflow { what: "asset index" })?;
        let config = self.rpc.call_decode(self.zklighter, &assetConfigsCall { assetIndex: asset }).await?;
        Ok(config.tickSize.max(1))
    }

    /// Add one due withdrawal to the owner's pending balance, read it back,
    /// and mark it paid.
    async fn pay(&self, w: &Withdrawal) -> Result<()> {
        let tick = self.tick_size(u32::from(w.asset_index)).await?;
        let base = u128::from(w.amount) / tick;
        let slot = pending_slot(w.asset_index, w.account_index);
        let before = pending_balance(self.rpc.storage_at_latest(self.zklighter, slot).await?);
        let after = before.saturating_add(base);
        self.rpc.anvil_set_storage_at(self.zklighter, slot, pending_word(after)).await?;
        let call = getPendingBalanceCall {
            owner: w.l1_address,
            assetIndex: w.asset_index,
        };
        let read = self.rpc.call_decode(self.zklighter, &call).await?;
        if read != after {
            return Err(Error::Market(diorama_market::Error::Venue {
                reason: format!(
                    "ZkLighter pending balance of {} read {read} after writing {after}: the slot layout or the owner's account index differs",
                    w.l1_address
                ),
            }));
        }
        tracing::info!(account = w.account_index, owner = %w.l1_address, amount = w.amount, "lighter gateway: secure withdrawal claimable on L1");
        self.venue.credited(&w.tx_hash)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The slot is the Solidity mapping's (`keccak(account . keccak(asset .
    /// 498))`), and a word round-trips its balance beside the reserve.
    #[test]
    fn the_pending_balance_slot_and_word_follow_the_contract_layout() {
        let inner = keccak256([U256::from(3).to_be_bytes::<32>(), U256::from(498).to_be_bytes::<32>()].concat());
        let expected = keccak256([U256::from(700).to_be_bytes::<32>(), inner.0].concat());
        assert_eq!(pending_slot(3, 700), U256::from_be_bytes(expected.0));
        let word = pending_word(25_000_000);
        assert_eq!(word.0[15], GAS_RESERVE, "the reserve byte sits just above the balance");
        assert_eq!(pending_balance(word), 25_000_000);
        assert_eq!(Deposit::SIGNATURE, "Deposit(uint48,address,uint16,uint8,uint128)");
    }

    /// Law: a scan never reads the source's history (at or below the pin),
    /// resumes after its cursor, and starts again at the pin when the cursor
    /// is above the head: the epoch of 2026-12-09 (cursor 26,599,826, head
    /// 26,593,319, pin 26,593,062) scans 26,593,063 onward, so the deposit
    /// at 26,593,261 is credited.
    #[test]
    fn a_scan_starts_after_its_cursor_or_again_at_the_pin() {
        let (pin, head) = (Some(26_593_062), 26_593_319);
        assert_eq!(scan_start(26_599_826, head, pin), Some(26_593_063), "another chain instance: from the pin");
        assert_eq!(scan_start(26_593_200, head, pin), Some(26_593_201), "resumes after the cursor");
        assert_eq!(scan_start(head, head, pin), None, "nothing new");
        assert_eq!(scan_start(0, head, pin), Some(26_593_063), "first pass: every deposit on this fork");
        assert_eq!(scan_start(26_000_000, head, pin), Some(26_593_063), "never the source's history");
        assert_eq!(scan_start(0, head, None), Some(head), "no pin known: from the head only");
    }
}
