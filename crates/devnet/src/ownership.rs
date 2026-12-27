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

    /// Every entry of a declared per-account mapping keyed by one of
    /// `accounts` (or, nested, by two of them), per contract: the keys a
    /// registry marked before its declaration are re-attributed against it
    /// ([`crate::shadow::Shadow::set_ownership`]). Pure.
    #[must_use]
    pub fn account_keys(&self, accounts: &[Address]) -> BTreeMap<Address, std::collections::BTreeSet<U256>> {
        let mut keys: BTreeMap<Address, std::collections::BTreeSet<U256>> = BTreeMap::new();
        for (contract, mappings) in &self.accounts {
            let entry = keys.entry(*contract).or_default();
            for (base, nested) in mappings {
                for a in accounts {
                    let inner = mapping_key(*a, *base);
                    if *nested {
                        entry.extend(accounts.iter().map(|b| mapping_key(*b, inner)));
                    } else {
                        entry.insert(inner);
                    }
                }
            }
        }
        keys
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

    /// Law: the tracked Ethereum unit's rows declare what chain 1's fork
    /// wrote on a test deployment (2026-12-09, 17:03Z) and counted undeclared: each key
    /// below is its literal hash, the account it is keyed by the one its
    /// transaction named; the WETH reserve's four words are totals; the
    /// WBTC/WETH pool is owned whole. Permit2's nonce words are not
    /// declarable (the unit's note), so none is listed.
    #[test]
    fn the_tracked_unit_declares_what_k8s_7_counted_undeclared() {
        let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/units/ethereum/unit.toml")).unwrap();
        let unit: toml::Table = toml::from_str(&text).unwrap();
        let section: OwnershipSection = unit["engine"]["ownership"].clone().try_into().unwrap();
        let ownership = Ownership::from_config(&section);
        let a = |hex: &str| hex.parse::<Address>().unwrap();
        let (weth, wbtc, a_weth, v_weth, pool) = (a("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"), a("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599"), a("0x4d5F47FA6A74757f35C14fD3a6Ef8E3C9BC514E8"), a("0xeA51d7853EEFb32b6ee06b1C12E6dcCA88Be0fFE"), a("0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2"));
        let (tester, keeper, lender, permit2) = (a("0x5f0d543b0b492c9de192dfe15f6b6f4a77c2a39d"), a("0x00000000000000000000000000000000005ce0a1"), a("0x71b6198705d7f075b7c071db4ccaf9301f0a6a8f"), a("0x000000000022d473030f116ddee9f6b43ac78ba3"));
        let measured = [
            (weth, "0x91573dd4abdee5dc76741d55c2be4ab90c6aa1a302df3130ad64f69cb22c2559", vec![tester]),
            (weth, "0x56bc8aff1cedd8ebf92f9319c412150cc72f70d3304350ae57a4f18b2eb704c0", vec![keeper]),
            (weth, "0x7f0eed2649bc99a8e445442b735ef6bfa15dd035b7be5c034ae616ae69dc4b89", vec![lender]),
            (weth, "0x99b379172bc0f67f3c8446248259be48d35b07f6b6fff8b5b7d134bec7046db3", vec![tester, permit2]),
            (weth, "0x6976d07317951432774f31aaf51ed11f0ba5f2971485eefa4b7c2d883e90aadc", vec![lender, pool]),
            (wbtc, "0x606526c7df1e301e572a0ecf0442e4a100442df4bc5f66659ba8e56b83cff4cd", vec![tester]),
            (wbtc, "0xb62e1c02598c07ddda6a0d79819188f6879f420e1d5520e9ab51cb6920df6d8d", vec![keeper]),
            (wbtc, "0x26ba6a93dfcdd21c91132cd411dadf5e3fb89791a79b366e3241b98721423a4c", vec![tester, permit2]),
            (a_weth, "0xf9a16de64379b5e0b5d4a62b5054528b6cfc44c6bb88fce2d88cb9da2b0d37cb", vec![lender]),
        ];
        for (contract, key, named) in &measured {
            assert!(ownership.is_account_key(*contract, key.parse().unwrap(), named), "{contract} {key}");
            assert!(!ownership.is_account_key(*contract, key.parse().unwrap(), &[Address::repeat_byte(0x99)]), "only for the account named");
        }
        let totals = [(pool, "0xf81d8d79f42adb4c73cc3aa0c78e25d3343882d0313c0b80ece3d3a103ef1ec7"), (a_weth, "0x36"), (v_weth, "0x3a"), (weth, "0xb064600732a82908427d092d333e607598a6238a59aeb45e1288cb0bac7161cf")];
        for (contract, slot) in totals {
            assert!(ownership.total(contract, U256::from_str_radix(slot.trim_start_matches("0x"), 16).unwrap()).is_some(), "{contract} {slot}");
        }
        let whole: Vec<diorama_config::WatchEntry> = unit["watchlist"].clone().try_into().unwrap();
        assert!(whole.iter().any(|w| w.address == a("0xCBCdF9626bC03E24f779434178A73a0B4bad62eD") && w.own_whole), "the WBTC/WETH pool owned whole");
    }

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
