//! The engine: one venue's simulated accounts — their registry, the
//! matching lane, funding, the liquidation ladder and the self-advance tick
//! — over the venue's market ([`crate::market::Market`]) and under its rules
//! ([`crate::rules::Rules`]). One engine per venue; an adapter constructs it
//! with its rules, its store and its clock, and drives it from its served
//! API and its chain boundary.
//!
//! The modules: `account` (the account math and the position totals),
//! `funding` (one payment per boundary crossed), `ledger` (the per-account
//! fill and funding history), `order` (the matching lane), `validate` (the
//! lane's rules), `admission` (a venue's checks at its API, before the
//! lane), `preliq` (Lighter's pre-liquidation admission), `waterfall`
//! (the liquidation ladder), `tick` (the self-advance automaton), `metrics`
//! (the counters).
//!
//! Time: the engine has its own clock (`wall + offset`, offset = 0 until
//! `advance` scripts a jump). Funding steps at the boundary on that clock and
//! liquidations are checked against current marks — on every account-scoped
//! read and on the tick — so a set-and-read test sees live liquidation
//! behaviour without calling `advance`. A served `time` stays *wall* now: it
//! is the read's freshness.
//!
//! The engine does no IO: it saves through the adapter's [`Saver`] and reads
//! the adapter's clock.
pub mod account;
pub mod admission;
#[cfg(test)]
mod fixture;
#[cfg(test)]
mod fractions_tests;
pub mod funding;
pub mod ledger;
pub mod metrics;
pub mod order;
pub mod preliq;
mod takeover;
pub mod tick;
pub mod transfers;
pub mod validate;
pub mod waterfall;

/// One row of an account's transfer ledger: when, its id, and the venue's
/// own description of the move (the adapter writes and serves it; the
/// engine keeps it bounded with the account's state).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LedgerUpdate {
    pub time: u64,
    pub hash: String,
    pub delta: serde_json::Value,
}

/// The artifact's name in faults: one home.
pub const ARTIFACT: &str = "sim state";

pub use crate::market::TokenRef;
use crate::id::AccountId;
use crate::market::Market;
use crate::mode::{AccountMode, MarginMode};
use crate::rules;
use crate::scope::Scope;
use crate::{Error, Result};
use account::{Account, Accounts, Liquidation};
use metrics::SimMetrics;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// The persisted simulator state.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SimState {
    /// The scenario epoch: `reset` bumps it (state files say which run they
    /// belong to).
    #[serde(default)]
    pub epoch: u64,
    /// The sim clock's offset from wall time (ms); `advance` scripts jumps.
    #[serde(default)]
    pub clock_offset_ms: i64,
    /// The matching lane's order-id counter (monotonic across the scenario).
    #[serde(default)]
    pub next_oid: u64,
    /// The fill ledger's trade-id counter: unique and strictly increasing
    /// across the sim (a reset does not rewind it: a consumer that dedupes
    /// by `tid` must never see one reused).
    #[serde(default)]
    pub next_tid: u64,
    #[serde(default)]
    pub accounts: Accounts,
    /// The devnet's resting book (the venue's open orders): keyed by oid.
    #[serde(default)]
    pub resting: std::collections::BTreeMap<u64, crate::engine::order::RestingOrder>,
    /// The bounded terminal history (`orderStatus` answers for filled and
    /// canceled orders, as the venue does).
    #[serde(default)]
    pub terminal: std::collections::BTreeMap<u64, crate::engine::order::TerminalOrder>,
    /// The nonce sets (the venue's rule: the 100 highest per signer).
    #[serde(default)]
    pub nonces: std::collections::BTreeMap<AccountId, crate::signer::NonceBook>,
    /// `scheduleCancel` deadlines per account (the dead-man's switch).
    #[serde(default)]
    pub scheduled_cancels: std::collections::BTreeMap<AccountId, u64>,
    /// The cooldown after a partial liquidation (docs: during it, market
    /// liquidation orders for that user are for the entire position).
    /// Written per (account, dex), the leg whose close was partial (the
    /// waterfall runs one cross leg per dex); read per account, the latest
    /// of its legs' (`waterfall::liquidate_via_book`).
    #[serde(default)]
    pub liq_cooldown_until: std::collections::BTreeMap<ScopeKey, u64>,
    /// The next instant the waterfall may retry an account's dex whose rescue
    /// found no executable action (a refused book close with an empty ADL).
    /// Without this the thin venue retries at the tick cadence forever,
    /// measured at 1 Hz for 63 minutes, and floods the log with the same
    /// refusal.
    #[serde(default)]
    pub waterfall_retry_after: std::collections::BTreeMap<ScopeKey, u64>,
    /// The previous tick's mark per coin (ADL closes at the previous mark).
    #[serde(default)]
    pub prev_marks: std::collections::BTreeMap<String, Decimal>,
    /// The addresses that exist on the venue (they received or held
    /// something). An address first funded by a transfer or deposit while it
    /// is not in this set (and holds nothing) owes its activation. Every
    /// account a state file already carries is folded in on load
    /// ([`SimState::migrate`]).
    #[serde(default)]
    pub activated: std::collections::BTreeSet<AccountId>,
    /// The accounts that owe the 1 USDC activation fee (Circle: earmarked when
    /// the account is first funded by a deposit or an inbound transfer, charged
    /// on its first outbound transfer, then cleared). Never set by `deal`,
    /// seeds or `/control`, and empty in a state saved before the fee existed:
    /// an existing address owes nothing.
    #[serde(default)]
    pub activation_owed: std::collections::BTreeSet<AccountId>,
    /// The transfer ledger per account (`transfers`: each venue's own rows of
    /// moves in and out, Hyperliquid's `userNonFundingLedgerUpdates` and
    /// Lighter's deposit and withdrawal history): history only, bounded,
    /// never read by the account math.
    #[serde(default)]
    pub transfer_ledger:
        std::collections::BTreeMap<AccountId, std::collections::VecDeque<LedgerUpdate>>,
    /// The ledger rows' hash counter.
    #[serde(default)]
    pub next_ledger_id: u64,
}

impl SimState {
    /// Fold what an older state file carries into the current shape: every
    /// account's single `perp_balance` and `funded_at_ms` become its default
    /// dex's ledger (the waterfall maps need no fold: a bare address key
    /// already reads as the default dex, see [`ScopeKey`]). Every account a
    /// saved state carries exists: only accounts created from now on can owe
    /// an activation.
    pub fn migrate(&mut self) {
        for account in self.accounts.values_mut() {
            account.migrate_legacy();
            account.normalize_agent_bindings();
        }
        let known: Vec<AccountId> = self.accounts.keys().copied().collect();
        self.activated.extend(known);
    }
}

/// A map key of one account's one collateral scope (`""` = the default
/// scope): the waterfall's cooldown and retry state is per clearinghouse.
/// Persisted as a plain string: the default scope is the bare account,
/// byte-for-byte the key a state file written before per-dex clearinghouses
/// carries (so those files load as the default scope's entries), another
/// scope is `account|scope`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ScopeKey {
    pub account: AccountId,
    pub scope: Scope,
}

impl ScopeKey {
    pub fn new(account: impl Into<AccountId>, scope: &str) -> Self {
        Self {
            account: account.into(),
            scope: Scope::from(scope),
        }
    }
}

impl Serialize for ScopeKey {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        if self.scope.is_default() {
            self.account.serialize(serializer)
        } else {
            serializer.collect_str(&format_args!("{}|{}", self.account, self.scope))
        }
    }
}

impl<'de> Deserialize<'de> for ScopeKey {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        let (account, scope) = text.split_once('|').unwrap_or((text.as_str(), ""));
        let account = account
            .parse::<AccountId>()
            .map_err(serde::de::Error::custom)?;
        Ok(Self::new(account, scope))
    }
}

/// One venue's engine: its accounts' state under the engine's lock, its
/// rules, its clock and its store (see the module docs).
pub struct Sim {
    state: Locked,
    /// Where the state is kept between runs: the adapter's store (`None`
    /// keeps it in memory only).
    store: Option<Saver>,
    /// The `orderStatus` terminal-history bound (the deployment's policy).
    terminal_orders: usize,
    /// The venue's rules: margin, transfer floor, liquidation ladder, fees.
    rules: rules::Rules,
    /// The wall clock the adapter hands the engine (ms since the epoch).
    clock: fn() -> u64,
    dirty: AtomicBool,
    /// The venue chain's head timestamp (ms), observed by the bridge when V is
    /// configured. Their time policy jumps *every* chain's clock forward and
    /// the consumer's own rule is `chain_time = max(wall, head)` — a served
    /// `time` that stayed at wall would read as stale after a V jump.
    chain_time_ms: AtomicU64,
    pub metrics: SimMetrics,
}

/// The engine's state under its lock: poisoning (a panic mid-update) is a
/// typed fault, never a recovered value and never a per-call panic.
struct Locked(std::sync::Mutex<SimState>);

impl Locked {
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, SimState>> {
        self.0
            .lock()
            .map_err(|_| Error::Poisoned { what: ARTIFACT })
    }
}

/// The adapter's store for the engine's state: called with a snapshot on
/// every durable write (the engine does no IO itself).
pub type Saver = Box<dyn Fn(&SimState) -> Result<()> + Send + Sync>;

/// Whether the flush wrote (the state was dirty) or found it already clean.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flushed {
    Written,
    Clean,
}

impl Sim {



    /// An engine over `state` (its accounts resumed: [`SimState::migrate`]
    /// folds an older file's shape), saving through `store` (`None` keeps it
    /// in memory), bounding the terminal-order history at
    /// `terminal_orders`, under the venue's `rules`, reading the adapter's
    /// `clock` (wall milliseconds).
    pub fn new(
        mut state: SimState,
        store: Option<Saver>,
        (terminal_orders, rules): (usize, rules::Rules),
        clock: fn() -> u64,
    ) -> Self {
        state.migrate();
        for account in state.accounts.values_mut() {
            account.cash = rules.cash;
        }
        let sim = Self {
            state: Locked(std::sync::Mutex::new(state)),
            store,
            terminal_orders,
            rules,
            clock,
            dirty: AtomicBool::new(false),
            chain_time_ms: AtomicU64::new(0),
            metrics: SimMetrics::default(),
        };
        sim.publish_gauges();
        sim
    }

    // ---- reads ------------------------------------------------------------

    /// The state under its lock (an adapter's raw read; the verbs are the
    /// doors that keep the engine's disciplines).
    pub fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, SimState>> {
        self.state.lock()
    }

    /// The wall clock now (the adapter's, handed in).
    pub fn now(&self) -> u64 {
        (self.clock)()
    }

    /// The venue's rules (the account math and the API read them from here).
    pub fn rules(&self) -> &rules::Rules {
        &self.rules
    }

    /// The coin's internal resting book: every unfilled Gtc/Alo order for the
    /// coin as `(side, px, remaining sz)`. The served book must carry these —
    /// the real venue's `l2Book` shows every participant's resting orders,
    /// and a book without them lets a taker believe liquidity is thinner
    /// than it is (and never shows the spread a maker is quoting into).
    /// Fired triggers and Ioc orders are never here: an Ioc never rests, a
    /// fired trigger is an executable order the tick resolves.
    pub fn resting_book(&self, coin: &str) -> Vec<(crate::engine::order::Side, Decimal, Decimal)> {
        // Infallible on purpose: market data must never fail because the
        // state lock is contended or poisoned — a momentary empty participant
        // book is the honest degradation, an error frame is not.
        match self.state.lock() {
            Ok(state) => state
                .resting
                .values()
                .filter(|o| o.coin == coin && o.trigger.is_none())
                .map(|o| (o.side, o.px, o.sz))
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    /// The account, or `None` when it was never touched (the caller passes
    /// the read through to the real venue).
    pub fn account(&self, address: impl Into<AccountId>) -> Result<Option<Account>> {
        let address: AccountId = address.into();
        self.with_state(|state| Ok(state.accounts.get(&address).cloned()))
    }


    /// Every coin the sim currently holds a position on or rests an order
    /// for: the tick keeps these coins' books wanted so a used market never
    /// idles stale.
    pub fn held_coins(&self) -> Result<Vec<String>> {
        self.with_state(|state| {
            let mut coins: std::collections::BTreeSet<String> = state
                .resting
                .values()
                .map(|order| order.coin.clone())
                .collect();
            for account in state.accounts.values() {
                coins.extend(
                    account
                        .positions
                        .iter()
                        .filter(|(_, p)| !p.szi.is_zero())
                        .map(|(coin, _)| coin.clone()),
                );
            }
            Ok(coins.into_iter().collect())
        })
    }

    /// The funding a restart may have missed: the oldest time an account
    /// holding a position was last funded to, and the coins held (`None`
    /// with no position). The venue reads its paid rates back from there
    /// before its tick charges the boundaries crossed (`PricePlane::
    /// put_paid_rates`).
    pub fn funding_gap(&self) -> Result<Option<(u64, Vec<String>)>> {
        self.with_state(|state| {
            let mut from: Option<u64> = None;
            let mut coins: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
            for account in state.accounts.values() {
                let held: Vec<&String> = account.positions.iter().filter(|(_, p)| !p.szi.is_zero()).map(|(coin, _)| coin).collect();
                if held.is_empty() {
                    continue;
                }
                coins.extend(held.into_iter().cloned());
                for ledger in account.perps.values() {
                    from = Some(from.map_or(ledger.funded_at_ms, |f| f.min(ledger.funded_at_ms)));
                }
            }
            Ok(from.map(|from| (from, coins.into_iter().collect())))
        })
    }

    /// The scenario clock's offset from wall time, in milliseconds.
    ///
    /// Scenario time ([`Self::clock`]) drives funding boundaries and liquidation
    /// evaluation. The offset is set by `/control/advance` and must be
    /// **readable and settable** on its own: measured 2026-11-22, a persisted
    /// +1,991,000 ms jump (33 min 11 s) left every funding boundary firing 33
    /// minutes early, and the only way back was `/control/reset` — which blanks
    /// every account. An unobservable, irreversible scenario fact is a trap.
    pub fn clock_offset(&self) -> Result<i64> {
        self.with_state(|state| Ok(state.clock_offset_ms))
    }

    /// Set (not add) the scenario clock's offset from wall time, persisted.
    /// A jump forward is charged by the next tick like any other boundary
    /// crossing; a jump back cannot re-charge (the accrual stamp is absolute).
    pub fn set_clock_offset(&self, offset_ms: i64) -> Result<i64> {
        self.with_state(|state| {
            state.clock_offset_ms = offset_ms;
            Ok(offset_ms)
        })?;
        self.save()?;
        Ok(offset_ms)
    }

    /// The instant an order or fill event happens now: the sim clock at the
    /// wall clock's now. Every order row and every fill reads this one clock
    /// (QA #25); never call it inside a state closure (`clock` takes the same
    /// lock).
    pub fn event_ms(&self) -> Result<u64> {
        self.clock(self.now())
    }

    /// The sim clock (ms) at wall time `now_ms`.
    pub fn clock(&self, now_ms: u64) -> Result<u64> {
        let offset = self.with_state(|state| Ok(state.clock_offset_ms))?;
        Ok((now_ms as i64 + offset).max(0) as u64)
    }

    /// Observe the venue chain's head timestamp (the bridge calls this per
    /// pass; a no-op when V is not configured).
    pub fn observe_chain_time(&self, ms: u64) {
        self.chain_time_ms.store(ms, Ordering::Relaxed);
    }

    /// The `time` a venue read serves: **wall clock**, the read's freshness.
    ///
    /// Scenario time is [`Self::clock`] and stays internal (funding steps,
    /// liquidation evaluation, order matching). Leaking the scenario offset
    /// into the wire's `time` future-stamps every observation; the consumer's ≤6 s
    /// gate then correctly refuses it and the position goes blind (measured
    /// 2026-11-08: `advance 3600` blinded the unified HF for half an hour).
    /// A freshness field must describe when the read was observed, not when
    /// the scenario says it happened.
    pub fn served_time(wall_ms: u64) -> u64 {
        wall_ms
    }

    /// The scenario epoch counter (`reset` returns it to callers; `dry_run`
    /// reads it without mutating).
    pub fn epoch(&self) -> Result<u64> {
        self.with_state(|state| Ok(state.epoch))
    }

    /// The state lock is poisoned (a panic happened mid-update): every
    /// account path refuses until a restart — health/readiness must say so.
    pub fn is_poisoned(&self) -> bool {
        self.state.lock().is_err()
    }

    // ---- scenario mutations ----------------------------------------------

    /// `deal`: mint funds into the account (perp wallet or spot token).
    /// Absolute-additive: it raises the balance by `amount` (the harness's
    /// `add_erc20` semantics; draining is `amount` negative or a `set_account`
    /// seed).
    /// The account plane's one write door: lock the state and run `f` on the
    /// account, creating it on first touch. Two disciplines ride here — read
    /// the clock *before* calling (`clock()` locks the same mutex, and a std
    /// mutex is not reentrant), and mark the state dirty *after* (the guard
    /// drops when this returns: `touch` for a batched writer, `mark_dirty` to
    /// persist now). A debit never creates: it reads through `get_mut`.
    pub fn with_account<T>(
        &self,
        address: impl Into<AccountId>,
        f: impl FnOnce(&mut Account) -> Result<T>,
    ) -> Result<T> {
        let address: AccountId = address.into();
        let mut state = self.state.lock()?;
        let cash = self.rules.cash;
        f(state.accounts.entry(address).or_insert_with(|| Account { cash, ..Account::default() }))
    }

    /// Run one critical section against the sim's state — the raw door, for
    /// the state that is not one account (orders, cooldowns, marks, nonces).
    /// The guard lives for the closure only; the account verbs
    /// (`with_account`, `with_account_now`) are the account-plane doors, and
    /// `mark_dirty`/`touch` stay at the call sites (the bridge saves per
    /// block, not per write).
    pub fn with_state<T>(&self, f: impl FnOnce(&mut SimState) -> Result<T>) -> Result<T> {
        let mut state = self.state.lock()?;
        f(&mut state)
    }

    /// Mutate one account at the venue's clock, funding accrued to it first:
    /// the venue settles funding at the trade (on the *pre-fill* size), so
    /// every value-changing path uses this. `with_account` is the raw form for
    /// paths that must not touch funding (baseline stamps, control-plane
    /// patches).
    ///
    /// A unified account leaves at its one balance: the funding payment and
    /// whatever `f` realized (pnl, fees, a released margin) settle into the
    /// collateral token's spot balance ([`Account::settle_unified`]), any
    /// other at whole micro-dollars per dex ([`Account::settle`]) — also
    /// when `f` refused, because the funding accrued before it stands.
    pub fn with_account_now<T>(
        &self,
        address: impl Into<AccountId>,
        feed: &dyn Market,
        f: impl FnOnce(&mut Account) -> Result<T>,
    ) -> Result<T> {
        let address: AccountId = address.into();
        let clock = self.clock(self.now())?;
        self.with_account(address, |account| {
            funding::accrue_funding(account, feed, clock, self.rules.funding.interval_ms())?;
            let out = f(account);
            account.settle(feed)?;
            out
        })
    }

    /// One account's mutation, then the dirty flag: the account verbs' shared
    /// tail (`with_account` + `touch`). The conditional paths (a refused
    /// transfer) touch themselves, and `mark_dirty` is the durable writer's
    /// flag — this is the plain mutation.
    pub fn mutate_account(
        &self,
        address: impl Into<AccountId>,
        f: impl FnOnce(&mut Account) -> Result<()>,
    ) -> Result<()> {
        let address: AccountId = address.into();
        self.with_account(address, f)?;
        self.touch();
        Ok(())
    }

    /// One state mutation, then the durable save: the writer's shared tail
    /// (`with_state` + `mark_dirty`). `touch` is the batched flag; this one
    /// saves, for the verbs whose write must survive the call.
    pub fn mutate_state<T>(&self, f: impl FnOnce(&mut SimState) -> Result<T>) -> Result<T> {
        let out = self.with_state(f)?;
        self.mark_dirty()?;
        Ok(out)
    }



    /// Clear one account entirely: the control fixture, its balances and its
    /// positions. This is the explicit recovery door for a scenario write that
    /// must not survive into the next measurement; it is destructive by design
    /// and the route requires `{"confirm":"clear_account"}`.
    pub fn clear_account(&self, address: impl Into<AccountId>) -> Result<bool> {
        let address: AccountId = address.into();
        let removed = self.with_state(|state| Ok(state.accounts.remove(&address).is_some()))?;
        if removed {
            tracing::warn!(account = %address, "control: account cleared (fixture and balances removed)");
            self.mark_dirty()?;
        }
        Ok(removed)
    }



    // ---- the Core↔EVM bridge's effects -----------------------------------









    /// Set the account's abstraction mode (CoreWriter action 16, and the signed
    /// `userSetAbstraction` / `agentSetAbstraction`). Portfolio margin is
    /// refused by name (see `account::refuse_unmodeled_mode`). Switching to
    /// `unifiedAccount` merges the perp ledgers into spot first
    /// ([`Account::fold_ledgers_into_spot`]); `feed` names each dex's
    /// collateral token.
    pub fn set_mode(
        &self,
        address: impl Into<AccountId>,
        mode: AccountMode,
        feed: &dyn Market,
    ) -> Result<()> {
        let address: AccountId = address.into();
        account::refuse_unmodeled_mode(mode)?;
        self.mutate_account(address, |account| {
            // The switch to unified is a one-way merge of the perp ledgers into
            // spot (the venue's behavior); switching back splits nothing.
            if mode == AccountMode::UnifiedAccount
                && account.mode != AccountMode::UnifiedAccount
            {
                account.fold_ledgers_into_spot(feed)?;
            }
            account.mode = mode;
            Ok(())
        })
    }

    /// `reset`: blank the scenario, bump the epoch.
    ///
    /// A reset is an **epoch boundary**, not just an account wipe. Leaving the
    /// resting book, terminal history, nonces, cooldowns or previous marks
    /// behind makes the new epoch inherit orders and replay fences from the
    /// old one. A chain boundary's cursor is not the engine's (the venue's
    /// store keeps it beside the engine's state): a reset leaves it, since
    /// clearing it would re-scan, and possibly re-credit, the boundary's
    /// history.
    pub fn reset(&self) -> Result<u64> {
        let epoch = self.with_state(|state| {
            let accounts = state.accounts.len();
            let resting = state.resting.len();
            state.accounts.clear();
            state.resting.clear();
            state.terminal.clear();
            state.nonces.clear();
            state.scheduled_cancels.clear();
            state.liq_cooldown_until.clear();
            state.waterfall_retry_after.clear();
            state.prev_marks.clear();
            state.activated.clear();
            state.activation_owed.clear();
            state.transfer_ledger.clear();
            state.next_oid = 0;
            state.clock_offset_ms = 0;
            state.epoch += 1;
            tracing::info!(
                epoch = state.epoch,
                accounts,
                resting,
                "control: reset blanked the scenario (the chain cursor is the boundary's: retained)"
            );
            Ok(state.epoch)
        })?;
        self.save()?;
        Ok(epoch)
    }

    /// `advance`: script a clock jump (`seconds`) with `blocks` liquidation
    /// checks inside it — the deterministic complement to self-advance. A
    /// zero check count is refused: silently running one would change the
    /// scenario's cadence behind the caller's back.
    pub fn advance(
        &self,
        feed: &dyn Market,
        seconds: u64,
        blocks: u64,
    ) -> Result<AdvanceOutcome> {
        if blocks == 0 {
            return Err(Error::bad_request(
                "advance n must be at least 1 (it names the liquidation checks)",
            ));
        }
        let jump_ms = seconds.saturating_mul(1_000);
        self.with_state(|state| {
            state.clock_offset_ms = state.clock_offset_ms.saturating_add(jump_ms as i64);
            Ok(())
        })?;
        let now = self.now();
        let mut liquidations = Vec::new();
        for _ in 0..blocks {
            self.accrue_all(feed, now)?;
            liquidations.extend(self.check_all(feed, now)?);
        }
        self.save()?;
        self.metrics.advances_total.fetch_add(1, Ordering::Relaxed);
        Ok(AdvanceOutcome {
            advanced_ms: jump_ms,
            blocks,
            liquidations,
        })
    }

    // ---- the automaton ----------------------------------------------------

    /// The addresses with Core account state (the bridge's pre-block set for
    /// the docs' CoreWriter pre-existence rule).
    pub fn account_addresses(&self) -> Result<std::collections::HashSet<AccountId>> {
        Ok(self.state.lock()?.accounts.keys().copied().collect())
    }

    /// `updateIsolatedMargin` (docs): move USDC between the perp balance and
    /// the position's isolated margin (`ntli` is 6-decimal, signed). On a
    /// *strict isolated* asset the margin cannot be removed (docs) — a
    /// negative `ntli` is refused by name (the venue's own string for this is
    /// not published).
    pub fn update_isolated_margin(
        &self,
        address: impl Into<AccountId>,
        coin: &str,
        ntli: i64,
        feed: &dyn Market,
    ) -> Result<()> {
        let address: AccountId = address.into();
        let meta = feed.registry_for_coin(coin);
        let dex = crate::scope::scope_of(coin);
        let delta = Decimal::from(ntli) / Decimal::from(1_000_000);
        if delta < Decimal::ZERO && account::strict_isolated(coin, meta.as_ref()) {
            return Err(Error::bad_request(
                "Strict isolated margin cannot be removed.",
            ));
        }
        self.with_account(address, |account| {
            let Some(p) = account.positions.get_mut(coin) else {
                return Err(Error::bad_request(format!(
                    "no {coin} position to margin (the docs' `updateIsolatedMargin` targets a position)"
                )));
            };
            let next = account::add(p.isolated_margin, delta, account::ISOLATED_MARGIN)?;
            if next < Decimal::ZERO {
                return Err(Error::bad_request(
                    "isolated margin cannot go below zero",
                ));
            }
            // The docs' transfer rule (margining): "Unrealized pnl can be
            // withdrawn from isolated positions or cross account, but only if
            // the remaining margin is at least 10% of the total notional
            // position value ... transfer_margin_required =
            // max(initial_margin_required, 0.1 * total_position_value)" — and
            // "transferring" includes isolated margin transfers.
            if delta < Decimal::ZERO {
                let mark = feed.mark(coin).ok_or(Error::Warming)?;
                let required = account::transfer_floor(&self.rules.transfer, p, mark)?;
                if next < required {
                    return Err(Error::bad_request(format!(
                        "Isolated margin transfer would leave {next} below the required                          {required} (the initial margin or 10% of the position's notional;                          docs: margining)"
                    )));
                }
            }
            account::credit_ledger(&mut account.perps, dex, (-delta, account.cash), "isolated margin move")?;
            p.isolated_margin = next;
            p.leverage = MarginMode::Isolated;
            if !next.is_zero() {
                p.margin_used = next;
            }
            Ok(())
        })
    }


    pub fn save_if_dirty(&self) -> Result<Flushed> {
        if !self.dirty.swap(false, Ordering::Relaxed) {
            return Ok(Flushed::Clean);
        }
        self.save()?;
        Ok(Flushed::Written)
    }

    pub fn save(&self) -> Result<()> {
        let Some(store) = &self.store else {
            self.dirty.store(false, Ordering::Relaxed);
            return Ok(());
        };
        let snapshot = self.with_state(|state| Ok(state.clone()))?;
        store(&snapshot)?;
        self.dirty.store(false, Ordering::Relaxed);
        self.publish_gauges();
        Ok(())
    }

    /// Mark the state dirty without saving: the bridge applies a block's
    /// effects and the cursor together, then saves once — a crash mid-block
    /// loses both (re-scan) rather than saving a half-applied block.
    pub fn mark_dirty(&self) -> Result<()> {
        self.dirty.store(true, Ordering::Relaxed);
        self.save()
    }

    pub fn touch(&self) {
        self.dirty.store(true, Ordering::Relaxed);
    }

    pub fn publish_gauges(&self) {
        if let Ok((accounts, epoch)) =
            self.with_state(|state| Ok((state.accounts.len() as u64, state.epoch)))
        {
            self.metrics.accounts.store(accounts, Ordering::Relaxed);
            self.metrics.epoch.store(epoch, Ordering::Relaxed);
        }
    }
}

/// What `advance` moved.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdvanceOutcome {
    pub advanced_ms: u64,
    pub blocks: u64,
    pub liquidations: Vec<Liquidation>,
}

/// First touch of an account establishes its funding baseline (an account
/// created by the bridge must not inherit funding from the epoch's start).
pub fn stamp_funding_baseline(account: &mut Account, clock: u64) {
    for dex in account.dexs_with_activity() {
        let ledger = account.ledger_mut(&dex);
        if ledger.funded_at_ms == 0 {
            ledger.funded_at_ms = clock;
        }
    }
}
