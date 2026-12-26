//! The Lighter venue: the market core's engine under Lighter's rules, over
//! the venue's market, beside the state Lighter keeps around it
//! ([`crate::state`]). Accounts are the engine's `AccountId::Index`; an
//! account exists once a deposit has reached it (`ZkLighter.deposit` creates
//! the account of a new L1 address: lighter-contracts
//! `AdditionalZkLighter.sol`), and Lighter's LLP is the takeover vault and
//! the liquidation fee's recipient. On mainnet the LLP is account
//! 281474976710654 (`account?by=index` names it "Lighter Liquidity Provider
//! (LLP)", a public pool holding $74M on 2026-12-05; a market's
//! `insurance_fund_account_index` is it or nil); account 1 is only the
//! insurance fund's operator (`INSURANCE_FUND_OPERATOR_ACCOUNT_INDEX`). The
//! deployment names it and seeds its collateral once: a takeover is refused
//! whenever the LLP would fall below its initial margin, so an empty LLP
//! would refuse every one.
use crate::error::{Error, Result, ACCOUNT_NOT_FOUND};
use crate::listing::USDC_DECIMALS;
use crate::market::LighterMarket;
use crate::state::{AccountRow, LighterState, Withdrawal};
use alloy_primitives::Address;
use diorama_devnet::venue_store::{open_engine, ChainCursor, Engine};
use diorama_market::engine::Sim;
use diorama_market::id::AccountId;
use rust_decimal::Decimal;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

const STATE: &str = "lighter venue state";

/// The venue's deployment figures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// The LLP's account index.
    pub llp: u64,
    /// How long a secure withdrawal waits before it is claimable on L1 (ms)
    /// while the real venue's own delay has never been read
    /// ([`Venue::withdrawal_delay_ms`]).
    pub withdrawal_delay_ms: u64,
    /// The engine's bound on its terminal-order history.
    pub terminal_orders: usize,
    /// Whether and at which chain id signatures are verified.
    pub signatures: Signatures,
    /// The venue's published limits, enforced on the mirror's own clients
    /// (`crate::enforce`): the unit's `[venue.adapter.limits]`.
    pub served: diorama_market::meter::UpstreamLimits,
}

/// How the venue checks what its clients sign (`crate::signature`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Signatures {
    /// Whether `sendTx` verifies a transaction's signature against the key
    /// the account registered, a registration's L1 signature against its
    /// owner, and whether the private reads require a valid auth token. On
    /// by default: the mirror refuses what the venue refuses. Off is the
    /// harness's keyless shape, which no real client can rely on.
    pub verify: bool,
    /// The chain id a transaction is signed for (Lighter mainnet: 304).
    pub chain_id: u32,
}

impl Signatures {
    /// Lighter mainnet's chain id.
    pub const MAINNET: u32 = 304;

    /// Verified at mainnet's chain id.
    #[must_use]
    pub fn verified() -> Self {
        Self {
            verify: true,
            chain_id: Self::MAINNET,
        }
    }

    /// Not verified (the harness's keyless shape).
    #[must_use]
    pub fn unverified() -> Self {
        Self {
            verify: false,
            chain_id: Self::MAINNET,
        }
    }
}

/// The venue (see the module docs).
pub struct Venue {
    pub market: Arc<LighterMarket>,
    pub sim: Sim,
    /// The Ethereum gateway's scan cursor, saved with the engine.
    pub cursor: Arc<ChainCursor>,
    state: Mutex<LighterState>,
    store: Option<Store>,
    pub settings: Settings,
    /// The venue websocket's sessions, closed with 1001 when the venue stops
    /// (`diorama_follow::serve::Sessions`).
    pub sessions: diorama_follow::serve::Sessions,
    /// The deployment's request and message budgets (`crate::enforce`).
    pub enforcer: crate::enforce::Enforcer,
}

/// Where `lighter.json` is written, and in what order. The state's lock is
/// held only while a change is made and its bytes encoded; the disk write
/// (temp file, fsync, rename, directory fsync) runs after the lock is
/// released, under `written`, its own lock. A write whose snapshot is older
/// than one already written is skipped: the newer file holds its change.
/// Measured why, 26 Dec 2026 01:48:05-01:48:33Z on the mirror: with the
/// state's lock held across that write, a 27.3 s save under the host's IO
/// pressure stopped every route, `/healthz` included (each worker thread
/// waited on the lock), until the save returned.
struct Store {
    path: PathBuf,
    /// The sequence of the last snapshot taken (under the state's lock).
    taken: std::sync::atomic::AtomicU64,
    /// The sequence of the last snapshot written; held across the write.
    written: Mutex<u64>,
}

impl Store {
    fn new(path: PathBuf) -> Self {
        Self { path, taken: std::sync::atomic::AtomicU64::new(0), written: Mutex::new(0) }
    }

    /// The next snapshot's sequence; called under the state's lock, so the
    /// sequences follow the order of the changes.
    fn take(&self) -> u64 {
        self.taken.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
    }

    /// Write snapshot `seq` durably unless a newer one already is. The wait
    /// for the writer's lock and the write both run off the runtime's
    /// worker (`diorama_config::boot::off_worker`).
    fn write(&self, seq: u64, bytes: &[u8]) -> Result<()> {
        diorama_config::boot::off_worker(|| {
            let mut written = self.written.lock().unwrap_or_else(PoisonError::into_inner);
            if *written >= seq {
                return Ok(());
            }
            diorama_devnet::store::save_bytes(&self.path, bytes, STATE)?;
            *written = seq;
            Ok(())
        })
    }
}

/// `lighter.json`'s key for the gateway's cursor before the engine's file
/// carried it: no file since epoch a7def46 holds it (audit X4 item 9).
const RETIRED: diorama_devnet::store::Retired = diorama_devnet::store::Retired {
    keys: &["gateway_block"],
    since: "the cursor moved into the engine's file (epoch a7def46 wrote none)",
};

impl Venue {
    /// The venue resuming `dir`'s files: `lighter.json` (its own state) and
    /// `lighter-sim.json` (the engine with the gateway's cursor,
    /// `diorama_devnet::venue_store`).
    pub fn load(dir: &Path, market: Arc<LighterMarket>, settings: Settings) -> Result<Self> {
        let path = dir.join("lighter.json");
        let state = diorama_devnet::store::load_current::<LighterState>(&path, STATE, RETIRED)?.unwrap_or_default();
        let rules = crate::rules::rules(AccountId::Index(settings.llp));
        let engine = open_engine(Some(dir.join("lighter-sim.json")), (settings.terminal_orders, rules), crate::now_ms, |_| {})?;
        let venue = Self::with_engine(market, engine, (state, Some(path)), settings);
        venue.backfill_withdrawals()?;
        Ok(venue)
    }

    /// A venue that persists nothing.
    pub fn memory(market: Arc<LighterMarket>, settings: Settings) -> Result<Self> {
        let rules = crate::rules::rules(AccountId::Index(settings.llp));
        let engine = open_engine(None, (settings.terminal_orders, rules), crate::now_ms, |_| {})?;
        Ok(Self::with_engine(market, engine, (LighterState::default(), None), settings))
    }

    fn with_engine(market: Arc<LighterMarket>, engine: Engine, (state, store): (LighterState, Option<PathBuf>), settings: Settings) -> Self {
        Self {
            market,
            sim: engine.sim,
            cursor: engine.cursor,
            state: Mutex::new(state),
            store: store.map(Store::new),
            enforcer: crate::enforce::Enforcer::new(settings.served),
            settings,
            sessions: diorama_follow::serve::Sessions::default(),
        }
    }

    /// How long a secure withdrawal requested now waits before it is
    /// claimable on L1 (ms): the real venue's `withdrawalDelay` as last read,
    /// else the deployment's recorded value.
    #[must_use]
    pub fn withdrawal_delay_ms(&self) -> u64 {
        self.read_state(|s| s.withdrawal_delay)
            .map_or(self.settings.withdrawal_delay_ms, |read| read.seconds.saturating_mul(1000))
    }

    /// Where the delay in force comes from, for the boot line: the last read
    /// of the venue and when, or the deployment's recorded value.
    #[must_use]
    pub fn withdrawal_delay_source(&self) -> String {
        match self.read_state(|s| s.withdrawal_delay) {
            Some(read) => format!("the venue's, read at {} ms", read.read_at_ms),
            None => "the deployment's recorded value, until the venue's own is read".to_string(),
        }
    }

    /// Keep `seconds`, the real venue's `withdrawalDelay` read at `now`, as
    /// the delay in force (persisted). A change is an info line.
    pub fn read_withdrawal_delay(&self, seconds: u64, now: u64) -> Result<()> {
        let was = self.withdrawal_delay_ms() / 1000;
        self.with_state(|s| {
            s.withdrawal_delay = Some(crate::state::DelayRead { seconds, read_at_ms: now });
            Ok(())
        })?;
        if was == seconds {
            tracing::debug!(seconds, "lighter: withdrawal delay read from the venue, unchanged");
        } else {
            tracing::info!(seconds, was, "lighter: withdrawal delay now the venue's");
        }
        Ok(())
    }

    /// Read the state.
    pub fn read_state<T>(&self, read: impl FnOnce(&LighterState) -> T) -> T {
        read(&self.state.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Change the state and persist it (nothing is written when the change
    /// fails). It returns once the change is durable; the state's lock is
    /// held only for the change and its encoding, never across the disk
    /// ([`Store`]), so no reader waits on a save.
    pub fn with_state<T>(&self, change: impl FnOnce(&mut LighterState) -> Result<T>) -> Result<T> {
        let (out, snapshot) = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let out = change(&mut state)?;
            let snapshot = match &self.store {
                Some(store) => Some((store.take(), diorama_devnet::store::encode(&*state, STATE)?)),
                None => None,
            };
            (out, snapshot)
        };
        if let (Some(store), Some((seq, bytes))) = (&self.store, snapshot) {
            store.write(seq, &bytes)?;
        }
        Ok(out)
    }

    /// The account row of `index`, or Lighter's refusal.
    pub fn account_row(&self, index: u64) -> Result<AccountRow> {
        self.read_state(|s| s.accounts.get(&index).copied())
            .ok_or_else(|| Error::rejected(ACCOUNT_NOT_FOUND))
    }

    /// The deposit `id` (its log) reached account `index`, owned by
    /// `l1_address`: the account exists from now on, `amount` (USDC's
    /// exchange units, 10⁻⁶) is its collateral, and the account's deposit
    /// history holds it (`crate::history`). `None`: the log was already
    /// credited.
    pub fn deposit(&self, id: &str, owner: (u64, Address), amount: u128) -> Result<Option<Decimal>> {
        let credited = self.credit(id, owner, amount)?;
        if let Some(usdc) = credited {
            self.record_transfer(owner.0, crate::now_ms(), &crate::history::deposit_row(id, usdc))?;
        }
        Ok(credited)
    }

    /// Credit the deposit `id` once (see [`Self::deposit`]), with no history
    /// row: the LLP's seed is the deployment's, no deposit of a user's.
    fn credit(&self, id: &str, (index, l1_address): (u64, Address), amount: u128) -> Result<Option<Decimal>> {
        let usdc = usdc(amount)?;
        let now = crate::now_ms();
        let fresh = self.with_state(|s| {
            if !s.credit_once(id) {
                return Ok(false);
            }
            s.accounts.entry(index).or_insert(AccountRow {
                l1_address,
                created_at: now,
            });
            Ok(true)
        })?;
        if !fresh {
            return Ok(None);
        }
        self.sim
            .with_account(AccountId::Index(index), |a| a.credit_perp("", usdc, "lighter deposit"))?;
        self.sim.mark_dirty()?;
        Ok(Some(usdc))
    }

    /// The secure withdrawals whose batch has passed at `now` and are not
    /// yet credited on L1.
    #[must_use]
    pub fn due_withdrawals(&self, now: u64) -> Vec<Withdrawal> {
        self.read_state(|s| {
            s.withdrawals
                .iter()
                .filter(|w| !w.credited && w.claimable_at_ms <= now)
                .cloned()
                .collect()
        })
    }

    /// The withdrawal of `tx_hash` is credited on L1.
    pub fn credited(&self, tx_hash: &str) -> Result<()> {
        self.with_state(|s| {
            for w in s.withdrawals.iter_mut().filter(|w| w.tx_hash == tx_hash) {
                w.credited = true;
            }
            Ok(())
        })
    }

    /// Seed the LLP with `usdc` of collateral (USDC units) the first time
    /// the venue runs: once its account exists, nothing is added.
    pub fn seed_llp(&self, usdc: u64) -> Result<Option<Decimal>> {
        let amount = u128::from(usdc).saturating_mul(10u128.pow(USDC_DECIMALS));
        let llp = self.settings.llp;
        if self.read_state(|s| s.accounts.contains_key(&llp)) {
            return Ok(None);
        }
        self.credit("seed:llp", (llp, Address::ZERO), amount)
    }

    /// Append `delta` to `account`'s transfer ledger at `time_ms`, in the
    /// engine's state (persisted with the move it records).
    pub fn record_transfer(&self, account: u64, time_ms: u64, delta: &serde_json::Value) -> Result<()> {
        self.sim.with_state(|state| {
            state.record_transfer(&[AccountId::Index(account)], time_ms, delta);
            Ok(())
        })?;
        self.sim.mark_dirty()?;
        Ok(())
    }

    /// `account`'s transfer rows, oldest first (none for an unknown one).
    pub fn transfer_rows(&self, account: u64) -> Result<Vec<diorama_market::engine::LedgerUpdate>> {
        Ok(self.sim.lock_state()?.transfer_rows(AccountId::Index(account), (0, None)).unwrap_or_default())
    }

    /// Whether the withdrawal `l2_tx_hash` requested is paid into its owner's
    /// pending balance on L1 (claimable).
    #[must_use]
    pub fn paid(&self, l2_tx_hash: &str) -> bool {
        self.read_state(|s| s.withdrawals.iter().any(|w| w.tx_hash == l2_tx_hash && w.credited))
    }

    /// Whether accounts `a` and `b` share their L1 owner (a master and its
    /// sub-accounts).
    #[must_use]
    pub fn same_owner(&self, a: u64, b: u64) -> bool {
        self.read_state(|s| match (s.accounts.get(&a), s.accounts.get(&b)) {
            (Some(x), Some(y)) => x.l1_address == y.l1_address,
            _ => false,
        })
    }

    /// Give every secure withdrawal the state holds and the history does not
    /// (one executed before the history existed) its row, at the time its
    /// transaction executed. Idempotent: a withdrawal with a row is skipped.
    fn backfill_withdrawals(&self) -> Result<()> {
        let mut missing: Vec<(u64, u64, String, Decimal)> = Vec::new();
        for w in self.read_state(|s| s.withdrawals.clone()) {
            if crate::history::has_withdrawal(&self.transfer_rows(w.account_index)?, &w.tx_hash) {
                continue;
            }
            let at = self.read_state(|s| s.txs.get(&w.tx_hash).map(|tx| tx.at_ms)).unwrap_or(w.claimable_at_ms);
            missing.push((at, w.account_index, w.tx_hash.clone(), usdc(u128::from(w.amount))?));
        }
        missing.sort();
        for (at, account, l2, amount) in &missing {
            self.record_transfer(*account, *at, &crate::history::withdraw_row(l2, *amount))?;
        }
        if !missing.is_empty() {
            tracing::info!(withdrawals = missing.len(), "lighter: secure withdrawals executed before the history existed given their rows");
            self.sim.save()?;
        }
        Ok(())
    }

    /// Give the credited deposit of log `id` its history row at `time_ms`
    /// when it has none (one credited before the history existed; the
    /// gateway reads it back from its L1 log). `false`: not credited here, or
    /// already in the history.
    pub fn backfill_deposit(&self, id: &str, account: u64, amount: u128, time_ms: u64) -> Result<bool> {
        let credited = self.read_state(|s| s.deposits.iter().any(|seen| seen == id));
        if !credited || crate::history::has_deposit(&self.transfer_rows(account)?, id) {
            return Ok(false);
        }
        self.record_transfer(account, time_ms, &crate::history::deposit_row(id, usdc(amount)?))?;
        Ok(true)
    }

    /// The engine's self-advance: funding, liquidations, triggers.
    pub fn tick(&self) -> Result<()> {
        self.sim.evaluate(&*self.market)?;
        Ok(())
    }
}

/// An amount of USDC's exchange units as USDC.
pub fn usdc(amount: u128) -> Result<Decimal> {
    let units = i128::try_from(amount)
        .ok()
        .and_then(|units| Decimal::try_from_i128_with_scale(units, USDC_DECIMALS).ok())
        .ok_or(diorama_market::Error::Overflow { what: "USDC amount" })?;
    Ok(units.normalize())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A venue quoting ETH at 100 with a deep book at 99.9 / 100.1, in the
    /// harness's keyless shape (signatures not verified: these tests hold
    /// other laws).
    pub(crate) fn venue() -> Venue {
        venue_with(Signatures::unverified())
    }

    /// The same venue, signatures as `signatures`.
    pub(crate) fn venue_with(signatures: Signatures) -> Venue {
        let market = Arc::new(LighterMarket::memory(vec!["ETH".to_string()]));
        market.put_listing(crate::listing::tests::listing());
        quote(&market, "100");
        Venue::memory(market, settings(signatures)).unwrap()
    }

    /// The tests' deployment figures, signatures as `signatures`.
    pub(crate) fn settings(signatures: Signatures) -> Settings {
        Settings {
            llp: 1,
            withdrawal_delay_ms: 60_000,
            terminal_orders: 1024,
            signatures,
            served: crate::follow::unit_limits(),
        }
    }

    /// Quote ETH at `px`, the book 0.1 either side, deep.
    pub(crate) fn quote(market: &LighterMarket, px: &str) {
        use diorama_market::book::{Book, Level};
        use diorama_market::market::Market;
        use diorama_market::plane::Quote;
        let px: Decimal = px.parse().unwrap();
        let now = crate::now_ms();
        market
            .plane()
            .put_quote("ETH", Quote { mark: px, oracle: px, funding: Decimal::ZERO }, now);
        let tenth = Decimal::new(1, 1);
        let level = |px: Decimal| Level { px, sz: Decimal::from(1_000_000), n: 1 };
        let book = Book {
            coin: "ETH".into(),
            time: now,
            levels: [vec![level(px - tenth)], vec![level(px + tenth)]],
            spread: None,
            clocks: None,
        };
        market.plane().put_book(book, now);
    }

    /// Law (audit X4 item 9: `lighter.json`'s `gateway_block` is no longer
    /// read): a file still carrying it is refused by name, never resumed at
    /// cursor 0; today's file, written by the venue, resumes. Mutation: the
    /// deletion with no refusal loads it with the cursor at 0.
    #[test]
    fn a_lighter_file_with_the_old_cursor_key_is_refused_by_name() {
        let dir = std::env::temp_dir().join(format!("diorama-lighter-cursor-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let market = || Arc::new(LighterMarket::memory(vec!["ETH".to_string()]));
        let venue = Venue::load(&dir, market(), settings(Signatures::unverified())).unwrap();
        venue.cursor.set(777);
        venue.with_state(|_| Ok(())).unwrap();
        venue.sim.mark_dirty().unwrap();
        let resumed = Venue::load(&dir, market(), settings(Signatures::unverified())).unwrap();
        assert_eq!(resumed.cursor.get(), 777, "today's files resume");
        std::fs::write(dir.join("lighter.json"), r#"{"gateway_block": 777}"#).unwrap();
        let refused = Venue::load(&dir, market(), settings(Signatures::unverified())).map(|_| ()).unwrap_err();
        assert!(refused.to_string().contains("gateway_block"), "refused by name: {refused}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Law: before the venue's delay was ever read the deployment's recorded
    /// value is in force; once read, the venue's is, and a restart keeps it.
    #[test]
    fn the_venues_withdrawal_delay_is_kept_across_a_restart() {
        let dir = std::env::temp_dir().join(format!("diorama-lighter-delay-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let market = || Arc::new(LighterMarket::memory(vec!["ETH".to_string()]));
        let venue = Venue::load(&dir, market(), settings(Signatures::unverified())).unwrap();
        assert_eq!(venue.withdrawal_delay_ms(), 60_000, "the deployment's value until a read");
        venue.read_withdrawal_delay(1537, 7).unwrap();
        let resumed = Venue::load(&dir, market(), settings(Signatures::unverified())).unwrap();
        assert_eq!(resumed.withdrawal_delay_ms(), 1_537_000, "the venue's, kept");
        assert!(resumed.withdrawal_delay_source().contains("read at 7 ms"));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Law (the mirror's Lighter stall, 26 Dec 2026 01:48Z: 27.3 s with no
    /// answer while one save of `lighter.json` waited on the disk): a save
    /// that cannot reach the disk holds its caller and nobody else. Here the
    /// writer's lock is held (the disk standing still) while one thread
    /// changes the state; a read of the state from another thread answers at
    /// once, and the change is on disk once the writer goes on. Mutation:
    /// the state's lock held across the write (the old shape) makes the read
    /// wait for the whole stall.
    #[test]
    fn a_save_waiting_on_the_disk_does_not_hold_the_states_readers() {
        let dir = std::env::temp_dir().join(format!("diorama-lighter-stall-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let market = Arc::new(LighterMarket::memory(vec!["ETH".to_string()]));
        let venue = Arc::new(Venue::load(&dir, market, settings(Signatures::unverified())).unwrap());
        let disk = venue.store.as_ref().unwrap().written.lock().unwrap();
        let writer = {
            let venue = venue.clone();
            std::thread::spawn(move || venue.read_withdrawal_delay(1392, 7))
        };
        std::thread::sleep(std::time::Duration::from_millis(200));
        let (tx, rx) = std::sync::mpsc::channel();
        {
            let venue = venue.clone();
            std::thread::spawn(move || tx.send(venue.read_state(|s| s.withdrawal_delay.map(|d| d.seconds))).unwrap());
        }
        let read = rx.recv_timeout(std::time::Duration::from_millis(500));
        assert_eq!(read, Ok(Some(1392)), "a reader waited on the disk (or the change was not made)");
        assert!(!writer.is_finished(), "the change returned before it was durable");
        drop(disk);
        writer.join().unwrap().unwrap();
        let resumed = Venue::load(&dir, Arc::new(LighterMarket::memory(vec!["ETH".to_string()])), settings(Signatures::unverified())).unwrap();
        assert_eq!(resumed.withdrawal_delay_ms(), 1_392_000, "durable once the writer went on");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Law: two changes, each written, leave the newer on disk whatever order
    /// their writes take: a write older than the one on disk is skipped.
    #[test]
    fn an_older_snapshot_never_overwrites_a_newer_one() {
        let dir = std::env::temp_dir().join(format!("diorama-lighter-order-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::new(dir.join("lighter.json"));
        let (old, new) = (store.take(), store.take());
        store.write(new, br#"{"withdrawal_delay":{"seconds":2,"read_at_ms":2}}"#).unwrap();
        store.write(old, br#"{"withdrawal_delay":{"seconds":1,"read_at_ms":1}}"#).unwrap();
        let on_disk = std::fs::read_to_string(dir.join("lighter.json")).unwrap();
        assert!(on_disk.contains(r#""seconds":2"#), "{on_disk}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The LLP is seeded once: a restart over its existing account adds
    /// nothing.
    #[test]
    fn the_llp_is_seeded_once() {
        let venue = venue();
        assert_eq!(venue.seed_llp(1_000).unwrap(), Some(Decimal::from(1_000)));
        assert_eq!(venue.seed_llp(1_000).unwrap(), None);
        let llp = venue.sim.account(AccountId::Index(1)).unwrap().unwrap();
        assert_eq!(llp.perp_balance(""), Decimal::from(1_000));
    }

    /// A deposit creates the account of a new L1 address and credits it in
    /// USDC's exchange units, once per log; a second deposit keeps the owner.
    #[test]
    fn a_deposit_creates_the_account_and_credits_it() {
        let venue = venue();
        let owner = Address::repeat_byte(0x11);
        assert!(venue.account_row(700).is_err());
        assert_eq!(venue.deposit("a:0", (700, owner), 25_500_000).unwrap(), Some(Decimal::new(255, 1)));
        assert_eq!(venue.deposit("a:0", (700, owner), 25_500_000).unwrap(), None, "one log credits once");
        venue.deposit("b:1", (700, Address::repeat_byte(0x22)), 1_000_000).unwrap();
        assert_eq!(venue.account_row(700).unwrap().l1_address, owner);
        let account = venue.sim.account(AccountId::Index(700)).unwrap().unwrap();
        assert_eq!(account.perp_balance(""), Decimal::new(265, 1));
    }
}
