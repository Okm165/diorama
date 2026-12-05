//! An account's identity on a simulated venue. Each venue keys its accounts
//! its own way — Hyperliquid by the owner's EVM address, Lighter by its own
//! account index — and the engine keys them by [`AccountId`], which holds
//! either. An adapter maps its venue's key in and out at its boundary.
//!
//! Persisted as text: an EVM account exactly as an address serializes (so a
//! state file keyed by addresses reads unchanged), an indexed account as its
//! decimal index.
use alloy_primitives::Address;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// One account of a venue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AccountId {
    /// Keyed by its owner's EVM address (Hyperliquid's accounts).
    Evm(Address),
    /// Keyed by the venue's own account index (Lighter's accounts).
    Index(u64),
}

impl AccountId {
    /// The address of an EVM-keyed account.
    #[must_use]
    pub fn evm(self) -> Option<Address> {
        match self {
            AccountId::Evm(address) => Some(address),
            AccountId::Index(_) => None,
        }
    }

    /// The index of an indexed account.
    #[must_use]
    pub fn index(self) -> Option<u64> {
        match self {
            AccountId::Index(index) => Some(index),
            AccountId::Evm(_) => None,
        }
    }
}

impl From<Address> for AccountId {
    fn from(address: Address) -> Self {
        AccountId::Evm(address)
    }
}

impl PartialEq<Address> for AccountId {
    fn eq(&self, other: &Address) -> bool {
        *self == AccountId::Evm(*other)
    }
}

impl PartialEq<AccountId> for Address {
    fn eq(&self, other: &AccountId) -> bool {
        AccountId::Evm(*self) == *other
    }
}

impl fmt::Display for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AccountId::Evm(address) => fmt::Display::fmt(address, f),
            AccountId::Index(index) => write!(f, "{index}"),
        }
    }
}

/// An EVM account in the venue's lowercase hex (`{:#x}`, the wire's user
/// fields); an indexed account as its decimal index.
impl fmt::LowerHex for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AccountId::Evm(address) => fmt::LowerHex::fmt(address, f),
            AccountId::Index(index) => write!(f, "{index}"),
        }
    }
}

impl std::str::FromStr for AccountId {
    type Err = String;

    /// An address (`0x` and 40 hex digits) or a decimal index.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if let Ok(index) = text.parse::<u64>() {
            return Ok(AccountId::Index(index));
        }
        text.parse::<Address>()
            .map(AccountId::Evm)
            .map_err(|e| format!("`{text}` is neither an address nor an account index: {e}"))
    }
}

impl Serialize for AccountId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            AccountId::Evm(address) => address.serialize(serializer),
            AccountId::Index(index) => serializer.collect_str(index),
        }
    }
}

impl<'de> Deserialize<'de> for AccountId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// An EVM account is persisted exactly as its address (a map keyed by
    /// addresses reads back as one keyed by accounts); an indexed one as its
    /// index. Both round-trip, and the order of EVM accounts is the
    /// addresses' own.
    #[test]
    fn an_account_persists_as_its_venue_key() {
        let a = Address::repeat_byte(0xaa);
        let b = Address::repeat_byte(0x11);
        let by_address: BTreeMap<Address, u8> = BTreeMap::from([(a, 1), (b, 2)]);
        let text = serde_json::to_string(&by_address).unwrap();
        let by_account: BTreeMap<AccountId, u8> = serde_json::from_str(&text).unwrap();
        assert_eq!(serde_json::to_string(&by_account).unwrap(), text);
        assert_eq!(
            by_account.keys().copied().collect::<Vec<_>>(),
            vec![AccountId::Evm(b), AccountId::Evm(a)]
        );
        let indexed = BTreeMap::from([(AccountId::Index(281_474_976_710_655), 3u8)]);
        let text = serde_json::to_string(&indexed).unwrap();
        assert_eq!(text, r#"{"281474976710655":3}"#);
        assert_eq!(
            serde_json::from_str::<BTreeMap<AccountId, u8>>(&text).unwrap(),
            indexed
        );
        assert_eq!(AccountId::from(a), a);
    }
}
