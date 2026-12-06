//! Pre-liquidation admission: Lighter's docs (Liquidations & LLP) put an
//! account between its initial and maintenance requirements into
//! *pre-liquidation*, where only operations that grow no position and do not
//! lower the account value to maintenance ratio may execute. The rule is
//! venue behaviour, so the adapter names the refusal (`21111`); the math is
//! the engine's, shared by any venue whose [`crate::rules::Rules`] turns it on
//! (Lighter's `Rules.pre_liquidation`).
//!
//! The check judges the order as its execution would: a fill of the order's
//! whole size at its limit price (a market order always carries its worst
//! price in Lighter's wire, so its limit is that bound). A worse fill only
//! lowers the ratio further and is refused by the same comparison, so the
//! limit is the optimistic end of the order — an order admitted here can only
//! improve as it fills.
use super::account::{self, FillFacts};
use super::order::{perp_rates, Order};
use super::Sim;
use crate::id::AccountId;
use crate::market::Market;
use crate::scope::scope_of;
use crate::Result;
use rust_decimal::Decimal;

impl Sim {
    /// Whether `req` would break Lighter's pre-liquidation constraints on the
    /// account. `false` for a healthy account (value at or above its initial
    /// requirement) and for an order the lane refuses on its own terms; `true`
    /// when the account is pre-liquidated and the order would grow a position
    /// or lower the account value to maintenance ratio.
    pub fn pre_liquidation_refusal(
        &self,
        feed: &dyn Market,
        address: impl Into<AccountId>,
        req: &Order,
    ) -> Result<bool> {
        let address: AccountId = address.into();
        if !self.rules.pre_liquidation {
            return Ok(false);
        }
        let Some(account) = self.account(address)? else {
            return Ok(false);
        };
        let dex = scope_of(&req.coin);
        let view = account::view(&account, feed, &self.rules, dex)?;
        let initial = account::initial_requirement(&view)?;
        let value = view.perp_account_value;
        let maintenance = view.cross_maintenance_margin_used;
        // At or above the initial requirement the account is healthy; below
        // the maintenance requirement the waterfall, not this rule, acts.
        if value >= initial || value < maintenance {
            return Ok(false);
        }
        let Some(px) = req.limit_px.or_else(|| feed.mark(&req.coin)) else {
            return Ok(false); // no price to judge the trade at yet
        };
        let meta = feed.registry_for_lookup(&req.coin);
        let setting = self.leverage_setting_for(address, &req.coin, meta.as_ref())?;
        let notional = account::mul(req.size, px, "pre-liquidation notional")?;
        let fee = account::mul(
            notional,
            perp_rates(&self.rules.fees, meta.as_ref(), &req.coin).taker,
            "pre-liquidation fee",
        )?;
        let facts = FillFacts {
            coin: req.coin.clone(),
            side: req.side(),
            size: req.size,
            px,
            leverage: setting.leverage,
            mode: setting.mode,
            reduce: req.reduce(),
            fee,
            builder: None,
        };
        let mut probe = account.clone();
        // A fill the lane already refuses (a reduce-only order that does not
        // reduce) is not this rule's refusal: leave it to the lane.
        if account::apply_fill(&mut probe, &facts, meta.as_ref()).is_err() {
            return Ok(false);
        }
        if grows_a_position(&account, &probe) {
            return Ok(true);
        }
        let next = account::view(&probe, feed, &self.rules, dex)?;
        // `value / maintenance` must not fall: cross-multiplied so the
        // comparison is exact and never divides.
        let before = account::mul(value, next.cross_maintenance_margin_used, "pre-liquidation ratio")?;
        let after = account::mul(next.perp_account_value, maintenance, "pre-liquidation ratio")?;
        Ok(after < before)
    }
}

/// Whether the order left any position larger than it was. Every position but
/// the order's own is untouched; a flip is a growth on the other side.
fn grows_a_position(before: &account::Account, after: &account::Account) -> bool {
    after.positions.iter().any(|(coin, p)| {
        let old = before
            .positions
            .get(coin)
            .map_or(Decimal::ZERO, |o| o.szi);
        p.szi.abs() > old.abs()
    })
}
