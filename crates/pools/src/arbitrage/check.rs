//! A move checked before it is made. For the prices a scenario is about to
//! set (each a venue market's new reference), every kept pool is judged at
//! the target it would then be held to: inside its fee band there, held by a
//! scenario, or moved - and a move is quoted whole, in one piece, and held
//! against the declared stock. A pool its depth or its stock cannot take to
//! its target refuses the move, so the scenario verb refuses it whole before
//! any plane moves (`POST /control/arbitrage/check`).
use super::{math, report, target_with, Arbitrageur, Arbitrageurs, Pool};
use crate::error::Result;
use diorama_config::VenueMarket;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One venue market's price, as the scenario is about to set it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewPrice {
    pub venue: String,
    pub market: String,
    pub price: Decimal,
}

/// What a pool would do at the new prices.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct Verdict {
    pub chain: String,
    pub asset: String,
    pub pool: alloy_primitives::Address,
    /// `inside` (no trade needed), `moves` (quoted whole within the stock),
    /// `held` (a scenario holds it), `silent` (no reference), or `refused`.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<Decimal>,
    /// The input the whole move consumes, and what funds it (the held balance
    /// or the declared stock, the larger).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub needed: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stock: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Every chain's verdicts, and whether the move can be made whole.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Checked {
    pub ok: bool,
    pub pools: Vec<Verdict>,
}

impl Arbitrageurs {
    /// The move checked on every chain.
    pub(crate) async fn check(&self, prices: &[NewPrice], now_ms: u64) -> Checked {
        let overrides: BTreeMap<VenueMarket, Decimal> = prices
            .iter()
            .map(|p| (VenueMarket { venue: p.venue.clone(), market: p.market.clone() }, p.price))
            .collect();
        let mut pools = Vec::new();
        for lane in &self.lanes {
            pools.extend(lane.check(&overrides, now_ms).await);
        }
        Checked {
            ok: pools.iter().all(|v| v.state != "refused"),
            pools,
        }
    }
}

impl Arbitrageur {
    /// This chain's kept pools at the new prices.
    async fn check(&self, overrides: &BTreeMap<VenueMarket, Decimal>, now_ms: u64) -> Vec<Verdict> {
        self.read_prices().await;
        let resolved = match self.resolved().await {
            Ok(resolved) => resolved,
            Err(e) => {
                return vec![self.verdict_of_chain(&e.to_string())];
            }
        };
        let mut verdicts = Vec::new();
        for pool in resolved.pools.iter().filter(|pool| pool.row.arbitrage) {
            let verdict = match self.judge(pool, overrides, now_ms).await {
                Ok(verdict) => verdict,
                Err(e) => self.verdict(pool, "refused", None).with_reason(e.to_string()),
            };
            verdicts.push(verdict);
        }
        verdicts
    }

    async fn judge(&self, pool: &Pool, overrides: &BTreeMap<VenueMarket, Decimal>, now_ms: u64) -> Result<Verdict> {
        if self.held(&pool.row, now_ms).is_some() {
            return Ok(self.verdict(pool, "held", None));
        }
        let reference = |market: &VenueMarket| overrides.get(market).copied().or_else(|| self.prices.reference(market));
        let Some(target) = target_with(pool, reference) else {
            return Ok(self.verdict(pool, "silent", None));
        };
        let now = self.chain.sqrt_price(pool.row.pool).await?;
        let price = pool.price_at(now)?;
        if !math::gap(price, target).is_some_and(|gap| math::outside_band(gap, pool.fee_pips)) {
            return Ok(self.verdict(pool, "inside", Some(target)));
        }
        let goal = pool.limit_for(target)?;
        let (leg, token_in) = pool.leg(now, goal);
        let reach = self.chain.input_to_reach(leg, goal).await?;
        // A swap is funded from what the account holds, refilled to the
        // declared stock when that is short (`fund`): the larger of the two.
        let declared = self.resolved().await?.stock.get(&token_in.address).copied().unwrap_or_default();
        let stock = declared.max(self.chain.balance(token_in.address).await?);
        let mut verdict = self.verdict(pool, "moves", Some(target));
        verdict.needed = Some(report::whole(reach.amount_in, token_in.decimals));
        verdict.stock = Some(report::whole(stock, token_in.decimals));
        if reach.sqrt_after != goal {
            verdict.state = "refused";
            verdict.reason = Some(format!("the pool's depth ends at {} before {target}", pool.shown(reach.sqrt_after)));
        } else if reach.amount_in > stock {
            verdict.state = "refused";
            verdict.reason = Some(format!("the move needs more of {} than the account holds or the declared stock gives", token_in.address));
        }
        Ok(verdict)
    }

    fn verdict(&self, pool: &Pool, state: &'static str, target: Option<Decimal>) -> Verdict {
        Verdict {
            chain: self.chain_id.clone(),
            asset: pool.row.asset.clone(),
            pool: pool.row.pool,
            state,
            target,
            needed: None,
            stock: None,
            reason: None,
        }
    }

    /// A chain whose pools cannot be read refuses the move (nothing can say
    /// they would follow it).
    fn verdict_of_chain(&self, reason: &str) -> Verdict {
        Verdict {
            chain: self.chain_id.clone(),
            asset: String::new(),
            pool: alloy_primitives::Address::ZERO,
            state: "refused",
            target: None,
            needed: None,
            stock: None,
            reason: Some(format!("the chain's pools are unreadable: {reason}")),
        }
    }
}

impl Verdict {
    fn with_reason(mut self, reason: String) -> Self {
        self.reason = Some(reason);
        self
    }
}
