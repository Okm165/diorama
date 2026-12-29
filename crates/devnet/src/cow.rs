//! COW: what a mirror keeps fresh (the scope) and the one filter that skips
//! what the devnet already owns.
//!
//! The name is the OS analogy — the devnet's writes shadow the parent's the
//! way copy-on-write pages shadow a fork's; there is no page sharing here,
//! the mechanism is the shadow registry plus this filter.
//!
//! The scope is per-mirror data — the watched accounts (both mirrors) plus the
//! declared closures (the venue's polled rung) — while the filter is one
//! implementation over the shared currency (a BAL's changes). Account fields
//! shadow as one unit; storage shadows per slot; fixture addresses are
//! whole-account devnet-owned (the deploy is invisible to the scanner); a
//! contract configured `own_whole` is the devnet's whole once it writes any
//! of it ([`claim_whole`]).
use crate::closure::KeyClosure;
use crate::shadow::Shadow;
use alloy_eips::eip7928::{
    AccountChanges, BalanceChange, BlockAccessIndex, BlockAccessList, CodeChange, NonceChange,
    SlotChanges,
};
use alloy_primitives::{Address, U256};
use diorama_anvil::Key;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// What the mirror keeps fresh.
///
/// The mainnet profile watches whole accounts (every slot of a watched
/// account arrives through the BAL, so `accounts` is the whole set); the venue
/// cannot enumerate touched slots, so it watches accounts for the account
/// fields and a declared slot closure on top. Whole-account fixture ownership
/// is not here: it belongs to the shadow registry (marks without values).
#[derive(Debug, Clone, Default)]
pub struct WatchSet {
    pub accounts: HashSet<Address>,
    /// Declared slots (the venue's closures; on mainnet a keyed token's
    /// modelled holders' entries).
    pub slots: HashMap<Address, HashSet<U256>>,
    /// Keyed contracts (`holders = "watched"`): besides their declared slots,
    /// their plain words ([`plain_word`]) and their account fields follow.
    pub keyed: HashSet<Address>,
}

/// A contract's own word rather than a mapping entry: a slot below 2^64 (the
/// declared layout's fields), or a proxy's implementation or admin slot
/// (EIP-1967's, and the older zos ones USDC's proxy uses). A mapping entry is
/// a keccak hash and never this small.
#[must_use]
pub fn plain_word(slot: &U256) -> bool {
    const PROXY: [U256; 4] = [
        // EIP-1967 implementation, admin
        U256::from_be_bytes(alloy_primitives::hex!("360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc")),
        U256::from_be_bytes(alloy_primitives::hex!("b53127684a568b3173ae13b9f8a6016e243e63b6e8ee1178d6a717850b5d6103")),
        // zos (keccak("org.zeppelinos.proxy.implementation"), ".admin")
        U256::from_be_bytes(alloy_primitives::hex!("7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3")),
        U256::from_be_bytes(alloy_primitives::hex!("10d6a54a4754c8869d6886b5f5d7fbfa5b4522237ea5c60d11bc4e7a1ff9390b")),
    ];
    *slot < (U256::from(1u8) << 64) || PROXY.contains(slot)
}

/// Declare `slots` for `contract` (extend, never replace: a second
/// declaration adds): the one body the watch set and the venue's fixed
/// closures share — their maps differ in the value collection, not in the
/// rule.
pub fn declare_slots<C: Extend<U256> + Default>(
    map: &mut HashMap<Address, C>,
    contract: Address,
    slots: impl IntoIterator<Item = U256>,
) {
    map.entry(contract).or_default().extend(slots);
}

impl WatchSet {
    pub fn new(accounts: HashSet<Address>) -> Self {
        Self {
            accounts,
            slots: HashMap::new(),
            keyed: HashSet::new(),
        }
    }

    /// Key `contract` (`holders = "watched"`): its plain words, its account
    /// fields and `slots` follow; no other slot of it does.
    pub fn declare_keyed(&mut self, contract: Address, slots: impl IntoIterator<Item = U256>) {
        self.keyed.insert(contract);
        declare_slots(&mut self.slots, contract, slots);
    }

    /// The accounts whose fields follow, and whose logs are covered: those
    /// watched whole and the keyed ones.
    pub fn follows(&self, address: &Address) -> bool {
        self.accounts.contains(address) || self.keyed.contains(address)
    }

    /// Every account [`Self::follows`], sorted.
    pub fn followed(&self) -> Vec<Address> {
        let mut all: Vec<Address> = self.accounts.iter().chain(self.keyed.iter()).copied().collect();
        all.sort_unstable();
        all.dedup();
        all
    }

    /// Declare slots for a contract (the venue closure): whenever the account
    /// is touched, its declared slots are watched. The plan is the narrower
    /// set; the watch set's job is the COW filter and the audit.
    pub fn declare_slots(&mut self, contract: Address, slots: impl IntoIterator<Item = U256>) {
        declare_slots(&mut self.slots, contract, slots);
    }

    /// Is this write's key watched? Account fields follow the account; a
    /// storage write is watched when its account is (mainnet: all slots) or
    /// its slot is declared (venue closure).
    pub fn contains(&self, w: &diorama_anvil::Write) -> bool {
        self.contains_key(&w.key())
    }

    /// The key-level form (the read plan and the COW filter ask keys).
    pub fn contains_key(&self, key: &Key) -> bool {
        match key {
            Key::Storage { address, slot } => {
                self.accounts.contains(address)
                    || self
                        .slots
                        .get(address)
                        .is_some_and(|slots| slots.contains(slot))
                    || (self.keyed.contains(address) && plain_word(slot))
            }
            other => self.follows(&other.address()),
        }
    }
}

/// The mirror's declared scope: the accounts/slots it keeps fresh and the
/// closures that turn touches into concrete keys. Per-mirror data, one shape.
#[derive(Default)]
pub struct Scope {
    watch: WatchSet,
    closures: Vec<Box<dyn KeyClosure>>,
}

impl Scope {
    pub fn new(watch: WatchSet, closures: Vec<Box<dyn KeyClosure>>) -> Self {
        Self { watch, closures }
    }

    /// The scope from config: the watch accounts plus the instance's declared
    /// closures (an empty section degenerates to the watch-only scope — the
    /// mainnet profile's case).
    pub fn from_config(
        accounts: HashSet<Address>,
        closures: &diorama_config::ClosuresSection,
    ) -> Self {
        Self::new(
            crate::closure::watch_set(accounts, closures),
            crate::closure::closures(closures),
        )
    }

    /// The scope with the keyed contracts declared ([`WatchSet::declare_keyed`]).
    #[must_use]
    pub fn with_keyed<S: IntoIterator<Item = U256>>(mut self, keyed: impl IntoIterator<Item = (Address, S)>) -> Self {
        for (contract, slots) in keyed {
            self.watch.declare_keyed(contract, slots);
        }
        self
    }

    pub fn watch(&self) -> &WatchSet {
        &self.watch
    }

    pub fn closures(&self) -> &[Box<dyn KeyClosure>] {
        &self.closures
    }
}

/// The COW filter's counts (per change entry: one slot, or one account field).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FilterStats {
    pub not_watched: usize,
    pub skipped_shadowed: usize,
}

/// Filter a BAL's changes: keep the watch set's, skip devnet-owned keys (COW:
/// account fields count as one unit, whole-account fixtures included). The
/// output is a change document — storage reads and per-tx indices are not part
/// of what the pipeline writes, so the kept changes are re-framed at index 1
/// (the same framing [`diorama_anvil::bal_from_writes`] uses).
pub fn filter_bal(
    watch: &WatchSet,
    shadow: &Shadow,
    bal: BlockAccessList,
) -> (BlockAccessList, FilterStats) {
    let mut out: BlockAccessList = Vec::new();
    let mut stats = FilterStats::default();
    for acct in bal {
        if let Some(kept) = filter_account(watch, shadow, &acct, &mut stats) {
            out.push(kept);
        }
    }
    out.sort_by_key(|acct| acct.address);
    (out, stats)
}

/// Claim for the devnet every storage key a window changes in a contract it
/// owns whole ([`Shadow::owns_whole`]): each becomes a mark, so the filter
/// drops it and a hand-back of the contract's every key re-reads it from
/// the source. Returns the keys newly marked. Marks without values: the
/// devnet's value of a key it never wrote is the one already on the target.
pub fn claim_whole(shadow: &mut Shadow, bal: &BlockAccessList) -> usize {
    let mut claimed = 0;
    for acct in bal {
        if !shadow.owns_whole(&acct.address) {
            continue;
        }
        for slot in &acct.storage_changes {
            if shadow.mark_slot(acct.address, slot.slot) {
                claimed += 1;
            }
        }
    }
    claimed
}

/// The read-side skip set: the keys a compose may skip *reading* because the
/// filter would drop them anyway — fixture-owned accounts (whole-account
/// ownership), unwatched keys, and the devnet's own shadowed marks.
/// Snapshotted under the shadow lock once per window, then consulted
/// lock-free: reading a skipped key costs a request against the source for
/// nothing (measured live: most of a window's plan is fixture-owned token
/// storage, and the public endpoint's request budget is the follow's binding
/// constraint). The filter stays authoritative — a stale skip can only delay
/// a hand-backed key by one window.
#[derive(Debug, Default)]
pub struct SkipSet {
    fixtures: BTreeSet<Address>,
    slots: BTreeMap<Address, BTreeSet<U256>>,
    accounts: BTreeSet<Address>,
}

impl SkipSet {
    /// The snapshot, taken under the shadow lock.
    pub fn snapshot(shadow: &Shadow) -> Self {
        Self {
            fixtures: shadow.fixtures.clone(),
            slots: shadow.slots.clone(),
            accounts: shadow.accounts.clone(),
        }
    }

    /// Would the filter drop this key? Then the compose need not read it.
    pub fn skips(&self, key: &diorama_anvil::Key) -> bool {
        if self.fixtures.contains(&key.address()) {
            return true;
        }
        match key {
            diorama_anvil::Key::Storage { address, slot } => self
                .slots
                .get(address)
                .map(|slots| slots.contains(slot))
                .unwrap_or(false),
            _ => self.accounts.contains(&key.address()),
        }
    }
}

/// One account's changes: a fixture drops whole (the deploy is invisible to
/// the scanner, so every change of a fixture address is devnet-owned);
/// otherwise the watch/shadow decision runs per key.
fn filter_account(
    watch: &WatchSet,
    shadow: &Shadow,
    acct: &AccountChanges,
    stats: &mut FilterStats,
) -> Option<AccountChanges> {
    let address = acct.address;
    if shadow.is_fixture(&address) {
        stats.skipped_shadowed += crate::bal::changes_in(acct);
        return None;
    }
    let mut kept = AccountChanges::with_capacity(address, acct.storage_changes.len());
    for slot in &acct.storage_changes {
        let key = Key::Storage {
            address,
            slot: slot.slot,
        };
        if keep(watch, shadow, &key, stats) {
            // A declared total lands as the source's value plus the fork's
            // own net change (`crate::ownership`); any other kept key as the
            // source's.
            let landed = slot.changes.last().cloned().map(|mut change| {
                if let Some(value) = shadow.total_value(address, slot.slot, change.new_value) {
                    change.new_value = value;
                }
                change
            });
            kept.storage_changes.push(SlotChanges::new(slot.slot, landed.into_iter().collect()));
        }
    }
    for (key, field) in account_fields(acct, address) {
        if !keep(watch, shadow, &key, stats) {
            continue;
        }
        match field {
            KeptField::Balance(change) => kept.balance_changes.push(change),
            KeptField::Nonce(change) => kept.nonce_changes.push(change),
            KeptField::Code(change) => kept.code_changes.push(change),
        }
    }
    if kept.has_changes() {
        Some(kept)
    } else {
        None
    }
}

/// One kept account field (the three shapes `filter_account` keeps).
enum KeptField {
    Balance(BalanceChange),
    Nonce(NonceChange),
    Code(CodeChange),
}

/// The account's changed fields as `(key, change)` pairs, one shape for all
/// three (the decision is the same for each).
fn account_fields(acct: &AccountChanges, address: Address) -> Vec<(Key, KeptField)> {
    let mut out = Vec::new();
    if let Some(value) = acct.balance_post_state() {
        out.push((
            Key::Balance(address),
            KeptField::Balance(BalanceChange::new(BlockAccessIndex::new(1), value)),
        ));
    }
    if let Some(value) = acct.nonce_post_state() {
        out.push((
            Key::Nonce(address),
            KeptField::Nonce(NonceChange::new(BlockAccessIndex::new(1), value)),
        ));
    }
    if let Some(value) = acct.code_post_state() {
        out.push((
            Key::Code(address),
            KeptField::Code(CodeChange::new(BlockAccessIndex::new(1), value.clone())),
        ));
    }
    out
}

/// The watch/shadow decision for one key: `true` keeps it, and the stats
/// record why when it does not.
fn keep(watch: &WatchSet, shadow: &Shadow, key: &Key, stats: &mut FilterStats) -> bool {
    if !watch.contains_key(key) {
        stats.not_watched += 1;
        false
    } else if shadow.is_shadowed_key(key) {
        stats.skipped_shadowed += 1;
        false
    } else {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{address, Bytes};

    /// Law: a keyed token (`holders = "watched"`) follows its own words, its
    /// proxy slots, its account fields and its modelled holders' keys, and
    /// nothing else. A mainnet transfer between two strangers lands no key; a
    /// transfer to a modelled holder lands that holder's key and the supply;
    /// a key the fork wrote for a modelled holder is never clobbered by the
    /// source; a mirror-created address, modelled by nobody, keeps its local
    /// balance whatever mainnet writes at its key.
    #[test]
    fn a_keyed_token_follows_only_its_words_and_its_modelled_holders() {
        let (usdc, a_usdc, pool) = (Address::repeat_byte(0xa0), Address::repeat_byte(0x98), Address::repeat_byte(0x87));
        let (s1, s2, mine) = (Address::repeat_byte(0xe1), Address::repeat_byte(0xe2), Address::repeat_byte(0x11));
        let bal = |who| diorama_config::mapping_key(who, U256::from(9));
        let mut watch = WatchSet::new([pool].into_iter().collect());
        watch.declare_keyed(usdc, [bal(a_usdc), bal(pool)]);
        let implementation = U256::from_be_bytes(alloy_primitives::hex!("7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3"));
        let slot = |key: U256, value: u64| SlotChanges::with_capacity(key, 1)
            .with_change(alloy_eips::eip7928::StorageChange::new(BlockAccessIndex::new(1), U256::from(value)));
        let mut shadow = Shadow::default();
        shadow.mark(&diorama_anvil::Write::Storage { address: usdc, slot: bal(pool), value: U256::from(7) });
        shadow.mark(&diorama_anvil::Write::Storage { address: usdc, slot: bal(mine), value: U256::from(5) });
        let changes = AccountChanges::new(usdc)
            .with_storage_change(slot(bal(s1), 1))
            .with_storage_change(slot(bal(s2), 2))
            .with_storage_change(slot(bal(a_usdc), 3))
            .with_storage_change(slot(bal(pool), 4))
            .with_storage_change(slot(bal(mine), 6))
            .with_storage_change(slot(U256::from(11), 8))
            .with_storage_change(slot(implementation, 9))
            .with_nonce_change(NonceChange::new(BlockAccessIndex::new(1), 2));
        let (out, stats) = filter_bal(&watch, &shadow, vec![changes, storage(pool, 3, 1), storage(s1, 0, 1)]);
        let kept = |address| out.iter().find(|a| a.address == address);
        let usdc_out = kept(usdc).expect("USDC's followed keys land");
        let slots: Vec<U256> = usdc_out.storage_changes.iter().map(|s| s.slot).collect();
        assert_eq!(slots.len(), 3, "{slots:?}");
        for want in [bal(a_usdc), U256::from(11), implementation] {
            assert!(slots.contains(&want), "{want:#x} lands");
        }
        assert_eq!(usdc_out.nonce_changes.len(), 1, "the account's own fields follow");
        assert!(kept(pool).is_some(), "a whole-watched contract still lands every key");
        assert!(kept(s1).is_none(), "an unwatched account lands nothing");
        assert_eq!((stats.not_watched, stats.skipped_shadowed), (4, 1), "strangers and the mirror's own address unwatched; the pool's marked key shadowed");
    }

    fn storage(acct: Address, slot: u64, value: u64) -> AccountChanges {
        AccountChanges::new(acct).with_storage_change(
            SlotChanges::with_capacity(U256::from(slot), 1).with_change(
                alloy_eips::eip7928::StorageChange::new(
                    BlockAccessIndex::new(1),
                    U256::from(value),
                ),
            ),
        )
    }

    /// Law: keys a registry marked before their mapping was declared (WETH's
    /// balances and allowances on a test deployment, 2026-12-09) are the fork's by
    /// declaration once the rows land, for an account the fork wrote
    /// itself (a sender, a contract with marks) and a nested key of two of
    /// them; a key keyed by an account the fork never wrote stays
    /// undeclared.
    #[test]
    fn marks_made_before_their_declaration_are_attributed_to_the_forks_accounts() {
        let (weth, spender, tester, stranger) = (Address::repeat_byte(0xc0), Address::repeat_byte(0x22), Address::repeat_byte(0x5f), Address::repeat_byte(0xee));
        let mut shadow = Shadow::default();
        shadow.mark_account_fields(tester);
        shadow.mark_slot(spender, U256::ZERO);
        let balance = |who| crate::ownership::mapping_key(who, U256::from(3));
        let allowance = crate::ownership::mapping_key(spender, crate::ownership::mapping_key(tester, U256::from(4)));
        for key in [balance(tester), balance(stranger), allowance] {
            shadow.mark(&diorama_anvil::Write::Storage { address: weth, slot: key, value: U256::from(1) });
        }
        let counts = |shadow: &Shadow| shadow.ownership_counts().into_iter().find(|c| c.contract == weth).unwrap();
        assert_eq!((counts(&shadow).owned, counts(&shadow).undeclared), (0, 3), "before the rows");
        shadow.set_ownership(crate::ownership::Ownership::from_config(&diorama_config::OwnershipSection {
            totals: Vec::new(),
            accounts: vec![
                diorama_config::AccountMappingSpec { contract: weth, slot: U256::from(3), nested: false },
                diorama_config::AccountMappingSpec { contract: weth, slot: U256::from(4), nested: true },
            ],
            lenders: Vec::new(),
        }));
        assert_eq!((counts(&shadow).owned, counts(&shadow).undeclared), (2, 1), "the stranger's balance stays undeclared");
    }

    /// Law: `/status` counts each marked key once, by why the fork owns it:
    /// a declared account's key `owned`, a pool the watch-list owns whole
    /// `whole`, a contract the fork created (named by its trace, or found
    /// with no source code at boot) `created`, and only the rest
    /// `undeclared` (a test deployment, 2026-12-09: 879 pool keys and 132 created
    /// contracts' keys were counted undeclared beside 78 real gaps).
    #[test]
    fn ownership_counts_keys_owned_whole_and_created_apart() {
        let (token, pool, registry, other) = (Address::repeat_byte(0x7a), Address::repeat_byte(0x88), Address::repeat_byte(0xd2), Address::repeat_byte(0x3b));
        let me = Address::repeat_byte(0x11);
        let ownership = crate::ownership::Ownership::from_config(&diorama_config::OwnershipSection {
            totals: Vec::new(),
            accounts: vec![diorama_config::AccountMappingSpec { contract: token, slot: U256::from(9), nested: false }],
            lenders: Vec::new(),
        });
        let mut shadow = Shadow::default();
        shadow.set_ownership(ownership);
        shadow.set_own_whole([pool].into_iter().collect());
        let write = |address, slot: u64| diorama_anvil::Write::Storage { address, slot: U256::from(slot), value: U256::from(1) };
        shadow.record(&diorama_anvil::Write::Storage { address: token, slot: crate::ownership::mapping_key(me, U256::from(9)), value: U256::from(5) }, Some(U256::ZERO), &[me]);
        shadow.record(&write(token, 11), Some(U256::ZERO), &[me]);
        for slot in 0..3 {
            shadow.record(&write(pool, slot), Some(U256::ZERO), &[me]);
            shadow.record(&write(registry, slot), Some(U256::ZERO), &[me]);
        }
        shadow.record(&write(other, 8), Some(U256::ZERO), &[me]);
        shadow.mark(&diorama_anvil::Write::Code { address: registry, value: Bytes::from_static(&[0x60]) });
        assert_eq!(shadow.uncreated_with_code(), vec![registry], "a boot asks the source about it");
        assert_eq!(shadow.mark_created([registry]), 1);
        assert!(shadow.uncreated_with_code().is_empty());
        let counts: std::collections::BTreeMap<Address, crate::shadow::OwnershipCount> = shadow.ownership_counts().into_iter().map(|c| (c.contract, c)).collect();
        let count = |contract, owned, whole, created, undeclared| crate::shadow::OwnershipCount { contract, owned, whole, created, undeclared, following: 0 };
        assert_eq!(counts[&token], count(token, 1, 0, 0, 1));
        assert_eq!(counts[&pool], count(pool, 0, 3, 0, 0));
        assert_eq!(counts[&registry], count(registry, 0, 0, 3, 0));
        assert_eq!(counts[&other], count(other, 0, 0, 0, 1));
    }

    /// Law: after the fork's own borrow, a parent block that moves the
    /// debt token's scaled total lands as the source's value plus the fork's
    /// net change; the fork's own per-account key is still skipped, and no
    /// declared total is ever marked (a test deployment's freeze: a borrow marked the
    /// reserve's totals and mainnet's later debt never landed).
    #[test]
    fn a_total_lands_as_the_source_plus_the_forks_net_change() {
        let debt = address!("72E95b8931767C79bA4EeE721354d6E99a61D004");
        let me = Address::repeat_byte(0x11);
        let ownership = crate::ownership::Ownership::from_config(&diorama_config::OwnershipSection {
            totals: vec![diorama_config::TotalSpec { name: "aave_usdc_scaled_debt".into(), contract: debt, slot: U256::from(0x3a), bits: None }],
            accounts: vec![diorama_config::AccountMappingSpec { contract: debt, slot: U256::from(56), nested: false }],
            lenders: Vec::new(),
        });
        let mut shadow = Shadow::default();
        assert!(shadow.set_ownership(ownership).is_empty());
        let mine = crate::ownership::mapping_key(me, U256::from(56));
        // The fork's borrow, as recorded: the total 1,988,429,898,519,990 ->
        // 1,988,430,690,270,759, the borrower's state 0 -> its scaled debt.
        let total = |value: u64| diorama_anvil::Write::Storage { address: debt, slot: U256::from(0x3a), value: U256::from(value) };
        shadow.record(&total(1_988_430_690_270_759), Some(U256::from(1_988_429_898_519_990u64)), &[me]);
        shadow.record(&diorama_anvil::Write::Storage { address: debt, slot: mine, value: U256::from(7) }, Some(U256::ZERO), &[me]);
        assert!(!shadow.is_shadowed_key(&Key::Storage { address: debt, slot: U256::from(0x3a) }), "a total is never marked");
        assert_eq!(shadow.ownership_counts()[0], crate::shadow::OwnershipCount { contract: debt, owned: 1, following: 1, ..Default::default() });
        // Mainnet's debt then falls to 1,500,000,000,000,000 (others repaid).
        let mut watch = WatchSet::default();
        watch.accounts.insert(debt);
        let bal: BlockAccessList = vec![storage(debt, 0x3a, 1_500_000_000_000_000)];
        let (landed, stats) = filter_bal(&watch, &shadow, bal);
        let value = landed[0].storage_changes[0].changes[0].new_value;
        assert_eq!(value, U256::from(1_500_000_000_000_000u64 + 791_750_769), "mainnet's total plus our borrow");
        assert_eq!(stats.skipped_shadowed, 0);
    }

    #[test]
    fn filter_keeps_watched_slots_and_skips_devnet_owned_ones() {
        let token = address!("00000000000000000000000000000000000000aa");
        let other = address!("00000000000000000000000000000000000000bb");
        let mut watch = WatchSet::default();
        watch.declare_slots(token, [U256::from(1)]);
        let mut shadow = Shadow::default();
        shadow.slots.entry(token).or_default().insert(U256::from(1));
        let bal: BlockAccessList = vec![
            storage(token, 1, 42), // declared but devnet-owned -> skipped
            storage(token, 2, 43), // not declared -> not watched
            storage(other, 1, 44), // account not watched -> not watched
        ];
        let (filtered, stats) = filter_bal(&watch, &shadow, bal);
        assert!(filtered.is_empty());
        assert_eq!(stats.skipped_shadowed, 1);
        assert_eq!(stats.not_watched, 2);
    }

    #[test]
    fn filter_keeps_account_fields_as_one_unit_and_drops_fixtures() {
        let watched = address!("00000000000000000000000000000000000000cc");
        let fixture = address!("00000000000000000000000000000000000000dd");
        let watch = WatchSet::new([watched, fixture].into_iter().collect());
        let mut shadow = Shadow::default();
        shadow.set_fixtures([fixture].into_iter().collect());
        let bal: BlockAccessList = vec![
            AccountChanges::new(watched)
                .with_balance_change(BalanceChange::new(BlockAccessIndex::new(1), U256::from(7)))
                .with_nonce_change(NonceChange::new(BlockAccessIndex::new(1), 3)),
            AccountChanges::new(fixture).with_code_change(CodeChange::new(
                BlockAccessIndex::new(1),
                Bytes::from_static(&[0x60, 0x00]),
            )),
        ];
        let (filtered, stats) = filter_bal(&watch, &shadow, bal);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].address, watched);
        assert_eq!(filtered[0].balance_changes.len(), 1);
        assert_eq!(filtered[0].nonce_changes.len(), 1);
        assert_eq!(stats.skipped_shadowed, 1, "the fixture's code change");
        assert_eq!(stats.not_watched, 0);
    }

    /// A contract owned whole once written: followed key by key until the
    /// devnet writes any of it; from then on the source's writes to its
    /// other keys (a mint's ticks) are claimed and dropped, not applied
    /// beside the devnet's price and liquidity; a contract not so configured
    /// keeps the per-slot rule; a hand-back of every key returns it whole to
    /// the follow, the claimed keys among those re-read.
    #[test]
    fn a_contract_owned_whole_is_followed_until_written_then_not_at_all() {
        let pool = address!("00000000000000000000000000000000000000ee");
        let token = address!("00000000000000000000000000000000000000ff");
        let watch = WatchSet::new([pool, token].into_iter().collect());
        let mut shadow = Shadow::default();
        shadow.set_own_whole([pool].into_iter().collect());
        let window = || -> BlockAccessList { vec![storage(pool, 9, 1), storage(token, 9, 2)] };

        assert_eq!(claim_whole(&mut shadow, &window()), 0, "not written: followed");
        assert_eq!(filter_bal(&watch, &shadow, window()).0.len(), 2);

        // A local swap writes the pool's price; a transfer the token's slot 0.
        shadow.mark_slot(pool, U256::ZERO);
        shadow.mark_slot(token, U256::ZERO);
        assert_eq!(claim_whole(&mut shadow, &window()), 1, "the pool's slot 9 claimed");
        assert_eq!(claim_whole(&mut shadow, &window()), 0, "once");
        let (kept, stats) = filter_bal(&watch, &shadow, window());
        assert_eq!(kept.iter().map(|a| a.address).collect::<Vec<_>>(), vec![token]);
        assert_eq!(stats.skipped_shadowed, 1);
        assert!(shadow.slots[&pool].contains(&U256::from(9)), "a hand-back of all re-reads it");

        for slot in shadow.slots[&pool].clone() {
            shadow.unmark_slot(pool, slot);
        }
        assert!(!shadow.owns_whole(&pool));
        assert_eq!(claim_whole(&mut shadow, &window()), 0);
        assert_eq!(filter_bal(&watch, &shadow, window()).0.len(), 2, "followed again");
    }
}
