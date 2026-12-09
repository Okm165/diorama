//! What the fork owns once it has written a key, and what keeps following its
//! source (a chain unit's `[engine.ownership]`).
//!
//! The rule, decided 2026-12-09 and the same on both sides of the mirror: a
//! fork owns the accounts it acts for and follows the source for everything
//! else, and a sum over accounts is the source's value plus the fork's own.
//!
//! - **Per-account keys are the fork's.** A key a local transaction writes is
//!   the fork's own from that write on (the copy-on-write rule,
//!   [`crate::shadow`]). It is the fork's *by declaration* when it is an entry
//!   of a declared mapping keyed by an address the writing transaction itself
//!   names (its sender, its recipient, an account its trace touches, or the
//!   account a deal names): no list of addresses lives anywhere in the mirror.
//! - **Totals follow the source plus our net change** ([`Total`]). A declared
//!   total the fork writes is never marked: the change each write made (after
//!   minus before, within the total's bits) is kept, and every later value of
//!   the source lands as the source's plus that net change. Other accounts'
//!   supply and debt therefore follow the source exactly, and the total still
//!   carries the fork's own positions.
//! - **A contract owned whole or created by the fork is the fork's** (a pool
//!   the watch-list's `own_whole` hands the arbitrageur; a contract with no
//!   code at the source), counted apart.
//! - **Anything else the fork writes is shadowed undeclared**, counted per
//!   contract ([`crate::shadow::Shadow::ownership_counts`], `/status`) so a
//!   gap shows instead of freezing silently.
//!
//! Measured why on 2026-12-09: a mirror user's Aave USDC borrow on the
//! Ethereum fork marked the reserve's debt, cash and indices the fork's own;
//! the source's debt then fell 795M while the fork's stood still, over a borrow
//! cap that kept following (3,287.9M against 2,900M), and every later borrow
//! on the mirror was refused.
use alloy_primitives::{keccak256, Address, U256};
use diorama_config::OwnershipSection;
use std::collections::BTreeMap;

/// One declared total: the bits of a storage word it occupies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Total {
    /// What it is (the count's and the log's name).
    pub name: String,
    low: usize,
    width: usize,
}

impl Total {
    /// The total in bits `[low, high)` of its word (the whole word: `0..256`).
    #[must_use]
    pub fn new(name: &str, low: u16, high: u16) -> Self {
        let (low, high) = (usize::from(low.min(255)), usize::from(high.clamp(1, 256)));
        Self {
            name: name.to_string(),
            low,
            width: high.saturating_sub(low).max(1),
        }
    }

    fn mask(&self) -> U256 {
        if self.width >= 256 {
            U256::MAX
        } else {
            (U256::from(1) << self.width) - U256::from(1)
        }
    }

    fn field(&self, word: U256) -> U256 {
        (word >> self.low) & self.mask()
    }

    /// The change one write made to the total: `post - pre` within its bits
    /// (two's complement in the field's width, so a fall is a change too).
    #[must_use]
    pub fn change(&self, pre: U256, post: U256) -> U256 {
        self.field(post).wrapping_sub(self.field(pre)) & self.mask()
    }

    /// Two net changes as one.
    #[must_use]
    pub fn add(&self, net: U256, change: U256) -> U256 {
        net.wrapping_add(change) & self.mask()
    }

    /// The fork's word for the source's `word`: the total moved by `net`, the
    /// word's other bits the source's own.
    #[must_use]
    pub fn apply(&self, word: U256, net: U256) -> U256 {
        let moved = self.field(word).wrapping_add(net) & self.mask();
        (word & !(self.mask() << self.low)) | (moved << self.low)
    }
}

/// The declarations of one chain unit (config, never persisted).
#[derive(Debug, Clone, Default)]
pub struct Ownership {
    totals: BTreeMap<(Address, U256), Total>,
    /// Each contract's per-account mappings: `(slot, nested)`.
    accounts: BTreeMap<Address, Vec<(U256, bool)>>,
}

impl Ownership {
    /// The unit's `[engine.ownership]`.
    #[must_use]
    pub fn from_config(section: &OwnershipSection) -> Self {
        let totals = section
            .totals
            .iter()
            .map(|t| {
                let [low, high] = t.bits.unwrap_or([0, 256]);
                ((t.contract, t.slot), Total::new(&t.name, low, high))
            })
            .collect();
        let mut accounts: BTreeMap<Address, Vec<(U256, bool)>> = BTreeMap::new();
        for m in &section.accounts {
            accounts.entry(m.contract).or_default().push((m.slot, m.nested));
        }
        Self { totals, accounts }
    }

    /// The declared total at `contract`'s `slot`, if one is.
    #[must_use]
    pub fn total(&self, contract: Address, slot: U256) -> Option<&Total> {
        self.totals.get(&(contract, slot))
    }

    /// Every declared total.
    pub fn totals(&self) -> impl Iterator<Item = (&(Address, U256), &Total)> {
        self.totals.iter()
    }

    /// The slot of the first total declared on `contract`.
    #[must_use]
    pub fn total_on(&self, contract: Address) -> Option<U256> {
        self.totals.keys().find(|(c, _)| *c == contract).map(|(_, slot)| *slot)
    }

    /// Whether `slot` of `contract` is an entry of a declared per-account
    /// mapping keyed by one of `named` (or, nested, by two of them).
    #[must_use]
    pub fn is_account_key(&self, contract: Address, slot: U256, named: &[Address]) -> bool {
        let Some(mappings) = self.accounts.get(&contract) else {
            return false;
        };
        mappings.iter().any(|(base, nested)| {
            named.iter().any(|a| {
                let inner = mapping_key(*a, *base);
                if *nested {
                    named.iter().any(|b| mapping_key(*b, inner) == slot)
                } else {
                    inner == slot
                }
            })
        })
    }
}

/// The accounts a transaction's logs name: each log's emitter and every
/// indexed topic that is an address (its top twelve bytes zero), the
/// recipient of a `Transfer` among them (a mint's recipient is in no trace).
#[must_use]
pub fn named_in_logs(logs: &[alloy_rpc_types_eth::Log]) -> Vec<Address> {
    let mut named = Vec::new();
    for log in logs {
        named.push(log.address());
        for topic in log.topics().iter().skip(1) {
            if topic.0[..12].iter().all(|b| *b == 0) {
                named.push(Address::from_word(*topic));
            }
        }
    }
    named
}

/// Solidity's `mapping(address => …)` key at `base`: `keccak(account . base)`.
#[must_use]
pub fn mapping_key(account: Address, base: U256) -> U256 {
    let mut word = [0u8; 64];
    word[12..32].copy_from_slice(account.as_slice());
    word[32..].copy_from_slice(&base.to_be_bytes::<32>());
    U256::from_be_bytes(keccak256(word).0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(value: &str) -> U256 {
        value.parse().unwrap()
    }

    /// Law (the landing rule, on the recorded borrow): a total in the high
    /// half of a packed word follows the source plus our net change, and the
    /// low half is the source's own. Recorded 2026-12-09: Aave's USDC reserve
    /// word +8 went from 173028643611277508766989795551607968980093426261308874
    /// to 173028303328910587828526332177000537211881970272189516 on a 1,000
    /// USDC borrow (`virtualUnderlyingBalance`, high 128 bits, -1,000,000,000;
    /// `accruedToTreasury`, low, +10,880,642).
    #[test]
    fn a_total_follows_the_source_plus_our_net_change_within_its_bits() {
        let cash = Total::new("aave_usdc_virtual_balance", 128, 256);
        let (pre, post) = (
            n("173028643611277508766989795551607968980093426261308874"),
            n("173028303328910587828526332177000537211881970272189516"),
        );
        let ours = cash.change(pre, post);
        assert_eq!(ours, (U256::from(1) << 128) - U256::from(1_000_000_000u64), "-1e9 in the field's two's complement");
        // The source later: its cash 600,000 USDC more, its treasury accrued.
        let source = (U256::from(508_485_482_738_749u64 + 600_000_000_000) << 128) | U256::from(10_100_000_000u64);
        let fork = cash.apply(source, ours);
        assert_eq!(fork >> 128, U256::from(508_485_482_738_749u64 + 600_000_000_000 - 1_000_000_000), "the source's cash less our borrow");
        assert_eq!(fork & ((U256::from(1) << 128) - U256::from(1)), U256::from(10_100_000_000u64), "the low half is the source's");
        // Our repayment of the same 1,000 USDC cancels the net change.
        let repaid = cash.add(ours, cash.change(post, pre));
        assert_eq!(cash.apply(source, repaid), source);
    }

    /// Law: a whole-word total (the debt token's scaled supply, recorded
    /// 1,988,429,898,519,990 -> 1,988,430,690,270,759 on the borrow) lands
    /// as the source's plus our net change, however the source moved.
    #[test]
    fn a_whole_word_total_carries_our_change_over_the_source() {
        let debt = Total::new("aave_usdc_scaled_debt", 0, 256);
        let ours = debt.change(n("1988429898519990"), n("1988430690270759"));
        assert_eq!(ours, U256::from(791_750_769u64));
        let source = n("1500000000000000");
        assert_eq!(debt.apply(source, ours), source + U256::from(791_750_769u64));
    }

    /// Law: a log names its emitter and its address topics: a USDC mint's
    /// `Transfer(0x0, recipient, value)` names the recipient, whom no trace
    /// touches; a topic that is not an address names nobody.
    #[test]
    fn a_transfer_log_names_its_recipient() {
        use alloy_primitives::{LogData, B256};
        let usdc = Address::repeat_byte(0xa0);
        let recipient = Address::repeat_byte(0x42);
        let transfer = B256::repeat_byte(0xdd);
        let log = alloy_rpc_types_eth::Log {
            inner: alloy_primitives::Log {
                address: usdc,
                data: LogData::new_unchecked(vec![transfer, B256::ZERO, recipient.into_word(), B256::repeat_byte(0xff)], Default::default()),
            },
            ..Default::default()
        };
        assert_eq!(named_in_logs(&[log]), vec![usdc, Address::ZERO, recipient]);
    }

    /// Law: an entry of a declared mapping is per-account only for an address
    /// the writing transaction names: our borrower's user-state key (mapping
    /// 56 of the debt token, recorded) is, a stranger's is not; a nested
    /// mapping (an allowance) needs both accounts named.
    #[test]
    fn a_per_account_key_is_one_the_writer_names() {
        let debt = "0x72E95b8931767C79bA4EeE721354d6E99a61D004".parse().unwrap();
        let usdc: Address = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48".parse().unwrap();
        let ownership = Ownership::from_config(&OwnershipSection {
            totals: Vec::new(),
            accounts: vec![
                diorama_config::AccountMappingSpec { contract: debt, slot: U256::from(56), nested: false },
                diorama_config::AccountMappingSpec { contract: usdc, slot: U256::from(10), nested: true },
            ],
            lenders: Vec::new(),
        });
        let me = Address::repeat_byte(0x11);
        let recorded = n("0xd9f18d9a4aeabe46c8d05191d465049ab6fd5191958d9d36d92e1950de7f141d");
        assert!(ownership.is_account_key(debt, recorded, &[me]));
        assert!(!ownership.is_account_key(debt, recorded, &[Address::repeat_byte(0x22)]));
        let pool = Address::repeat_byte(0x33);
        let allowance = mapping_key(pool, mapping_key(me, U256::from(10)));
        assert!(ownership.is_account_key(usdc, allowance, &[me, pool]));
        assert!(!ownership.is_account_key(usdc, allowance, &[me]));
    }
}
