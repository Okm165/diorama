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
//! replays no transactions: the deposits it logs are the mirror's own.
use crate::error::{Error, Result};
use crate::listing::USDC;
use crate::state::Withdrawal;
use crate::venue::Venue;
use alloy_primitives::{keccak256, Address, B256, U256};
use alloy_rpc_types_eth::{Filter, Log};
use alloy_sol_types::{sol, SolEvent};
use diorama_anvil::Rpc;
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
}

impl Gateway {
    pub fn new(rpc: Rpc, zklighter: Address, venue: Arc<Venue>, poll: Duration) -> Self {
        Self {
            rpc,
            zklighter,
            venue,
            poll,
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

    /// One pass: the new deposits, then the withdrawals due.
    pub async fn pass(&self) -> Result<()> {
        self.deposits().await?;
        for withdrawal in self.venue.due_withdrawals(crate::now_ms()) {
            self.pay(&withdrawal).await?;
        }
        Ok(())
    }

    /// The deposit logs since the last scanned block (the first pass starts
    /// at the head: a deposit made before the venue first ran is not
    /// credited).
    async fn deposits(&self) -> Result<()> {
        let head = self.rpc.block_number().await?;
        let last = self.venue.cursor.get();
        if last == 0 {
            self.venue.cursor.set(head);
            self.venue.sim.mark_dirty()?;
            return Ok(());
        }
        if head <= last {
            return Ok(());
        }
        let filter = Filter::new().address(self.zklighter).event_signature(Deposit::SIGNATURE_HASH);
        let logs = self.rpc.logs_range(&filter, last + 1, head).await?;
        let tick = if logs.is_empty() { 1 } else { self.tick_size(USDC).await? };
        for log in &logs {
            self.credit(log, tick)?;
        }
        self.venue.cursor.set(head);
        self.venue.sim.mark_dirty()?;
        Ok(())
    }

    /// Credit one deposit log.
    fn credit(&self, log: &Log, tick: u128) -> Result<()> {
        let Ok(event) = Deposit::decode_log_data(log.data()) else {
            tracing::warn!(tx = ?log.transaction_hash, "lighter gateway: a Deposit log did not decode");
            return Ok(());
        };
        let asset = u32::from(event.assetIndex);
        if asset != USDC || event.routeType != ROUTE_PERPS {
            tracing::warn!(asset, route = event.routeType, to = %event.toAddress, "lighter gateway: deposit of an asset or route not simulated; not credited");
            return Ok(());
        }
        let id = format!("{:?}:{}", log.transaction_hash.unwrap_or_default(), log.log_index.unwrap_or_default());
        let index: u64 = event.toAccountIndex.to();
        let amount = event.baseAmount.saturating_mul(tick);
        if let Some(usdc) = self.venue.deposit(&id, (index, event.toAddress), amount)? {
            tracing::info!(account = index, to = %event.toAddress, %usdc, "lighter gateway: deposit credited");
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
}
