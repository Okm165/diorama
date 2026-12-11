//! The joint step: several pools of one chain moved to their prices by ONE
//! transaction, so one block shows them all moved.
//!
//! Why: a scenario step that moves several assets at once (a path's joint
//! step) swapped its pools one by one, and every swap waits for its own
//! block (the sender has one write in flight, [`diorama_anvil::Rpc::write_confirmed`]).
//! Measured 2026-12-10 23:03-23:43Z on the Ethereum fork (12 s blocks): two
//! pools took 13.8 s and 17.8 s a step on average, so 72 steps planned over
//! 936 s took 41.9 s each, and a reader saw one asset's pool a block ahead of
//! the other's. One trader moving two pools at once bundles them; this is
//! that bundle: the router's `multicall` of each pool's `exactInputSingle`.
//!
//! A pool the bundle leaves short of its price (its quote refused, the
//! bundle reverted, a move wider than one swap's `max_step_bps`) is settled
//! alone afterwards, as the single step does, a block more; nothing is
//! hidden: the move reports the swaps it took.
use super::{settled, Arbitrageur, Cause, Leg, Move, Pool, Token};
use crate::error::Result;
use alloy_primitives::{Address, U256};
use rust_decimal::Decimal;
use std::collections::HashMap;

/// One swap of a bundle: along `leg`, up to `amount_in`, stopping at the
/// price limit `limit` (a sqrtPriceX96 word).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Swap {
    pub leg: Leg,
    pub amount_in: U256,
    pub limit: U256,
}

/// One pool of a joint step, planned: where it was, where it goes, and the
/// swap the bundle carries for it (`None`: already there, or left to be
/// settled alone).
struct Planned<'a> {
    pool: &'a Pool,
    target: Decimal,
    before: U256,
    goal: U256,
    token_in: Token,
    swap: Option<Swap>,
    /// The exact input the quoter gave for the swap's limit: what a swap
    /// that ends at the limit spent.
    quoted: U256,
}

impl Arbitrageur {
    /// The path verb's joint step: every `(pool, price)` of `moves` (all on
    /// this lane's chain) to its price, their swaps in one transaction.
    /// Unconditional, as [`Arbitrageur::step`]: the caller is a scenario.
    /// Each pool's move is recorded as a scenario's. IO: reads and one write
    /// on the chain (more for a pool settled alone), the faucet when short.
    pub(crate) async fn step_together(&self, moves: &[(String, Decimal)]) -> Result<Vec<Move>> {
        let resolved = self.resolved().await?;
        let mut pools = Vec::with_capacity(moves.len());
        for (selector, target) in moves {
            pools.push((resolved.find(selector)?, *target));
        }
        let planned = {
            let _turn = self.turn.lock().await;
            let planned = self.plan_together(&pools).await?;
            let swaps: Vec<Swap> = planned.iter().filter_map(|plan| plan.swap).collect();
            if !swaps.is_empty() {
                if let Err(e) = self.chain.swap_together(swaps).await {
                    tracing::warn!(chain = %self.chain_id, error = %e, "arbitrageur: the joint step's bundle failed; each pool is settled alone");
                }
            }
            planned
        };
        let mut answered = Vec::with_capacity(planned.len());
        for plan in planned {
            let one = self.finish_together(plan).await?;
            self.unsay(one.pool);
            self.record(one.clone(), Cause::Scenario);
            answered.push(one);
        }
        Ok(answered)
    }

    /// Each pool's swap, sized by the quoter from where it reads now and
    /// funded with what the bundle's earlier legs of the same token need
    /// too. A quote refused or short of the limit plans no swap: the pool is
    /// settled alone after the bundle. IO: chain reads, the faucet.
    async fn plan_together<'a>(&self, pools: &[(&'a Pool, Decimal)]) -> Result<Vec<Planned<'a>>> {
        let mut needs: HashMap<Address, U256> = HashMap::new();
        let mut planned = Vec::with_capacity(pools.len());
        for &(pool, target) in pools {
            let goal = pool.limit_for(target)?;
            let before = self.chain.sqrt_price(pool.row.pool).await?;
            let (_, token_in) = pool.leg(before, goal);
            let mut plan = Planned { pool, target, before, goal, token_in, swap: None, quoted: U256::ZERO };
            if before != goal {
                let limit = pool.step_limit(before, goal, self.stepping.max_step_bps)?;
                let (leg, _) = pool.leg(before, limit);
                if let Ok(reach) = self.chain.input_to_reach(leg, limit).await {
                    if reach.sqrt_after == limit {
                        let need = needs.entry(token_in.address).or_default();
                        *need = need.saturating_add(reach.amount_in);
                        // Each leg is capped by what the account holds; the
                        // router pulls only what each swap spends.
                        let offered = self.fund(pool, token_in, target, *need).await?;
                        plan.swap = Some(Swap { leg, amount_in: offered, limit });
                        plan.quoted = reach.amount_in;
                    }
                }
            }
            planned.push(plan);
        }
        Ok(planned)
    }

    /// One pool after the bundle, read back: at its price, one swap's move;
    /// otherwise settled alone ([`Arbitrageur::settle`], which also answers a
    /// pool that was already there). IO: chain reads, and writes for a pool
    /// settled alone.
    async fn finish_together(&self, plan: Planned<'_>) -> Result<Move> {
        let now = self.chain.sqrt_price(plan.pool.row.pool).await?;
        if plan.swap.is_some() && super::math::reached(plan.before, plan.goal, now) {
            return settled(plan.pool, plan.target, (plan.before, plan.goal, now), (plan.token_in, plan.quoted, 1), None);
        }
        if plan.swap.is_some() {
            tracing::warn!(chain = %self.chain_id, pool = %plan.pool.row.pool, "arbitrageur: the joint step's bundle left the pool short; settling it alone");
        }
        self.settle(plan.pool, plan.target).await
    }
}
