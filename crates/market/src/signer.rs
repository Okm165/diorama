//! Who signs for an account, and the replay rule a signer's actions are held
//! to: one concept for every venue, its venue's shape as data.
//!
//! A signer is the key an action's signature names: an account's own key,
//! or a key it delegated to (Hyperliquid's API wallets, Lighter's API key
//! slots). Each signer has a [`NonceBook`], the nonces it spent, and the
//! venue's [`NonceRule`] (one of its `Rules`) says which nonce may come next:
//!
//! - Hyperliquid's window: the 100 highest nonces are kept per signer; a new
//!   one is unused, above the smallest kept, and within `(now − 2 days, now +
//!   1 day)` (docs, Nonces and API wallets);
//! - Lighter's sequence: each (account, API key) signer's nonces run from 0,
//!   each exactly the next.
//!
//! A refusal is a [`NonceRefusal`], which each venue answers in its own words
//! (Hyperliquid's "Nonce already used.", Lighter's `21104`).
//!
//! A [`Delegate`] is a key an account authorised to sign for it, in the slot
//! its venue names it by: Hyperliquid's API wallets by name (an address,
//! which a signature recovers to), Lighter's API keys by index (a public key
//! the signature is verified against). The account holds its delegates; a
//! new key in a slot replaces the old one.
use alloy_primitives::Address;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeSet;

/// A key an account authorised to sign for it (module docs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Delegate {
    pub slot: Slot,
    pub key: SignerKey,
}

/// Where a venue keeps a delegate. Closed: the two ways the venues name one.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Slot {
    /// By name (Hyperliquid's `agentName`; `""` is the unnamed wallet).
    Named(String),
    /// By index (Lighter's `api_key_index`).
    Index(u8),
}

/// A delegate's key. Closed: a signature recovers to an address, or is
/// verified against a public key (its scheme by its length, the venue's).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignerKey {
    Address(Address),
    PublicKey(Vec<u8>),
}

impl<'de> Deserialize<'de> for Delegate {
    /// A delegate as written, or an API wallet as the engine kept it before
    /// delegates (`{wallet, name}`).
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Written {
            Delegate { slot: Slot, key: SignerKey },
            Wallet { wallet: Address, name: String },
        }
        Ok(match Written::deserialize(deserializer)? {
            Written::Delegate { slot, key } => Self { slot, key },
            Written::Wallet { wallet, name } => Self {
                slot: Slot::Named(name),
                key: SignerKey::Address(wallet),
            },
        })
    }
}

/// An account's delegates, in order of installation, one per slot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Delegates(Vec<Delegate>);

impl Delegates {
    /// Install `key` in `slot`, replacing the key there.
    pub fn install(&mut self, slot: Slot, key: SignerKey) {
        match self.0.iter_mut().find(|d| d.slot == slot) {
            Some(existing) => existing.key = key,
            None => self.0.push(Delegate { slot, key }),
        }
    }

    /// The key in `slot`.
    #[must_use]
    pub fn key_in(&self, slot: &Slot) -> Option<&SignerKey> {
        self.0.iter().find(|d| d.slot == *slot).map(|d| &d.key)
    }

    /// Whether `address` is one of the keys.
    #[must_use]
    pub fn signs_as(&self, address: Address) -> bool {
        self.0.iter().any(|d| d.key == SignerKey::Address(address))
    }

    /// Every delegate, in order of installation.
    pub fn iter(&self) -> impl Iterator<Item = &Delegate> {
        self.0.iter()
    }

    /// Keep the last key per slot: a list an older file wrote with a row per
    /// installation (a revocation's row after the key it retired) folds to
    /// the newest binding.
    pub fn fold_slots(&mut self) {
        let mut seen = BTreeSet::new();
        let mut kept: Vec<Delegate> = self.0.drain(..).rev().filter(|d| seen.insert(d.slot.clone())).collect();
        kept.reverse();
        self.0 = kept;
    }
}

impl From<Vec<Delegate>> for Delegates {
    fn from(list: Vec<Delegate>) -> Self {
        Self(list)
    }
}

/// A venue's replay rule. Closed: a venue whose rule has another shape adds
/// a variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NonceRule {
    /// The `kept` highest nonces per signer; a new nonce is unused, above the
    /// smallest kept, and inside `(now − past_ms, now + future_ms)`.
    Window { kept: usize, past_ms: u64, future_ms: u64 },
    /// From 0, each nonce exactly the next.
    Sequential,
}

/// Why a nonce is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NonceRefusal {
    /// Spent already.
    Used,
    /// At or below the smallest the window keeps.
    TooLow,
    /// Outside the window around now.
    OutsideWindow,
    /// Not the sequence's next.
    NotNext { expected: u64 },
}

/// The nonces one signer spent, as its venue's rule keeps them (the window's
/// highest; the sequence's last). Persisted as the plain set.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct NonceBook(BTreeSet<u64>);

impl<'de> Deserialize<'de> for NonceBook {
    /// The set as written, or the bare next nonce a sequence's older file
    /// kept (Lighter's state before the book: `next` means `next − 1` spent).
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Written {
            Set(BTreeSet<u64>),
            Next(u64),
        }
        Ok(match Written::deserialize(deserializer)? {
            Written::Set(set) => Self(set),
            Written::Next(0) => Self::default(),
            Written::Next(next) => Self(BTreeSet::from([next - 1])),
        })
    }
}

impl NonceRule {
    /// Hyperliquid's: the 100 highest, two days back, one day ahead.
    pub const HYPERLIQUID: NonceRule = NonceRule::Window {
        kept: 100,
        past_ms: 2 * 24 * 60 * 60 * 1_000,
        future_ms: 24 * 60 * 60 * 1_000,
    };

    /// Whether `nonce` may be spent next from `book` at `now_ms`.
    pub fn check(self, book: &NonceBook, nonce: u64, now_ms: u64) -> Result<(), NonceRefusal> {
        match self {
            NonceRule::Window { past_ms, future_ms, .. } => {
                if book.0.contains(&nonce) {
                    return Err(NonceRefusal::Used);
                }
                if book.0.first().is_some_and(|floor| nonce <= *floor) {
                    return Err(NonceRefusal::TooLow);
                }
                if nonce.saturating_add(past_ms) < now_ms || nonce > now_ms.saturating_add(future_ms) {
                    return Err(NonceRefusal::OutsideWindow);
                }
                Ok(())
            }
            NonceRule::Sequential => {
                let expected = self.next(book).unwrap_or_default();
                if nonce == expected {
                    Ok(())
                } else {
                    Err(NonceRefusal::NotNext { expected })
                }
            }
        }
    }

    /// Spend `nonce` (checked first by [`Self::check`]).
    pub fn spend(self, book: &mut NonceBook, nonce: u64) {
        book.0.insert(nonce);
        let kept = match self {
            NonceRule::Window { kept, .. } => kept,
            NonceRule::Sequential => 1,
        };
        while book.0.len() > kept {
            book.0.pop_first();
        }
    }

    /// The nonce a sequence takes next (`None`: a window has no single next).
    #[must_use]
    pub fn next(self, book: &NonceBook) -> Option<u64> {
        match self {
            NonceRule::Window { .. } => None,
            NonceRule::Sequential => Some(book.0.last().map_or(0, |last| last + 1)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 10 * 24 * 60 * 60 * 1_000;

    /// Hyperliquid's window: a spent nonce is used; one at or below the
    /// smallest of the 100 kept is too low; one two days back or a day ahead
    /// is outside; the window keeps the 100 highest.
    #[test]
    fn the_window_keeps_the_highest_and_bounds_the_time() {
        let rule = NonceRule::HYPERLIQUID;
        let mut book = NonceBook::default();
        for nonce in NOW - 200..NOW - 50 {
            assert_eq!(rule.check(&book, nonce, NOW), Ok(()));
            rule.spend(&mut book, nonce);
        }
        assert_eq!(rule.check(&book, NOW - 51, NOW), Err(NonceRefusal::Used));
        assert_eq!(rule.check(&book, NOW - 151, NOW), Err(NonceRefusal::TooLow), "the 100 highest are kept");
        assert_eq!(rule.check(&book, NOW + 1, NOW), Ok(()));
        assert_eq!(rule.check(&book, NOW + 24 * 60 * 60 * 1_000 + 1, NOW), Err(NonceRefusal::OutsideWindow));
        let fresh = NonceBook::default();
        assert_eq!(rule.check(&fresh, NOW - 2 * 24 * 60 * 60 * 1_000 - 1, NOW), Err(NonceRefusal::OutsideWindow));
        assert_eq!(rule.next(&book), None);
    }

    /// Lighter's sequence: from 0, each exactly the next; a book written as
    /// the bare next nonce reads as the same sequence.
    #[test]
    fn the_sequence_takes_exactly_the_next() {
        let rule = NonceRule::Sequential;
        let mut book = NonceBook::default();
        assert_eq!(rule.check(&book, 1, NOW), Err(NonceRefusal::NotNext { expected: 0 }));
        rule.spend(&mut book, 0);
        rule.spend(&mut book, 1);
        assert_eq!(rule.next(&book), Some(2));
        assert_eq!(rule.check(&book, 1, NOW), Err(NonceRefusal::NotNext { expected: 2 }));
        let old: NonceBook = serde_json::from_str("42").unwrap();
        assert_eq!(rule.next(&old), Some(42));
        let written: NonceBook = serde_json::from_str(&serde_json::to_string(&book).unwrap()).unwrap();
        assert_eq!(written, book);
    }
}

#[cfg(test)]
mod delegate_tests {
    use super::*;

    /// A slot holds one key, the last installed; an API wallet written as
    /// the engine kept it before delegates (`{wallet, name}`) reads as a
    /// named slot; a list with a row per installation folds to the last.
    #[test]
    fn a_slot_holds_the_last_key_and_old_wallets_read() {
        let (a, b) = (Address::repeat_byte(1), Address::repeat_byte(2));
        let mut delegates = Delegates::default();
        delegates.install(Slot::Named("bot".into()), SignerKey::Address(a));
        delegates.install(Slot::Index(3), SignerKey::PublicKey(vec![2; 33]));
        delegates.install(Slot::Named("bot".into()), SignerKey::Address(b));
        assert_eq!(delegates.key_in(&Slot::Named("bot".into())), Some(&SignerKey::Address(b)));
        assert!(delegates.signs_as(b) && !delegates.signs_as(a));
        let old: Delegates = serde_json::from_str(&format!(
            r#"[{{"wallet":"{a:#x}","name":"bot"}},{{"wallet":"{b:#x}","name":"bot"}}]"#
        ))
        .unwrap();
        let mut folded = old.clone();
        folded.fold_slots();
        assert_eq!(folded.iter().count(), 1);
        assert_eq!(folded.key_in(&Slot::Named("bot".into())), Some(&SignerKey::Address(b)));
        let written: Delegates = serde_json::from_str(&serde_json::to_string(&delegates).unwrap()).unwrap();
        assert_eq!(written, delegates);
    }
}
