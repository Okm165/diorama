//! The venue profile's reset detector: the chain-instance canary.
//!
//! V is a fork-mode anvil, and a fresh fork cannot carry the canary word — so
//! "the canary reads back the recorded pin" means "this is still the chain
//! instance the registry was built against". It is the only reliable reset
//! signal here: heights below the fork resolve to the *source's* real blocks
//! (a re-pin to a later base keeps every cursor hash valid — measured live:
//! the driver kept scanning a stale range), and a same-pin restart leaves no
//! other trace. One storage read per pass; one write per reconcile.
//!
//! The detector is the venue's implementation of the spine's
//! [`ResetDetector`]: the mainnet mirror's is `CursorHash` (in
//! `crates/chain/src/parent/reset.rs`), this one is the pin canary — the
//! divergence is declared in `crates/chain/src/window/profile.rs` and this module
//! holds its mechanics.
use alloy_primitives::{Address, B256, U256};
use diorama_anvil::Rpc;
use diorama_devnet::shared::Shared;
use diorama_devnet::spine::{ResetDetector, ResetSignal};
use diorama_devnet::state::StateFile;
use futures_util::future::BoxFuture;

/// The canary word's address (a scratch address with no code) and slot.
pub(crate) const CANARY_ADDRESS: Address =
    alloy_primitives::address!("00000000000000000000000000000000ca11ca11");
pub(crate) const CANARY_SLOT: U256 = U256::ZERO;

/// The pin-canary detector: the recorded chain instance's storage word must
/// read back the pin the registry was built against.
pub struct PinCanary {
    /// The cursor state the expected pin lives in (the plane's state file).
    state: Shared<StateFile>,
}

impl PinCanary {
    pub fn new(state: Shared<StateFile>) -> Self {
        Self { state }
    }
}

impl ResetDetector for PinCanary {
    fn detect<'a>(&'a self, target: &'a Rpc) -> BoxFuture<'a, diorama_devnet::Result<ResetSignal>> {
        Box::pin(async move {
            let expected = self.state.epoch_pin()?;
            let found = read_canary(target).await?;
            Ok(if found == expected {
                ResetSignal::Steady
            } else {
                ResetSignal::PinMismatch { expected, found }
            })
        })
    }
}

/// Read the canary word: `Some(pin)` when the recorded instance wrote it,
/// `None` when the storage is empty (a fresh fork) or carries a word that is
/// not a stamped pin — a read fault is the caller's error.
// TRUST: the fork pin is the trusted root (A1/A2 — the base's state is the
// source's, unverifiable by construction). The guards are this canary and the
// epoch rule: a moved base clears marks *and* values; a same-pin reset
// restores the recorded writes; a fresh chain cannot carry the canary word.
pub async fn read_canary(v: &Rpc) -> diorama_devnet::Result<Option<u64>> {
    let word = v.storage_at_latest(CANARY_ADDRESS, CANARY_SLOT).await?;
    Ok(decode_canary(U256::from_be_bytes(word.0)))
}

/// Mark this chain instance (see [`CANARY_ADDRESS`]).
pub async fn write_canary(v: &Rpc, pin: u64) -> diorama_devnet::Result<()> {
    let value = B256::from(encode_canary(pin));
    v.anvil_set_storage_at(CANARY_ADDRESS, CANARY_SLOT, value)
        .await?;
    Ok(())
}

/// The follow stamp's slot, beside the canary word.
pub(crate) const STAMP_SLOT: U256 = U256::from_limbs([1, 0, 0, 0]);

/// What V itself carries of the engine's work on it: the last source block
/// whose follow window landed, and the height V's own blocks were scanned to
/// when it landed. Written after a window's last write and before the engine
/// records the window ([`crate::window::restore`]), so a V that holds the
/// stamp holds everything up to it, and a V that came back from an older
/// dump says so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    /// The last source block whose window V carries.
    pub followed: u64,
    /// The height V's own blocks were scanned to when that window landed.
    pub scanned: u64,
}

/// Read the follow stamp: `None` for a V the engine has not stamped (a
/// fresh fork, an instance reconciled before the stamp existed) and for a
/// foreign word. IO: one storage read of V.
pub(crate) async fn read_stamp(v: &Rpc) -> diorama_devnet::Result<Option<Stamp>> {
    let word = v.storage_at_latest(CANARY_ADDRESS, STAMP_SLOT).await?;
    Ok(decode_stamp(U256::from_be_bytes(word.0)))
}

/// Stamp V. IO: one storage write of V (a cheatcode write: no block, no
/// journal entry, no mark).
pub(crate) async fn write_stamp(v: &Rpc, stamp: Stamp) -> diorama_devnet::Result<()> {
    v.anvil_set_storage_at(CANARY_ADDRESS, STAMP_SLOT, B256::from(encode_stamp(stamp)))
        .await?;
    Ok(())
}

/// The stamp's word: `followed + 1` in the low 64 bits (zero is "never
/// stamped", the canary's rule) and `scanned` in the next 64. Pure.
fn encode_stamp(stamp: Stamp) -> U256 {
    U256::from_limbs([stamp.followed + 1, stamp.scanned, 0, 0])
}

/// Decode the stamp's word: `None` for a zero word and for a word with
/// anything above its two fields. Pure.
fn decode_stamp(value: U256) -> Option<Stamp> {
    let [followed, scanned, 0, 0] = *value.as_limbs() else {
        return None;
    };
    Some(Stamp {
        followed: followed.checked_sub(1)?,
        scanned,
    })
}

/// The canary word's encoding: `pin + 1`. A raw zero would make a genesis pin
/// (0 — a legitimate fork base) indistinguishable from "never stamped", so a
/// chain forked at block 0 could never read its canary back (measured: the
/// driver reconciled on every pass, rewriting the word forever).
fn encode_canary(pin: u64) -> U256 {
    U256::from(pin + 1)
}

/// Decode the canary word: `None` for a zero word (never stamped) or a
/// foreign word that does not fit a block number.
fn decode_canary(value: U256) -> Option<u64> {
    u64::try_from(value).ok()?.checked_sub(1)
}

#[cfg(test)]
mod tests {
    use super::{decode_canary, decode_stamp, encode_canary, encode_stamp, Stamp};
    use alloy_primitives::U256;

    /// Law: the follow stamp round-trips both of its fields, a follow at
    /// block 0 included, and a word the engine did not write is no stamp:
    /// the zero word (never stamped) and a word with bits above the two
    /// fields.
    #[test]
    fn the_follow_stamp_round_trips_and_a_foreign_word_is_none() {
        for stamp in [Stamp { followed: 0, scanned: 0 }, Stamp { followed: 41_000_123, scanned: 41_000_456 }, Stamp { followed: 7, scanned: u64::MAX }] {
            assert_eq!(decode_stamp(encode_stamp(stamp)), Some(stamp));
        }
        assert_eq!(decode_stamp(U256::ZERO), None, "never stamped");
        assert_eq!(decode_stamp(U256::from_limbs([0, 9, 0, 0])), None, "no follow field");
        assert_eq!(decode_stamp(U256::from_limbs([8, 9, 1, 0])), None, "a foreign word");
        assert_eq!(decode_stamp(U256::MAX), None, "a foreign word");
    }

    /// The encoding's whole point: a genesis pin round-trips (a raw word
    /// cannot — zero means unstamped), and unstamped/foreign words decode to
    /// `None` (the epoch rule then reconciles).
    #[test]
    fn the_canary_round_trips_including_genesis() {
        assert_eq!(decode_canary(encode_canary(0)), Some(0));
        assert_eq!(decode_canary(encode_canary(1)), Some(1));
        assert_eq!(decode_canary(encode_canary(20_000_000)), Some(20_000_000));
        assert_eq!(decode_canary(U256::ZERO), None, "unstamped");
        assert_eq!(decode_canary(U256::MAX), None, "a foreign word");
    }
}
