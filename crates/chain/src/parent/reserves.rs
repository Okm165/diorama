//! The fork's own share of a lender reserve, against the rate it would move.
//!
//! A declared total follows the source plus the fork's own net change
//! (`diorama_devnet::ownership`), but the reserve's rate is the source's until the
//! fork writes it: the fork's own borrowing does not move it. That is a stated
//! difference while the fork's share is small. This check measures when it
//! is not, each applied block: the variable rate the reserve's own strategy
//! gives at the fork's utilization (the source's totals plus ours) against the
//! rate at the source's alone. A gap above [`TOLERATED_BP`] a year is a warn line
//! when it starts, an info line when it ends; it refuses nothing.
//!
//! Read from the chain (Aave v3's layout, `[[engine.ownership.lenders]]`):
//! the reserve's data at `keccak(asset . reserves_slot)`, its aToken at +4,
//! its variable debt token at +6, its strategy at +7; the tokens'
//! `totalSupply` and `scaledTotalSupply`; the strategy's
//! `getInterestRateDataBps(asset)`. On 2026-12-09 USDC's strategy read
//! optimal 90 %, base 1 %, slopes 3.7 % and 10 %: 1 bp a year is 0.24 % of
//! the reserve below the kink and 0.01 % above it.
use crate::parent::ctx::Ctx;
use crate::parent::error::Result;
use alloy_primitives::{Address, B256, U256};
use alloy_sol_types::sol;
use diorama_config::LenderSpec;
use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};

sol! {
    function totalSupply() external view returns (uint256);
    function scaledTotalSupply() external view returns (uint256);
    function getInterestRateDataBps(address reserve) external view returns (uint16 optimalUsageRatio, uint32 baseVariableBorrowRate, uint32 variableRateSlope1, uint32 variableRateSlope2);
}

/// The rate gap the fork's own positions may put on a reserve before it is a
/// warning, in basis points a year.
pub const TOLERATED_BP: f64 = 1.0;

/// A reserve's variable-rate strategy, as fractions.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Strategy {
    pub optimal: f64,
    pub base: f64,
    pub slope1: f64,
    pub slope2: f64,
}

impl Strategy {
    /// From `getInterestRateDataBps` (basis points).
    #[must_use]
    pub fn from_bps(optimal: u16, base: u32, slope1: u32, slope2: u32) -> Self {
        let f = |bps: f64| bps / 10_000.0;
        Self {
            optimal: f(f64::from(optimal)),
            base: f(f64::from(base)),
            slope1: f(f64::from(slope1)),
            slope2: f(f64::from(slope2)),
        }
    }

    /// The variable borrow rate at utilization `u`.
    #[must_use]
    pub fn rate(&self, u: f64) -> f64 {
        if u <= self.optimal {
            self.base + self.slope1 * u / self.optimal.max(f64::EPSILON)
        } else {
            self.base + self.slope1 + self.slope2 * (u - self.optimal) / (1.0 - self.optimal).max(f64::EPSILON)
        }
    }
}

/// The rate gap, in basis points a year, between the fork's utilization
/// (`debt / supply`, ours included) and the source's (ours taken out).
#[must_use]
pub fn rate_gap_bp(strategy: &Strategy, (debt, supply): (f64, f64), (our_debt, our_supply): (f64, f64)) -> f64 {
    let utilization = |d: f64, s: f64| if s > 0.0 { (d / s).clamp(0.0, 1.0) } else { 0.0 };
    let fork = strategy.rate(utilization(debt, supply));
    let source = strategy.rate(utilization(debt - our_debt, supply - our_supply));
    (fork - source).abs() * 10_000.0
}

/// The declared reserves and which of them are past the tolerated gap.
#[derive(Debug, Default)]
pub struct Lenders {
    specs: Vec<LenderSpec>,
    past: Mutex<BTreeSet<String>>,
}

impl Lenders {
    #[must_use]
    pub fn new(specs: Vec<LenderSpec>) -> Self {
        Self { specs, past: Mutex::default() }
    }
}

/// Check every declared reserve (each applied block); a read that fails is a
/// debug line, the next block reads again.
pub(crate) async fn check(ctx: &Ctx) {
    for spec in &ctx.lenders.specs {
        match gap(ctx, spec).await {
            Ok((gap, utilization)) => judge(ctx, spec, gap, utilization),
            Err(e) => tracing::debug!(reserve = %spec.name, error = %e, "lender reserve not read; the next block reads it"),
        }
    }
}

/// Log the gap's condition: a warn when it passes the tolerance, an info when
/// it comes back under, the numbers at debug every block.
fn judge(ctx: &Ctx, spec: &LenderSpec, gap: f64, utilization: f64) {
    tracing::debug!(reserve = %spec.name, utilization, gap_bp = gap, "lender reserve: the fork's own positions against its rate");
    let mut past = ctx.lenders.past.lock().unwrap_or_else(PoisonError::into_inner);
    let was = past.contains(&spec.name);
    if gap > TOLERATED_BP && !was {
        past.insert(spec.name.clone());
        tracing::warn!(reserve = %spec.name, utilization, gap_bp = gap, "lender reserve: the fork's own positions move its rate more than 1 bp a year; the fork's rate is the source's");
    } else if gap <= TOLERATED_BP && was {
        past.remove(&spec.name);
        tracing::info!(reserve = %spec.name, gap_bp = gap, "lender reserve: the fork's own positions are back under 1 bp a year of its rate");
    }
}

/// The reserve's rate gap and its utilization on the fork.
async fn gap(ctx: &Ctx, spec: &LenderSpec) -> Result<(f64, f64)> {
    let rpc = &ctx.target_rpc;
    let base = diorama_devnet::ownership::mapping_key(spec.asset, spec.reserves_slot);
    let at = |offset: u64| rpc.storage_at_latest(spec.pool, base + U256::from(offset));
    let (a_token, debt_token, strategy) = (address(at(4).await?), address(at(6).await?), address(at(7).await?));
    let debt = number(rpc.call_decode(debt_token, &totalSupplyCall {}).await?);
    let scaled_debt = number(rpc.call_decode(debt_token, &scaledTotalSupplyCall {}).await?);
    let supply = number(rpc.call_decode(a_token, &totalSupplyCall {}).await?);
    let scaled_supply = number(rpc.call_decode(a_token, &scaledTotalSupplyCall {}).await?);
    let rates = rpc.call_decode(strategy, &getInterestRateDataBpsCall { reserve: spec.asset }).await?;
    let strategy = Strategy::from_bps(rates.optimalUsageRatio, rates.baseVariableBorrowRate, rates.variableRateSlope1, rates.variableRateSlope2);
    let (net_debt, net_supply) = {
        let shadow = ctx.plane.shadow.lock()?;
        (shadow.net_on(debt_token).unwrap_or(0), shadow.net_on(a_token).unwrap_or(0))
    };
    // The net changes are scaled units: the token's own ratio unscales them.
    let ours = |net: i128, total: f64, scaled: f64| if scaled > 0.0 { net as f64 * total / scaled } else { 0.0 };
    let (our_debt, our_supply) = (ours(net_debt, debt, scaled_debt), ours(net_supply, supply, scaled_supply));
    let utilization = if supply > 0.0 { debt / supply } else { 0.0 };
    Ok((rate_gap_bp(&strategy, (debt, supply), (our_debt, our_supply)), utilization))
}

fn address(word: B256) -> Address {
    Address::from_word(word)
}

fn number(value: U256) -> f64 {
    f64::from(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// USDC's strategy as read 2026-12-09 (optimal 90 %, base 1 %, slopes
    /// 3.7 % and 10 %).
    fn usdc() -> Strategy {
        Strategy::from_bps(9_000, 100, 370, 1_000)
    }

    /// Law: the gap is the strategy's own: below the kink 1 bp a year comes
    /// at 0.24 % of the reserve's supply borrowed by the fork, above it at
    /// 0.01 %; a mirror borrow of 10,000 USDC against 3,022.7M supplied at
    /// 82.5 % utilization is 0.0014 bp, far under the tolerance.
    #[test]
    fn the_gap_is_the_strategys_rate_at_two_utilizations() {
        let s = usdc();
        let supply = 3_022_700_000.0;
        let below = 0.825 * supply;
        assert!(rate_gap_bp(&s, (below, supply), (0.0, 0.0)).abs() < 1e-12);
        let small = rate_gap_bp(&s, (below, supply), (10_000.0, 0.0));
        assert!((small - 0.00135).abs() < 0.0002, "{small}");
        let at_threshold = rate_gap_bp(&s, (below, supply), (0.0024 * supply, 0.0));
        assert!((at_threshold - 0.987).abs() < 0.02, "{at_threshold}");
        let above = 0.95 * supply;
        let past_kink = rate_gap_bp(&s, (above, supply), (0.0001 * supply, 0.0));
        assert!((past_kink - 1.0).abs() < 0.01, "{past_kink}");
    }
}
