//! The guarded backstop ([`crate::rules::VaultGuard::InitialMargin`]): the
//! vault takes the leg's positions one at a time in ascending order of
//! unrealized pnl, each only if its account value stays at or above its
//! initial margin after it (Lighter's docs, Liquidations & LLP, full
//! liquidation: "For each position, the LLP takes it over only if doing so
//! would keep the LLP's total account value above the Initial Margin
//! Requirement"). A taken position changes hands at the mark: the account
//! closes it there (its pnl realized), the vault opens it there. Once every
//! position of the leg is taken the leg's equity follows, so the account
//! ends at zero and the vault carries what was left, a loss included. A
//! refused position stays for the next rung (the docs': ADL).
use super::account::{self, FillFacts};
use super::ledger::{FillLiquidation, Forced, LiquidationMethod};
use super::waterfall::{Leg, Pass};
use super::Sim;
use crate::id::AccountId;
use crate::mode::MarginMode;
use crate::rules::LegFigures;
use crate::Result;
use rust_decimal::Decimal;

impl Sim {
    /// The guarded takeover of `leg` by `vault` (see the module docs): the
    /// coins taken.
    pub(super) fn guarded_take(
        &self,
        pass: &Pass<'_>,
        leg: Leg<'_>,
        vault: AccountId,
        figures: LegFigures,
    ) -> Result<Vec<String>> {
        let owned = by_ascending_pnl(pass, leg)?;
        let mut taken = Vec::new();
        for (coin, mark) in &owned {
            let Some(p) = pass.account.positions.get(coin) else {
                continue;
            };
            let (own, theirs) = takeover_fills(coin, p, *mark);
            if !self.vault_keeps_initial(pass, vault, &theirs)? {
                tracing::warn!(account = %pass.address, vault = %vault, coin = %coin, "backstop refused: the vault would fall below its initial margin");
                continue;
            }
            let meta = pass.feed.registry_for_lookup(coin);
            let tag = FillLiquidation::new(pass.address, *mark, LiquidationMethod::Backstop);
            self.close_pair(pass.feed, (pass.address, vault), (&own, &theirs), (meta.as_ref(), Forced::Liquidation(tag)))?;
            taken.push(coin.clone());
        }
        if !taken.is_empty() && taken.len() == owned.len() {
            self.move_leg_equity(pass, vault, figures.equity)?;
        }
        Ok(taken)
    }

    /// Whether the vault, having taken `fill`, keeps its account value at or
    /// above its initial margin (the margin its positions use).
    fn vault_keeps_initial(&self, pass: &Pass<'_>, vault: AccountId, fill: &FillFacts) -> Result<bool> {
        let mut trial = self.account(vault)?.unwrap_or_default();
        let meta = pass.feed.registry_for_lookup(&fill.coin);
        account::apply_fill(&mut trial, fill, meta.as_ref())?;
        let view = account::view(&trial, pass.feed, self.rules(), pass.dex)?;
        Ok(view.margin_summary.account_value >= view.margin_summary.total_margin_used)
    }

    /// The leg's equity moves from the account to the vault (a negative one
    /// is the vault's loss).
    fn move_leg_equity(&self, pass: &Pass<'_>, vault: AccountId, equity: Decimal) -> Result<()> {
        self.with_account(pass.address, |a| a.credit_perp(pass.dex, -equity, "backstop equity"))?;
        self.with_account(vault, |a| a.credit_perp(pass.dex, equity, "backstop equity"))?;
        Ok(())
    }
}

/// The leg's positions with their marks, in ascending order of unrealized
/// pnl at the mark.
fn by_ascending_pnl(pass: &Pass<'_>, leg: Leg<'_>) -> Result<Vec<(String, Decimal)>> {
    let mut owned = Vec::new();
    for (coin, p) in &pass.account.positions {
        if !pass.owns(leg, coin, p) {
            continue;
        }
        let Some(facts) = pass.view.facts.get(coin) else {
            continue;
        };
        owned.push((coin.clone(), facts.mark, p.unrealized_pnl(facts.mark)?));
    }
    owned.sort_by_key(|entry| entry.2);
    Ok(owned.into_iter().map(|(coin, mark, _)| (coin, mark)).collect())
}

/// One takeover at the mark: the account's closing fill and the vault's
/// opening one (the same side as the account held, at the account's
/// leverage, cross).
fn takeover_fills(coin: &str, p: &account::Position, mark: Decimal) -> (FillFacts, FillFacts) {
    let held = p.direction().entry_side();
    let amount = p.szi.abs();
    let own = FillFacts::close(coin, held.flip(), amount, mark, p.leverage_value);
    let theirs = FillFacts {
        reduce: super::order::Reduce::Any,
        mode: MarginMode::Cross,
        ..FillFacts::close(coin, held, amount, mark, p.leverage_value)
    };
    (own, theirs)
}
