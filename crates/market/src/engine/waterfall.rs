//! The liquidation waterfall: a leg below its maintenance requirement walks
//! the venue's ladder ([`crate::rules::Ladder`]). Each crossed rung acts in
//! order — cancel the leg's orders, close through the book (at the market or
//! at the zero price, whole or in slices), hand the leg to the backstop
//! vault, or ADL — and the first rung that closes something ends the walk; an
//! idle rung escalates or defers the leg. Hyperliquid's ladder
//! (`crate::hyperliquid`): market orders to the book first (20 % per attempt
//! above $100k, the full size during the 30 s cooldown that follows a
//! partial); what the book cannot act on escalates — a negative account value
//! to ADL (the opposite side, ranked by `(mark/entry)·(notional/account_value)`
//! at the previous mark, closed against the underwater account), a
//! non-negative one below ⅔ of the requirement to the vault. The two scopes
//! (`Leg`) are the docs' independence rule: isolated liquidations touch only
//! their own position and margin, cross ones only the cross side. The thin
//! venue's boundary: the ADL's opposite side is the sim's accounts, not the
//! real venue's whole book — an empty ranking leaves the position for the
//! next tick (named in the log).
use crate::mode::MarginMode;
use crate::id::AccountId;
use crate::instrument::Registry;
use super::account::{self, FillFacts, Liquidation};
use super::ledger::{self, FillEffect, FillLiquidation, FillRecord, Forced, LiquidationMethod, Liquidity};
use super::order::{CancelSpeed, LiquidationClose};
use crate::rules::{Action, Adl, AdlPrice, AdlRank, Backstop, BookClose, ClosePrice, Idle, LegFigures, Partial, Sequence, VaultGuard};
use super::{Account, Sim};
use crate::Result;
use crate::scope::scope_of;
use crate::market::Market;
use rust_decimal::Decimal;
use std::sync::atomic::Ordering;

/// Whether any of the account's positions held for the leg: the cross-margin
/// rule needs "nothing to take" (the margin moves) apart from "taken and
/// refused" (nothing moves at all).
#[derive(PartialEq, Eq)]
enum Held {
    Any,
    None,
}

/// One coin's ADL outcome: only an acted-on coin is a close (the report feeds
/// the control response, the metrics and the facts).
#[derive(PartialEq, Eq)]
enum AdlOutcome {
    Acted,
    Idle,
}

impl Sim {
    /// The venue's liquidation waterfall (docs): an account below its
    /// maintenance requirement is first attempted through the book (20 % per
    /// attempt above $100k, the full size during the 30 s cooldown that
    /// follows a partial); what the book cannot act on escalates — below ⅔ of
    /// the maintenance requirement the backstop (the liquidator vault) takes
    /// the positions and margin over (the maintenance is not returned), and a
    /// negative account value goes to ADL — the opposite side, ranked by
    /// `(mark/entry)·(notional/account_value)` at the previous mark, is
    /// closed against the underwater account.
    pub fn check_all(&self, feed: &dyn Market, now_ms: u64) -> Result<Vec<Liquidation>> {
        // The maintenance is tiered from the live meta; with none (the feed
        // still warming) the requirement reads zero and no liquidation fires —
        // the pass fails open, never liquidating on an unknown requirement.
        self.settle_unified_accounts(feed)?;
        let accounts = self.account_snapshot()?;
        let mut out = Vec::new();
        for (address, account) in accounts {
            if let Some(record) = self.check_account(feed, address, &account, now_ms)? {
                out.push(record);
            }
        }
        Ok(out)
    }

    /// Every unified account at its one balance before the pass reads it
    /// ([`account::Account::settle_unified`]). The trade lane settles as it
    /// goes; this is the pass for what did not come through it — a state file
    /// written before the rule (a flat account still carrying a realized loss
    /// in its ledger), a deal or a send into a unified account's perp wallet.
    /// A control-owned account is a scenario input and keeps the shape its
    /// patch gave it, as in [`Self::check_account`].
    fn settle_unified_accounts(&self, feed: &dyn Market) -> Result<()> {
        let moved = self.with_state(|st| {
            let mut moved = false;
            for account in st.accounts.values_mut() {
                if !account.scripted {
                    moved |= account.settle(feed)?;
                }
            }
            Ok(moved)
        })?;
        if moved {
            self.touch();
        }
        Ok(())
    }

    /// The accounts snapshot (the decision loop mutates state, so it iterates
    /// a copy).
    fn account_snapshot(&self) -> Result<Vec<(AccountId, Account)>> {
        self.with_state(|st| {
            Ok(st
                .accounts
                .iter()
                .map(|(a, acc)| (*a, acc.clone()))
                .collect())
        })
    }

    /// One account's pass through the waterfall: the snapshot being checked,
    /// the wall clock and the feed — what every step of the walk needs.
    ///
    /// One account's waterfall: the cross side and every isolated position
    /// are checked *independently* (docs: "Liquidations in that asset do not
    /// affect other isolated positions or cross positions. Similarly, cross
    /// liquidations or other isolated liquidations do not affect the original
    /// isolated position"; "the only inputs to the computation are the
    /// isolated margin and the notional value of the isolated position").
    /// Each leg that needs rescuing runs the same step — ADL, the vault, the
    /// book — over its own positions and margin. One record per pass, the
    /// acted-on coins aggregated.
    fn check_account(
        &self,
        feed: &dyn Market,
        address: AccountId,
        account: &Account,
        now_ms: u64,
    ) -> Result<Option<Liquidation>> {
        // A control-plane account patch is a scenario input, not a market
        // state. The waterfall must not turn a scripted balance into a venue
        // liquidation: the measured 2026-10-31 10:53 patch on `0x6807…` drove
        // the account below maintenance and the backstop took a position that
        // the operator then enforced. The fixture is the provenance; skip the
        // whole account until the scenario clears it.
        if account.scripted {
            tracing::debug!(
                account = %address,
                "waterfall: control-owned account skipped — a scenario patch is not a market state"
            );
            return Ok(None);
        }
        // One clearinghouse per dex: each dex of the account is walked on its
        // own (its own cross leg with its own equity and its own isolated
        // legs); a liquidation on one dex never touches another.
        let mut closed = Vec::new();
        let mut equity = Decimal::ZERO;
        for dex in account.position_dexs() {
            // A builder dex whose view cannot be priced (a coin the feed has
            // no mark for yet) skips only itself, so it can never stall the
            // default dex's or another account's liquidation. The default dex
            // keeps the pass's fail-loud contract.
            let outcome = self.check_dex(feed, (address, &dex), account, now_ms);
            let (dex_closed, dex_equity) = match outcome {
                Ok(done) => done,
                Err(e) if !dex.is_empty() => {
                    tracing::warn!(account = %address, dex = %dex, error = %e, "waterfall: dex skipped (not priced yet)");
                    continue;
                }
                Err(e) => return Err(e),
            };
            if !dex_closed.is_empty() {
                equity = account::add(equity, dex_equity, "liquidation equity")?;
            }
            closed.extend(dex_closed);
        }
        if closed.is_empty() {
            return Ok(None);
        }
        self.liquidated(closed, equity)
    }

    /// One (account, dex) clearinghouse's waterfall: its cross leg and every
    /// isolated leg of its positions. Returns the coins closed and the dex's
    /// equity (the unified fold) at the check.
    fn check_dex(
        &self,
        feed: &dyn Market,
        target: (AccountId, &str),
        account: &Account,
        now_ms: u64,
    ) -> Result<(Vec<String>, Decimal)> {
        let (address, dex) = target;
        // A rescue that found no executable action backs off for one partial
        // cooldown. Without it the thin venue retries the same refused close
        // every tick (measured at 1 Hz for 63 minutes) and floods the log.
        let key = super::ScopeKey::new(address, dex);
        let retry_after =
            self.with_state(|state| Ok(state.waterfall_retry_after.get(&key).copied()))?;
        if retry_after.is_some_and(|until| now_ms < until) {
            return Ok((Vec::new(), Decimal::ZERO));
        }
        let v = account::view(account, feed, &self.rules, dex)?;
        let pass = Pass {
            feed,
            address,
            dex,
            account,
            now_ms,
            view: &v,
        };
        let mut closed = self.check_cross_leg(&pass, &v)?;
        closed.extend(self.check_isolated_legs(&pass, &v, account)?);
        let equity = account::unified_equity(account, feed, &self.rules, dex, &v)?;
        Ok((closed, equity))
    }

    /// The cross leg: the venue's own cross figure (the total minus the
    /// isolated margins — the served identity, measured live) against the
    /// cross maintenance. A unified account's cross leg is judged on its
    /// token's pool ([`account::unified_pool`]): the pool's equity, its
    /// summed maintenance and close-out, so every rung reads the pool's
    /// ratio; the rescue still acts on this dex's own cross positions.
    fn check_cross_leg(&self, pass: &Pass<'_>, v: &account::AccountView) -> Result<Vec<String>> {
        let figures = match account::unified_pool(pass.account, pass.feed, &self.rules, pass.dex)? {
            // A pool dex with no cross position has no cross leg to rescue:
            // the pool's breach is its other dexes' to act on (a rescue that
            // closed nothing here would defer this dex's isolated legs too).
            Some(_) if !has_cross_position(pass) => return Ok(Vec::new()),
            Some(pool) => LegFigures {
                equity: pool.equity,
                maintenance: pool.maintenance,
                close_out: pool.close_out,
            },
            None => LegFigures {
                equity: v.perp_cross_value,
                maintenance: v.cross_maintenance_margin_used,
                close_out: cross_close_out(pass, v)?,
            },
        };
        self.rescue_leg(pass, Leg::Cross, figures)
    }

    /// The isolated legs: each position alone — its isolated margin plus its
    /// unrealized pnl (docs: "isolated positions will apply unrealized pnl as
    /// additional margin for the open position") against its own maintenance.
    fn check_isolated_legs(
        &self,
        pass: &Pass<'_>,
        v: &account::AccountView,
        account: &Account,
    ) -> Result<Vec<String>> {
        let mut closed = Vec::new();
        for (coin, p) in &account.positions {
            if p.leverage != MarginMode::Isolated || scope_of(coin) != pass.dex {
                continue;
            }
            let Some(facts) = v.facts.get(coin) else {
                continue;
            };
            let equity = account::add(
                p.isolated_margin,
                p.unrealized_pnl(facts.mark)?,
                "isolated equity",
            )?;
            let figures = LegFigures {
                equity,
                maintenance: facts.maintenance,
                close_out: facts.close_out,
            };
            closed.extend(self.rescue_leg(pass, Leg::Isolated(coin), figures)?);
        }
        Ok(closed)
    }

    /// One leg's rescue: at or above its maintenance requirement a leg is
    /// solvent (every venue's first threshold is maintenance, and every rung
    /// lies at or below it). Below it, the ladder's crossed rungs act in
    /// order: the first that closes something ends the walk; one that closes
    /// nothing escalates to the next or defers the leg (see
    /// [`crate::rules::Ladder`]). Hyperliquid's walk is the docs' waterfall:
    /// the book for every below-maintenance account, a negative value
    /// included; what the book cannot act on at all escalates — a still
    /// negative value to ADL ("the users on the opposite side ... are closed
    /// at the previous mark price against the now underwater user"), a
    /// non-negative value below ⅔ of the requirement to the vault ("without
    /// successful liquidation through the book, a backstop liquidation
    /// happens"). A book that *did* act — a partial — waits out the cooldown:
    /// the next attempt is full-size.
    ///
    /// `figures` are the leg's pre-attempt figures: every rung is judged on
    /// them, since an action that closed nothing changed nothing.
    fn rescue_leg(
        &self,
        pass: &Pass<'_>,
        leg: Leg<'_>,
        figures: LegFigures,
    ) -> Result<Vec<String>> {
        if figures.equity >= figures.maintenance {
            return Ok(Vec::new());
        }
        for rung in &self.rules.ladder.rungs {
            if !rung.below.crossed(&figures)? {
                continue;
            }
            let closed = self.act(pass, leg, &rung.action, figures)?;
            if !closed.is_empty() {
                return Ok(closed);
            }
            match rung.idle {
                Idle::Escalate => {}
                Idle::Defer => {
                    self.defer_waterfall(pass)?;
                    return Ok(Vec::new());
                }
            }
        }
        Ok(Vec::new())
    }

    /// One rung's action on the leg: the coins it closed.
    fn act(
        &self,
        pass: &Pass<'_>,
        leg: Leg<'_>,
        action: &Action,
        figures: LegFigures,
    ) -> Result<Vec<String>> {
        match action {
            Action::CancelAll => {
                self.cancel_dex_orders(pass)?;
                Ok(Vec::new())
            }
            Action::BookClose(close) => self.liquidate_via_book(pass, leg, close, figures),
            Action::Backstop(backstop) => self.backstop(pass, leg, backstop, figures),
            Action::Adl(adl) => self.adl(pass, (leg, figures), *adl),
        }
    }

    /// The ladder's `CancelAll`: the account's resting perp orders on the
    /// pass's dex are canceled (the venue's own cancel, holds released).
    fn cancel_dex_orders(&self, pass: &Pass<'_>) -> Result<()> {
        for order in self.resting_orders(Some(pass.address))? {
            if scope_of(&order.coin) == pass.dex && pass.feed.spot_pair(&order.coin).is_none() {
                self.cancel(pass.address, &order.coin, order.oid, CancelSpeed::Normal)?;
            }
        }
        Ok(())
    }

    /// Back off an account whose rescue found no executable action, for the
    /// ladder's `retry_after_ms` (Hyperliquid's: one partial cooldown, 30 s);
    /// the account is still checked by the next pass after it, and a market
    /// move that makes the rescue executable is not blocked by anything but
    /// this short pause.
    fn defer_waterfall(&self, pass: &Pass<'_>) -> Result<()> {
        let retry_after_ms = self.rules.ladder.retry_after_ms;
        let key = super::ScopeKey::new(pass.address, pass.dex);
        self.with_state(|state| {
            state
                .waterfall_retry_after
                .insert(key, pass.now_ms.saturating_add(retry_after_ms));
            Ok(())
        })?;
        tracing::warn!(
            account = %pass.address,
            dex = %pass.dex,
            retry_after_ms,
            "waterfall: no executable action; backing off"
        );
        Ok(())
    }

    /// A book close: orders to the book for each of the leg's positions, at
    /// the market or at the position's zero price. With a partial rule, above
    /// its notional only its share goes per attempt, and after any partial
    /// the cooldown makes every attempt of the account the full size, on
    /// whichever of its legs (Hyperliquid's docs: 20 % above $100k, 30 s,
    /// "all market liquidation orders for that user"). The cooldown runs
    /// from the pass's `now_ms` and has elapsed at exactly its length.
    /// Partial fills by liquidity are expected — the remainder stays with
    /// the account.
    fn liquidate_via_book(
        &self,
        pass: &Pass<'_>,
        leg: Leg<'_>,
        close: &BookClose,
        figures: LegFigures,
    ) -> Result<Vec<String>> {
        let key = super::ScopeKey::new(pass.address, pass.dex);
        // The cooldown is the account's: a partial on any of its legs makes
        // every close of the account whole until the latest of them ends.
        let cooldown = self.with_state(|state| {
            let ends = state.liq_cooldown_until.iter().filter(|(leg, _)| leg.account == pass.address).map(|(_, until)| *until);
            Ok(ends.max().unwrap_or(0))
        })?;
        let cooldown = if pass.now_ms < cooldown {
            PartialCooldown::Active
        } else {
            PartialCooldown::Elapsed
        };
        let attempt = LegClose {
            close,
            cooldown,
            figures,
        };
        let mut closed = Vec::new();
        let mut fill = Fill::Whole;
        for (coin, p) in close_order(pass, leg, close.sequence) {
            let outcome = self.liquidate_one(pass, (coin, p), &attempt)?;
            fill = fill.or(outcome.fill());
            if matches!(outcome, CloseOutcome::Landed { .. }) {
                closed.push(coin.clone());
                if close.sequence == Sequence::OneByOne {
                    break;
                }
            }
        }
        if let (Fill::Partial, Some(partial)) = (fill, close.partial) {
            let until = pass.now_ms.saturating_add(partial.cooldown_ms);
            self.with_state(|state| {
                state.liq_cooldown_until.insert(key, until);
                Ok(())
            })?;
            self.metrics
                .partial_liquidations_total
                .fetch_add(1, Ordering::Relaxed);
        }
        Ok(closed)
    }

    /// One position's attempt inside the waterfall: `(closed, partial)`. The
    /// close may be refused (no liquidity, or no zero price), and a partial
    /// attempt sets the cooldown either way — the caller ORs the flag before
    /// it looks at the outcome.
    fn liquidate_one(
        &self,
        pass: &Pass<'_>,
        position: (&str, &account::Position),
        attempt: &LegClose<'_>,
    ) -> Result<CloseOutcome> {
        let (coin, p) = position;
        let Some(mark) = pass.feed.mark(coin) else {
            return Ok(CloseOutcome::Refused { fill: Fill::Whole });
        };
        let notional = account::mul(p.szi.abs(), mark, "liquidation notional")?;
        let partial = attempt.close.partial.as_ref();
        let (size, filled) = match attempt_size(partial, p.szi.abs(), notional, attempt.cooldown)? {
            Attempt::Full(size) => (size, Fill::Whole),
            Attempt::Partial(size) => (size, Fill::Partial),
        };
        if size.is_zero() {
            return Ok(CloseOutcome::Refused { fill: filled });
        }
        let limit = match attempt.close.price {
            ClosePrice::Market => None,
            ClosePrice::ZeroPrice => {
                let Some(px) = zero_price_of(pass, (coin, p), mark, attempt.figures)? else {
                    tracing::warn!(account = %pass.address, coin = %coin, "liquidation close refused: the leg carries no zero price");
                    return Ok(CloseOutcome::Refused { fill: filled });
                };
                // A long closes by selling: its limit rounds up to the tick,
                // a short's down, so no fill is worse than the zero price.
                let sells = p.direction() == account::Direction::Long;
                let meta = pass.feed.registry_for_lookup(coin);
                Some(super::validate::round_to_tick(meta.as_ref(), coin, px, sells))
            }
        };
        let order = LiquidationClose {
            coin,
            size,
            limit,
            fee: market_close_fee(pass, coin, attempt.close.fee),
        };
        match self.liquidate_position(pass.feed, pass.address, &order) {
            Ok(fill) => {
                match attempt.close.price {
                    ClosePrice::Market => {
                        tracing::warn!(account = %pass.address, coin = %coin, sz = %fill.total_sz, avg_px = %fill.avg_px, filled = ?filled, "liquidation: market close");
                    }
                    ClosePrice::ZeroPrice => {
                        tracing::warn!(account = %pass.address, coin = %coin, sz = %fill.total_sz, avg_px = %fill.avg_px, filled = ?filled, "liquidation: zero-price close");
                    }
                }
                Ok(CloseOutcome::Landed { fill: filled })
            }
            Err(e) => {
                tracing::warn!(account = %pass.address, coin = %coin, error = %e, "liquidation close refused (no liquidity?)");
                Ok(CloseOutcome::Refused { fill: filled })
            }
        }
    }

    /// The backstop: the vault takes the positions and margin over — the
    /// maintenance is not returned, so the trader ends at zero equity
    /// (docs). The vault's entry is the mark. A guarded vault takes only what
    /// keeps it above its initial margin ([`VaultGuard`]).
    fn backstop(
        &self,
        pass: &Pass<'_>,
        leg: Leg<'_>,
        backstop: &Backstop,
        figures: LegFigures,
    ) -> Result<Vec<String>> {
        let closed = match backstop.guard {
            VaultGuard::TakesAll => self.vault_take(pass, leg, backstop.vault)?,
            VaultGuard::InitialMargin => self.guarded_take(pass, leg, backstop.vault, figures)?,
        };
        self.metrics
            .backstop_liquidations_total
            .fetch_add(1, Ordering::Relaxed);
        tracing::warn!(account = %pass.address, closed = closed.len(), "backstop liquidation: the vault took the position(s)");
        Ok(closed)
    }

    /// The vault takes the leg's positions over at the mark (same side,
    /// entered there — its own book starts flat) and the leg's margin with it
    /// (docs: a cross backstop transfers the cross positions and the cross
    /// margin; an isolated backstop transfers that position and its isolated
    /// margin — "the user's cross margin and positions are untouched").
    /// Returns the coins taken; a refused transfer stays with the account and
    /// is named.
    fn vault_take(
        &self,
        pass: &Pass<'_>,
        leg: Leg<'_>,
        vault_address: AccountId,
    ) -> Result<Vec<String>> {
        let mut closed = Vec::new();
        // The ledger's stamp: read before the lock (`clock()` takes it).
        let clock = self.clock(self.now())?;
        self.with_state(|st| {
            let mut me = st.accounts.remove(&pass.address).unwrap_or_default();
            let mut vault = st.accounts.remove(&vault_address).unwrap_or_default();
            let mut margin = Decimal::ZERO;
            let mut held = Held::None;
            let coins: Vec<String> = me.positions.keys().cloned().collect();
            for coin in coins {
                let holds = me
                    .positions
                    .get(&coin)
                    .map(|p| pass.owns(leg, &coin, p))
                    .unwrap_or(false);
                if !holds {
                    continue;
                }
                held = Held::Any;
                let stamp = (&mut st.next_tid, clock);
                if let Some(taken) = vault_take_coin(
                    &mut vault,
                    &mut me,
                    (pass.address, &coin),
                    pass.feed,
                    stamp,
                ) {
                    margin = account::add(margin, taken, "backstop margin")?;
                    closed.push(coin);
                }
            }
            // The cross margin moves with the cross backstop (docs); if every
            // cross transfer was refused, nothing moves at all — the log names
            // each refusal.
            // Only the dex's own ledger moves: another dex's balance is a
            // different clearinghouse.
            if matches!(leg, Leg::Cross) && (held == Held::None || !closed.is_empty()) {
                margin = account::add(
                    margin,
                    std::mem::take(me.perp_balance_mut(pass.dex)),
                    "backstop margin",
                )?;
            }
            vault.credit_perp(pass.dex, margin, "backstop balance")?;
            st.accounts.insert(pass.address, me);
            st.accounts.insert(vault_address, vault);
            Ok(closed)
        })
    }

    /// Step 3: ADL — the platform must stay solvent. The opposite side is
    /// ranked by the rung's [`AdlRank`] and closed against the underwater
    /// account at the rung's price: the *previous* mark (Hyperliquid's docs)
    /// or the underwater position's zero price.
    fn adl(
        &self,
        pass: &Pass<'_>,
        (leg, figures): (Leg<'_>, LegFigures),
        Adl { price, rank }: Adl,
    ) -> Result<Vec<String>> {
        let mut closed = Vec::new();
        for (coin, p) in &pass.account.positions {
            if !pass.owns(leg, coin, p) {
                continue;
            }
            let Some(at) = self.adl_price(pass, (coin, p), price, figures)? else {
                continue;
            };
            let meta = pass.feed.registry_for_lookup(coin);
            if matches!(
                self.adl_coin(pass, (coin, p), (at, rank), meta.as_ref())?,
                AdlOutcome::Acted
            ) {
                closed.push(coin.clone());
            }
        }
        Ok(closed)
    }

    /// The `(ranked at, closed at)` prices of one coin's ADL: the previous
    /// mark for both, or the current mark and the position's zero price.
    /// `None` (named in the log) when the price is not known.
    fn adl_price(
        &self,
        pass: &Pass<'_>,
        position: (&str, &account::Position),
        price: AdlPrice,
        figures: LegFigures,
    ) -> Result<Option<AdlAt>> {
        let (coin, p) = position;
        let at = match price {
            AdlPrice::PreviousMark => self
                .with_state(|state| Ok(state.prev_marks.get(coin).copied()))?
                .map(|prev| AdlAt { rank: prev, close: prev }),
            AdlPrice::ZeroPrice => match pass.feed.mark(coin) {
                Some(mark) => zero_price_of(pass, position, mark, figures)?
                    .map(|zero| AdlAt { rank: mark, close: zero }),
                None => None,
            },
        };
        if at.is_none() {
            tracing::warn!(account = %pass.address, coin = %coin, szi = %p.szi, price = ?price, "ADL skipped: no price to close at yet");
        }
        Ok(at)
    }

    /// One coin's ADL: rank the opposite side and close it against the
    /// underwater account at the previous mark. Answers whether anything was
    /// acted on — only an acted-on coin is a close: the report feeds the
    /// control response, the metrics and the facts (found by the local run
    /// run: the unconditional push claimed a close that never happened).
    fn adl_coin(
        &self,
        pass: &Pass<'_>,
        (coin, p): (&str, &account::Position),
        (at, rank): (AdlAt, AdlRank),
        meta: Option<&Registry>,
    ) -> Result<AdlOutcome> {
        let remaining = p.szi.abs();
        let direction = p.direction();
        let mut ranked = self.adl_ranking(
            pass.feed,
            pass.address,
            AdlTarget {
                coin,
                rank_at: at.rank,
                direction,
                rank,
            },
        )?;
        ranked.sort_by_key(|r| std::cmp::Reverse(r.0));
        if ranked.is_empty() {
            // The thin venue's opposite side is empty: the real venue's ADL
            // ranks the whole book's other side, which always exists. Nothing
            // closes — the attempt is retried next tick.
            tracing::warn!(account = %pass.address, coin = %coin, "ADL found no counterparties (the thin venue's opposite side is empty); the position stays");
            return Ok(AdlOutcome::Idle);
        }
        let mut left = remaining;
        for (_, other, size, _entry) in ranked {
            if left <= Decimal::ZERO {
                break;
            }
            let take = left.min(size);
            // The counterparty closes at the rung's price; the underwater
            // account's side closes against it at the same price.
            let mine = direction.entry_side();
            let own =
                account::FillFacts::close(coin, mine.flip(), take, at.close, p.leverage_value);
            let theirs = account::FillFacts::close(coin, mine, take, at.close, 1);
            self.adl_close_pair(pass.feed, (pass.address, other), (&own, &theirs), meta)?;
            tracing::warn!(account = %pass.address, other = %other, coin = %coin, sz = %take, px = %at.close, "ADL close");
            left = left.saturating_sub(take);
        }
        Ok(if left < remaining {
            AdlOutcome::Acted
        } else {
            AdlOutcome::Idle
        })
    }

    /// Close both sides of one ADL fill — the underwater account's own side
    /// and the ranked counterparty's against it, at the same price — counted
    /// as one close and recorded on both fills as the ADL event it is.
    fn adl_close_pair(
        &self,
        feed: &dyn Market,
        parties: (AccountId, AccountId),
        fills: (&account::FillFacts, &account::FillFacts),
        meta: Option<&Registry>,
    ) -> Result<()> {
        self.close_pair(feed, parties, fills, (meta, Forced::Adl(parties.0)))?;
        self.metrics
            .adl_closes_total
            .fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Fill both sides of one pairwise close — the underwater account's own
    /// side and the other party's — at the same price, each settled and
    /// recorded (`forced`: what the two records carry, the backstop's
    /// liquidation or the ADL event).
    pub(super) fn close_pair(
        &self,
        feed: &dyn Market,
        parties: (AccountId, AccountId),
        fills: (&account::FillFacts, &account::FillFacts),
        (meta, forced): (Option<&Registry>, Forced),
    ) -> Result<()> {
        let (address, other) = parties;
        let (own, theirs) = fills;
        // Each side realizes at the pair's price; a unified side settles it
        // into its one balance like any other close.
        let close = |a: &mut account::Account, facts: &account::FillFacts| {
            let effect = account::apply_fill(a, facts, meta)?;
            a.settle(feed)?;
            Ok(effect)
        };
        let own_effect = self.with_account(address, |a| close(a, own))?;
        let their_effect = self.with_account(other, |a| close(a, theirs))?;
        for (who, facts, effect) in [(address, own, own_effect), (other, theirs, their_effect)] {
            self.record_fill(
                who,
                &FillRecord {
                    forced: Some(forced.clone()),
                    facts,
                    effect,
                    oid: 0,
                    cloid: None,
                    liquidity: Liquidity::Taker,
                    fee_token: &feed.fee_token_of_coin(&facts.coin),
                },
            )?;
        }
        Ok(())
    }

    /// The ADL ranking: the opposite side's accounts in positive value, each
    /// with its key under the rung's [`AdlRank`] at the ranking's mark (the
    /// caller sorts descending).
    fn adl_ranking(
        &self,
        feed: &dyn Market,
        address: AccountId,
        target: AdlTarget<'_>,
    ) -> Result<Vec<(AdlKey, AccountId, Decimal, Decimal)>> {
        let AdlTarget {
            coin,
            rank_at: prev_mark,
            direction,
            rank,
        } = target;
        let mut ranked: Vec<(AdlKey, AccountId, Decimal, Decimal)> = Vec::new();
        self.with_state(|st| {
            for (other, oa) in st.accounts.iter() {
                if *other == address {
                    continue;
                }
                let Some(op) = oa.positions.get(coin) else {
                    continue;
                };
                if op.direction() == direction || op.szi.is_zero() {
                    continue;
                }
                let ov = account::view(oa, feed, &self.rules, scope_of(coin))?;
                if ov.margin_summary.account_value <= Decimal::ZERO {
                    continue;
                }
                let leverage = account::mul(op.szi.abs(), prev_mark, "adl notional")?
                    / ov.margin_summary.account_value;
                let key = match rank {
                    AdlRank::ProfitTimesLeverage => (
                        account::mul(account::ratio_or(prev_mark, op.entry_px, prev_mark), leverage, "adl rank")?,
                        Decimal::ZERO,
                    ),
                    AdlRank::LeverageThenPnl => (
                        leverage,
                        account::mul(op.szi, prev_mark - op.entry_px, "adl unrealized pnl")?,
                    ),
                };
                ranked.push((key, *other, op.szi.abs(), op.entry_px));
            }
            Ok(())
        })?;
        Ok(ranked)
    }

    /// One liquidation's tail: counted and marked dirty (saved), with the
    /// `Liquidation` the caller returns. `account_value` is the figure at the
    /// close — zero for the book/ADL paths, the view's number for the backstop.
    fn liquidated(
        &self,
        positions_closed: Vec<String>,
        account_value: Decimal,
    ) -> Result<Option<Liquidation>> {
        self.metrics
            .liquidations_total
            .fetch_add(1, Ordering::Relaxed);
        self.mark_dirty()?;
        Ok(Some(Liquidation {
            positions_closed,
            account_value,
            maintenance: Decimal::ZERO,
        }))
    }
}

/// How much of a liquidation leg the close filled (the cooldown ORs it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fill {
    Whole,
    Partial,
}

impl Fill {
    /// Either attempt's fill: partial absorbs (the caller's OR).
    fn or(self, other: Fill) -> Fill {
        match (self, other) {
            (Fill::Whole, Fill::Whole) => Fill::Whole,
            _ => Fill::Partial,
        }
    }
}

/// One leg's liquidation attempt: the close either landed (the market order
/// filled) or was refused (no liquidity) — and the attempt may have been
/// partial either way, so the fill rides both variants (the caller ORs it
/// into the cooldown before it looks at the outcome).
#[derive(Debug, Clone, Copy)]
enum CloseOutcome {
    Landed { fill: Fill },
    Refused { fill: Fill },
}

impl CloseOutcome {
    /// The attempt's fill.
    fn fill(self) -> Fill {
        match self {
            CloseOutcome::Landed { fill } | CloseOutcome::Refused { fill } => fill,
        }
    }
}

/// One rung's book close as the leg's attempt sees it: the close, whether the
/// partial cooldown is running, and the leg's pre-attempt figures (the zero
/// price reads its equity and maintenance).
struct LegClose<'a> {
    close: &'a BookClose,
    cooldown: PartialCooldown,
    figures: LegFigures,
}

/// The position's zero price on its leg ([`account::zero_price`]): its own
/// maintenance from the pass's view, the leg's equity and maintenance.
/// `None` when the view carries no facts for it or the leg no ratio to keep.
fn zero_price_of(
    pass: &Pass<'_>,
    position: (&str, &account::Position),
    mark: Decimal,
    figures: LegFigures,
) -> Result<Option<Decimal>> {
    let (coin, p) = position;
    let Some(facts) = pass.view.facts.get(coin) else {
        return Ok(None);
    };
    account::zero_price(&account::ZeroPriceLeg {
        direction: p.direction(),
        mark,
        size: p.szi.abs(),
        own_maintenance: facts.maintenance,
        equity: figures.equity,
        maintenance: figures.maintenance,
    })
}

/// The close's fee, with a market's own `liquidation_fee` replacing the
/// ladder's improvement cap when the listing names one (Lighter's per-market
/// `liquidation_fee`: MKR 0 %, the rest 1 %). A schedule without the field
/// keeps the ladder's cap.
fn market_close_fee(pass: &Pass<'_>, coin: &str, fee: crate::rules::CloseFee) -> crate::rules::CloseFee {
    match fee {
        crate::rules::CloseFee::Improvement { cap, to } => {
            let cap = pass
                .feed
                .registry_for_lookup(coin)
                .and_then(|meta| meta.instrument(coin).and_then(|i| i.liquidation_fee))
                .unwrap_or(cap);
            crate::rules::CloseFee::Improvement { cap, to }
        }
        other => other,
    }
}

/// Whether the pass's dex holds a cross position of the account. Pure. Read by
/// the cross leg.
fn has_cross_position(pass: &Pass<'_>) -> bool {
    pass.account
        .positions
        .iter()
        .any(|(coin, p)| pass.owns(Leg::Cross, coin, p))
}

/// The cross leg's close-out requirement: the sum of its positions' (Lighter's
/// docs: `Σ S_i × mark_i × C_i`), zero with none; `None` when the schedule
/// defines no close-out level.
fn cross_close_out(pass: &Pass<'_>, v: &account::AccountView) -> Result<Option<Decimal>> {
    let mut total = Some(Decimal::ZERO);
    for (coin, p) in &pass.account.positions {
        if !pass.owns(Leg::Cross, coin, p) {
            continue;
        }
        let Some(facts) = v.facts.get(coin) else {
            continue;
        };
        total = match (total, facts.close_out) {
            (Some(sum), Some(own)) => Some(account::add(sum, own, "cross close-out")?),
            _ => None,
        };
    }
    Ok(total)
}

/// One position's backstop transfer: the vault takes it at the mark (the
/// same side, entered there) and the position's own isolated margin moves
/// with it. A refused transfer names itself and moves nothing — the
/// position stays for the next pass.
///
/// Both sides' ledgers record the takeover at the mark: the vault's carries the
/// liquidated position's own label (`Liquidated Cross Long`, the aggressor), the
/// account's the close of the position it lost, its `closedPnl` the position's
/// pnl at that mark (the takeover moves no pnl into the balance: the margin goes
/// with the position). `stamp` is the sim's trade-id counter and the sim clock
/// (ms).
#[allow(clippy::too_many_lines)] // the takeover and both ledgers' records, one transfer
fn vault_take_coin(
    vault: &mut Account,
    me: &mut Account,
    target: (AccountId, &str),
    feed: &dyn Market,
    stamp: (&mut u64, u64),
) -> Option<Decimal> {
    let (address, coin) = target;
    let (next_tid, time) = stamp;
    let (taken, direction, size, entry_px, leverage, margin_mode) =
        me.positions.get(coin).map(|p| {
            (
                p.isolated_margin,
                p.direction(),
                p.szi.abs(),
                p.entry_px,
                p.leverage_value,
                p.leverage,
            )
        })?;
    let szi = me.positions.get(coin).map_or(Decimal::ZERO, |p| p.szi);
    let facts = account::FillFacts {
        coin: coin.to_string(),
        // The vault takes the position on the same side (entered at the mark).
        side: direction.entry_side(),
        size,
        px: feed.mark_or(coin, entry_px),
        leverage,
        mode: MarginMode::Cross,
        reduce: crate::engine::order::Reduce::Any,
        fee: Decimal::ZERO,
        builder: None,
    };
    let vault_effect = match account::apply_fill(vault, &facts, feed.registry_for_lookup(coin).as_ref())
    {
        // The takeover carries the liquidated position's own label (measured
        // live on the liquidator's fills), not an `Open`.
        Ok(effect) => FillEffect {
            dir: ledger::liquidated_dir(margin_mode, direction),
            ..effect
        },
        Err(e) => {
            tracing::warn!(account = %address, coin = %coin, error = %e, "backstop transfer refused");
            return None;
        }
    };
    let fee_token = feed.fee_token_of_coin(coin);
    let tag = FillLiquidation::new(address, facts.px, LiquidationMethod::Backstop);
    let vault_fill = FillRecord {
        forced: Some(Forced::Liquidation(tag.clone())),
        facts: &facts,
        effect: vault_effect,
        oid: 0,
        cloid: None,
        // The liquidator is the aggressor of its takeover (measured live:
        // `crossed: true`).
        liquidity: Liquidity::Taker,
        fee_token: &fee_token,
    };
    ledger::record_fill(vault, next_tid, time, &vault_fill);
    let lost = LostPosition { szi, entry_px };
    record_loss(me, &facts, &lost, (next_tid, time), (&fee_token, tag));
    me.positions.remove(coin);
    Some(taken)
}

/// The position a backstop takeover removed from an account.
struct LostPosition {
    szi: Decimal,
    entry_px: Decimal,
}

/// The account's ledger entry for the position it lost: the closing fill (the
/// vault's fill flipped) at the takeover price, its `closedPnl` the position's
/// pnl there.
fn record_loss(
    me: &mut Account,
    vault_fill: &FillFacts,
    lost: &LostPosition,
    stamp: (&mut u64, u64),
    tagged: (&str, FillLiquidation),
) {
    let (next_tid, time) = stamp;
    let (fee_token, tag) = tagged;
    let pnl = account::sub(vault_fill.px, lost.entry_px, "backstop pnl")
        .and_then(|d| account::mul(lost.szi, d, "backstop pnl"))
        .unwrap_or(Decimal::ZERO);
    let closing = FillFacts {
        side: vault_fill.side.flip(),
        ..vault_fill.clone()
    };
    let my_fill = FillRecord {
        forced: Some(Forced::Liquidation(tag)),
        facts: &closing,
        effect: FillEffect::of(lost.szi, closing.size * closing.side.sign(), pnl),
        oid: 0,
        cloid: None,
        liquidity: Liquidity::Taker,
        fee_token,
    };
    ledger::record_fill(me, next_tid, time, &my_fill);
}

/// The ADL ranking's target: the leg being closed (its coin, the mark it is
/// ranked at, and the direction the underwater position holds).
#[derive(Debug, Clone, Copy)]
struct AdlTarget<'a> {
    coin: &'a str,
    rank_at: Decimal,
    direction: account::Direction,
    rank: AdlRank,
}

/// An account's place in the ADL queue: compared as a pair, highest first.
type AdlKey = (Decimal, Decimal);

/// One coin's ADL prices: the mark the opposite side is ranked at, and the
/// price both sides close at.
#[derive(Debug, Clone, Copy)]
struct AdlAt {
    rank: Decimal,
    close: Decimal,
}

/// The leg's positions in the order a book close attempts them: as held, or
/// for a one-by-one close the largest maintenance requirement first (a
/// position the view carries no facts for comes last).
fn close_order<'a>(
    pass: &Pass<'a>,
    leg: Leg<'_>,
    sequence: Sequence,
) -> Vec<(&'a String, &'a account::Position)> {
    let mut owned: Vec<_> = pass
        .account
        .positions
        .iter()
        .filter(|(coin, p)| pass.owns(leg, coin, p))
        .collect();
    if sequence == Sequence::OneByOne {
        let maintenance = |coin: &str| pass.view.facts.get(coin).map(|f| f.maintenance);
        owned.sort_by_key(|(coin, _)| std::cmp::Reverse(maintenance(coin)));
    }
    owned
}

/// One account's walk through the waterfall: the snapshot the check reads,
/// the wall clock the cooldown compares and the feed every step prices from.
pub(super) struct Pass<'a> {
    pub(super) feed: &'a dyn Market,
    pub(super) address: AccountId,
    /// The dex whose clearinghouse this pass walks (`""` = the default dex).
    pub(super) dex: &'a str,
    pub(super) account: &'a Account,
    now_ms: u64,
    /// The dex's view at the check: the positions' marks and maintenance.
    pub(super) view: &'a account::AccountView,
}

impl Pass<'_> {
    /// Whether `leg` of this pass's dex owns the position: the leg's scope,
    /// within the dex's own coins (another dex's position is another
    /// clearinghouse's and never moves with this one).
    pub(super) fn owns(&self, leg: Leg<'_>, coin: &str, p: &account::Position) -> bool {
        scope_of(coin) == self.dex && leg.holds(coin, p)
    }
}

/// The two independent scopes of an account's waterfall (docs: "Liquidations
/// in that asset do not affect other isolated positions or cross positions.
/// Similarly, cross liquidations or other isolated liquidations do not affect
/// the original isolated position."): the cross side — its positions and the
/// cross balance — or one isolated position with its isolated margin.
#[derive(Clone, Copy)]
pub(super) enum Leg<'a> {
    Cross,
    Isolated(&'a str),
}

impl Leg<'_> {
    /// Whether this leg owns the position.
    fn holds(&self, coin: &str, p: &account::Position) -> bool {
        match self {
            Leg::Cross => p.leverage == MarginMode::Cross,
            Leg::Isolated(c) => p.leverage == MarginMode::Isolated && *c == coin,
        }
    }
}

/// Whether the cooldown after a partial liquidation has elapsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartialCooldown {
    Active,
    Elapsed,
}

/// The liquidation attempt's size: the full position, or the partial share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attempt {
    Full(Decimal),
    Partial(Decimal),
}

/// The liquidation attempt's size under the close's partial rule: above its
/// notional only its share goes per attempt; during the cooldown after a
/// partial, and with no partial rule, the full size (Hyperliquid's docs: 20 %
/// above $100k, 30 s).
pub fn attempt_size(
    partial: Option<&Partial>,
    full: Decimal,
    notional: Decimal,
    cooldown: PartialCooldown,
) -> Result<Attempt> {
    let Some(partial) = partial else {
        return Ok(Attempt::Full(full));
    };
    if notional > partial.above && matches!(cooldown, PartialCooldown::Elapsed) {
        return Ok(Attempt::Partial(account::mul(
            full,
            partial.share,
            "partial size",
        )?));
    }
    Ok(Attempt::Full(full))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::fixture::{clock, dec, fractions_market, Fixture};
    use crate::mode::MarginMode;

    /// A long of `size` at `entry`, cross at 10x, on `balance`.
    fn long(sim: &Sim, who: AccountId, (size, entry, balance): (&str, &str, &str)) {
        sim.with_account(who, |a| {
            a.credit_perp("", dec(balance), "test")?;
            a.positions.insert(
                "ETH".into(),
                account::Position {
                    szi: dec(size),
                    entry_px: dec(entry),
                    leverage: MarginMode::Cross,
                    leverage_value: 10,
                    margin_used: Decimal::ZERO,
                    isolated_margin: Decimal::ZERO,
                    funding_all_time: Decimal::ZERO,
                    funding_since_open: Decimal::ZERO,
                    funding_since_change: Decimal::ZERO,
                },
            );
            Ok(())
        })
        .unwrap();
    }

    /// The ADL ranking is the rung's parameter. At a mark of 100, A holds 10
    /// ETH from 50 on nothing (account value 500: 2x leverage, the index
    /// `(100/50)·2 = 4`, pnl 500) and B 30 ETH from 100 on 1000 (3x, index 3,
    /// pnl 0). Hyperliquid's index ranks A first; leverage first ranks B.
    #[test]
    fn the_adl_ranking_is_the_rungs_parameter() {
        let market = Fixture::new(vec![fractions_market("ETH", ["0.05", "0.02", "0.012", "0.008"])]);
        market.quote("ETH", "100", "0.1");
        let rules = crate::engine::fractions_tests::rules();
        let sim = Sim::new(crate::engine::SimState::default(), None, (1024, rules), clock);
        let (a, b, underwater) = (AccountId::Index(10), AccountId::Index(11), AccountId::Index(12));
        long(&sim, a, ("10", "50", "0"));
        long(&sim, b, ("30", "100", "1000"));
        let order = |rank| {
            let target = AdlTarget {
                coin: "ETH",
                rank_at: dec("100"),
                direction: account::Direction::Short,
                rank,
            };
            let mut ranked = sim.adl_ranking(&market, underwater, target).unwrap();
            ranked.sort_by_key(|r| std::cmp::Reverse(r.0));
            ranked.into_iter().map(|r| r.1).collect::<Vec<_>>()
        };
        assert_eq!(order(AdlRank::ProfitTimesLeverage), vec![a, b]);
        assert_eq!(order(AdlRank::LeverageThenPnl), vec![b, a]);
    }
}
