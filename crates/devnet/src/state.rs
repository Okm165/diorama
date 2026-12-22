//! Engine cursor persistence + rebase detection.
//!
//! The cursor is what makes restarts and re-pins safe:
//!   - a normal restart resumes at cursor+1 after verifying that the chain still
//!     has the cursor block with the recorded hash;
//!   - a chain reset (re-pin drill, wiped state) is detected by the same check
//!     and the cursor rebases to the chain head;
//!   - `reth_last_hash` detects upstream reorgs between consecutive blocks.
use crate::error::Result;
use crate::store;
use alloy_primitives::{Address, B256};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChainCursor {
    pub block: u64,
    /// The block's hash: the chain-instance check (a cursor whose block no
    /// longer carries this hash belongs to a chain that was reset).
    pub hash: B256,
    /// First block this chain ever processed in the current epoch (pin+1 in
    /// practice); used for the pin-age metric.
    pub first_block: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Persisted {
    /// The devnet chain's cursor: T on the mainnet profile, V on the venue
    /// profile. One field, both profiles — the chain is the profile's, the
    /// cursor's meaning is the same.
    #[serde(default)]
    pub devnet: Option<ChainCursor>,
    /// Hash of the last processed source block (the reorg continuity check on
    /// both mirrors: the mainnet applier's parent hash, the venue's follow
    /// window).
    #[serde(default)]
    pub source_last_hash: Option<B256>,
    /// Height of the last processed source block (continuity check guard).
    #[serde(default)]
    pub source_last_block: Option<u64>,
    /// That block's own timestamp (seconds): the moment the devnet has
    /// applied. The venue sims hold their real venues' values to the oldest
    /// such moment across the followed chains (`GET /applied`;
    /// `diorama_market::moment`). Absent in pre-moment state files until the
    /// next block is applied.
    #[serde(default)]
    pub source_last_time: Option<u64>,
    /// The highest source block a mirrored state read was answered at, on a
    /// source that serves only its latest state (the venue's follow; a source
    /// that serves history reads each window at its own block and leaves this
    /// absent). It runs ahead of `source_last_block` — the window's logs end
    /// at one block, the state is whatever head answered — and no later read
    /// may be answered from a head behind it.
    #[serde(default)]
    pub source_state_block: Option<u64>,
    /// Fork pin of the current epoch (anvil forkBlockNumber). A change starts
    /// a new epoch: the shadow registry is cleared (marks *and* values - the
    /// old base's derivations must not be replayed onto the moved base) and
    /// the product re-creates its positions from its own journal.
    #[serde(default)]
    pub epoch_pin: Option<u64>,
    /// The devnet's clock offset (seconds ahead of mainnet, `/admin/time`).
    /// Persisted: T's blocks carry it, so a restart must keep it or
    /// time-dependent contracts see a clock behind their own state.
    #[serde(default)]
    pub time_offset_seconds: Option<u64>,
    /// The watched accounts whose every source change since the fork pin is
    /// on the devnet up to the cursor (the mainnet applier's record; see
    /// [`crate::adopt`]). A watched account outside it was added to a running
    /// mirror and is adopted before it joins. Absent in a state file written
    /// before the record existed: no account is known to be covered.
    #[serde(default)]
    pub covered: Option<BTreeSet<Address>>,
}

/// The cursor file's pre-rename keys (`t`, `reth_last_hash`,
/// `reth_last_block`): no state file since epoch a7def46 carries them.
const RETIRED: store::Retired = store::Retired {
    keys: &["t", "reth_last_hash", "reth_last_block"],
    since: "the cursor's 2026 rename (epoch a7def46 wrote none)",
};

pub struct StateFile {
    path: PathBuf,
    pub data: Persisted,
}

impl StateFile {
    /// Load the cursor file ([`crate::store`]'s three answers: **absent** is
    /// first boot; an **IO fault** is not emptiness — a cursor that cannot be
    /// read must be fixed, not silently re-derived; **corrupt** bytes die
    /// here, with the path named, because a silently defaulted cursor would
    /// re-run or skip blocks with no trace of why).
    pub fn open(path: PathBuf) -> Result<Self> {
        let data = store::load_current(&path, crate::CURSOR_ARTIFACT, RETIRED)?.unwrap_or_default();
        Ok(Self { path, data })
    }
}

impl crate::shared::Shared<StateFile> {
    /// Save the cursor file. The bytes are encoded under the lock and written
    /// after it is released ([`crate::shared::Shared::save_with`]): `/status`
    /// reads the cursor under the same lock and must not wait for the disk.
    pub fn save(&self) -> Result<()> {
        self.save_with(
            |file| {
                let bytes = store::encode(&file.data, crate::CURSOR_ARTIFACT)?;
                Ok((file.path.clone(), bytes))
            },
            |(path, bytes)| store::save_bytes(&path, &bytes, crate::CURSOR_ARTIFACT),
        )
    }
}

/// The state file's named accessors — one definition per field, on the shared
/// handle itself: every read and write of the cursor, the follow markers, the
/// epoch pin and the clock offset goes through them (the engines' contexts,
/// the reset detectors and the admin surface alike). The field names are
/// serde's (`devnet` is the chain's cursor on both profiles); the accessors
/// carry the meaning.
impl crate::shared::Shared<StateFile> {
    /// The devnet chain's cursor (T-height on the mainnet — one block per
    /// applied parent — V's on the venue).
    pub fn cursor(&self) -> Result<Option<ChainCursor>> {
        Ok(self.lock()?.data.devnet.clone())
    }

    pub fn set_cursor(&self, cursor: ChainCursor) -> Result<()> {
        self.lock()?.data.devnet = Some(cursor);
        Ok(())
    }

    /// Forget the cursor (a re-pin/rebase: the chain instance moved, the old
    /// height means nothing on the new base).
    pub fn clear_cursor(&self) -> Result<()> {
        self.lock()?.data.devnet = None;
        Ok(())
    }

    /// The highest source block composed onto the devnet (absent until the
    /// first anchor).
    pub fn source_last_block(&self) -> Result<Option<u64>> {
        Ok(self.lock()?.data.source_last_block)
    }

    /// That block's hash (the reorg-continuity anchor).
    pub fn source_last_hash(&self) -> Result<Option<B256>> {
        Ok(self.lock()?.data.source_last_hash)
    }

    /// Record the source block the devnet now mirrors. Height, hash and time
    /// are one anchor (the reorg-continuity check reads the pair, the mirror
    /// moment the time; a reorg clears it whole), so they are written
    /// together — never one without the others.
    pub fn set_source_last(&self, n: u64, hash: B256, time: u64) -> Result<()> {
        let mut state = self.lock()?;
        state.data.source_last_block = Some(n);
        state.data.source_last_hash = Some(hash);
        state.data.source_last_time = Some(time);
        Ok(())
    }

    /// The source block the devnet has applied and its time (`None` before
    /// the first, and after a reorg cleared the anchor): the fact the mirror
    /// moment is read from.
    pub fn applied(&self) -> Result<Option<(u64, u64)>> {
        let state = self.lock()?;
        Ok(state.data.source_last_block.zip(state.data.source_last_time))
    }

    /// The highest source block a state read was answered at (absent until
    /// the first anchor): the floor of every later read.
    pub fn source_state_block(&self) -> Result<Option<u64>> {
        Ok(self.lock()?.data.source_state_block)
    }

    /// The devnet's base *is* the source's state at `n` (the anchor at a fork
    /// pin): the floor starts there, whatever an earlier epoch read.
    pub fn set_source_state_block(&self, n: u64) -> Result<()> {
        self.lock()?.data.source_state_block = Some(n);
        Ok(())
    }

    /// A state read was answered at `n`: the floor rises to it and never
    /// falls. Returns the floor now in force.
    pub fn raise_source_state_block(&self, n: u64) -> Result<u64> {
        let mut state = self.lock()?;
        let floor = state.data.source_state_block.map_or(n, |at| at.max(n));
        state.data.source_state_block = Some(floor);
        Ok(floor)
    }

    /// Forget the follow-marker pair (a detected reorg: the recorded source
    /// block no longer belongs to this chain's branch).
    pub fn clear_source_last(&self) -> Result<()> {
        let mut state = self.lock()?;
        state.data.source_last_hash = None;
        state.data.source_last_block = None;
        state.data.source_last_time = None;
        Ok(())
    }

    /// The base the registry was built against (anvil's `forkBlockNumber`): a
    /// change is a new epoch.
    pub fn epoch_pin(&self) -> Result<Option<u64>> {
        Ok(self.lock()?.data.epoch_pin)
    }

    pub fn set_epoch_pin(&self, pin: Option<u64>) -> Result<()> {
        self.lock()?.data.epoch_pin = pin;
        Ok(())
    }

    /// The devnet's clock offset (seconds ahead of the parent, persisted).
    pub fn set_time_offset_seconds(&self, seconds: u64) -> Result<()> {
        self.lock()?.data.time_offset_seconds = Some(seconds);
        Ok(())
    }

    /// The watched accounts the cursor's history covers (absent: no record).
    pub fn covered(&self) -> Result<Option<BTreeSet<Address>>> {
        Ok(self.lock()?.data.covered.clone())
    }

    pub fn set_covered(&self, covered: BTreeSet<Address>) -> Result<()> {
        self.lock()?.data.covered = Some(covered);
        Ok(())
    }
}

/// Convenience: build a `ChainCursor` from a block (the block's own number and
/// hash, plus the epoch's first processed block).
pub fn cursor_from(block: &alloy_rpc_types_eth::Block, first_block: u64) -> ChainCursor {
    ChainCursor {
        block: block.header.number,
        hash: block.header.hash,
        first_block,
    }
}

/// Advance the persisted cursor to a chain block: the epoch's `first_block` is
/// kept from the current cursor (the block itself when there is none) and the
/// state is saved — the one place both mirrors and the admin build a cursor
/// from a block (the applier's per-block step, the venue's scan, the admin's
/// reset). Returns the cursor that was written.
pub fn advance_cursor(
    state: &crate::shared::Shared<StateFile>,
    block: &alloy_rpc_types_eth::Block,
    first_fallback: u64,
) -> Result<ChainCursor> {
    let first_block = state
        .cursor()?
        .map(|c| c.first_block)
        .unwrap_or(first_fallback);
    let cursor = cursor_from(block, first_block);
    state.set_cursor(cursor.clone())?;
    state.save()?;
    Ok(cursor)
}

/// Decide which block to process next for a chain.
///
/// Replay must be contiguous. A hash-validated cursor always wins: resume at
/// cursor + 1, even when the cursor sits *behind* the chain head - that happens
/// legitimately (T's height advances independently of parent heights; a cursor
/// write can also race a restart), and jumping to `chain_head + 1` silently
/// skipped parent blocks and stalled T. A fresh or reset chain (no cursor)
/// starts at `chain_head + 1`; on first start that is the pin + 1, so the whole
/// pin window is replayed as the warm-up.
pub fn next_block(cursor: Option<&ChainCursor>, chain_head: u64) -> (u64, Start) {
    match cursor {
        Some(c) => (c.block + 1, Start::Contiguous),
        None => (chain_head.saturating_add(1), Start::Rebased),
    }
}

/// Whether source block `next` breaks the follow anchor `(block, hash)` (the
/// recorded `source_last_*` pair): `next` is the block right after the
/// anchor, and its parent hash (`parent`) is not the anchor's hash. A block
/// that does not directly follow the anchor makes no claim either way (a
/// rebase, a gap the caller handles). Both drivers read it: the applier
/// clears the anchor and carries on (its writes are absolute post-values),
/// the window follow alarms and recomposes from latest; neither refuses,
/// because the source's own branch is the truth followed.
///
/// **A conflict at an anchor the source had finalized is met the same
/// way.** The rule reads no finality tag, so a mismatch below the source's
/// finalized head (a source that broke its own finality, or an endpoint now
/// serving another history) is counted and alarmed like any other
/// (`diorama_reorgs_detected_total`; the window follow's
/// `venue_source_reorg_total` and its drift row), and the follow continues
/// on the branch the source serves. The mirror does not refuse, at any
/// depth, for what it is: the devnet's own chain is never rewritten (its
/// blocks and their hashes stand, so whatever a consumer anchored on the
/// devnet still holds; only mirrored values move); the mirror keeps no
/// evidence of the old branch to weigh against its one source; and a
/// follower that stopped would stand on a branch nobody serves, with a new
/// epoch as its only way out. What it cannot heal it says: a key only the
/// orphaned blocks wrote stays until the source writes it again, which is
/// why the counters are alarms. Whether a final conflict stops work is the
/// decision of whoever holds evidence bound to that finality, read from the
/// alarm. Falsifier: a conflict after which a devnet block's hash changed.
/// Pure.
#[must_use]
pub fn reorged((block, hash): (u64, B256), next: u64, parent: B256) -> bool {
    block.checked_add(1) == Some(next) && parent != hash
}

/// Where a pass starts: the cursor's own next block (contiguous with what was
/// applied), or a rebased start — a fresh or reset chain with no cursor,
/// which replays from the pin + 1 (the warm-up) and carries the reth window's
/// limit instead of the configured gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    Contiguous,
    Rebased,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Law (audit X4 item 9: the cursor's pre-rename aliases are deleted): a
    /// cursor file still spelled `t` is refused naming the key, never read as
    /// an empty cursor (which would rebase or re-run blocks with no trace); a
    /// current file loads; a newer writer's unknown key still loads (a
    /// rollback). Mutation: the aliases deleted with a plain load reads the
    /// old file as `devnet: None`.
    #[test]
    fn a_cursor_file_in_the_retired_shape_is_refused_by_name() {
        let dir = crate::test_dir("retired-cursor");
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(&path, body).unwrap();
            path
        };
        let cursor = r#"{"block": 7, "hash": "0x0000000000000000000000000000000000000000000000000000000000000001", "first_block": 1}"#;
        let old = file("old.json", &format!(r#"{{"t": {cursor}, "reth_last_block": 6}}"#));
        let err = StateFile::open(old).err().expect("the retired shape is refused");
        assert!(matches!(err, crate::Error::Retired { key: "t", .. }), "{err}");
        let current = file("current.json", &format!(r#"{{"devnet": {cursor}, "source_last_block": 6}}"#));
        assert_eq!(StateFile::open(current).unwrap().data.devnet.map(|c| c.block), Some(7));
        let newer = file("newer.json", &format!(r#"{{"devnet": {cursor}, "a_later_field": 1}}"#));
        assert_eq!(StateFile::open(newer).unwrap().data.devnet.map(|c| c.block), Some(7), "a rollback reads on");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn resume_is_contiguous() {
        let c = ChainCursor {
            block: 100,
            hash: B256::with_last_byte(1),
            first_block: 1,
        };
        assert_eq!(next_block(Some(&c), 100), (101, Start::Contiguous));
        // a valid cursor behind the chain head still resumes right after it
        // (T's height advances independently; skipping ahead loses diffs)
        assert_eq!(next_block(Some(&c), 500), (101, Start::Contiguous));
        // and a cursor ahead of the head (chain reset) is handled by the
        // caller's hash check, which discards it
        assert_eq!(next_block(Some(&c), 50), (101, Start::Contiguous));
    }

    /// Law: the applied source block and its time are one fact. None before
    /// the first block; set together; a reorg's clear removes both (no
    /// moment, so nothing newer is shown); a pre-moment state file reads as no
    /// moment until the next block is applied.
    #[test]
    fn the_applied_block_and_its_time_are_one_fact() {
        let state = crate::shared::Shared::new("state", StateFile { path: PathBuf::from("unused"), data: Persisted::default() });
        assert_eq!(state.applied().unwrap(), None);
        state.set_source_last(26_600_114, B256::with_last_byte(7), 1_796_909_507).unwrap();
        assert_eq!(state.applied().unwrap(), Some((26_600_114, 1_796_909_507)));
        state.clear_source_last().unwrap();
        assert_eq!(state.applied().unwrap(), None);

        let old: Persisted = serde_json::from_str(r#"{"source_last_block": 5, "source_last_hash": null}"#).unwrap();
        let state = crate::shared::Shared::new("state", StateFile { path: PathBuf::from("unused"), data: old });
        assert_eq!(state.applied().unwrap(), None);
    }

    /// Law: a soft reorg is the next block's parent not being the anchor's
    /// hash; the next block on the anchor's branch continues it; a block that
    /// does not directly follow the anchor (a gap, a rebase, the last block a
    /// `u64` holds) is no claim.
    #[test]
    fn a_soft_reorg_is_a_next_block_whose_parent_is_not_the_anchor() {
        let anchor = (26_600_114, B256::with_last_byte(7));
        assert!(!reorged(anchor, 26_600_115, B256::with_last_byte(7)), "the anchor's branch continues");
        assert!(reorged(anchor, 26_600_115, B256::with_last_byte(8)), "another parent: a reorg");
        assert!(!reorged(anchor, 26_600_116, B256::with_last_byte(8)), "not the next block: no claim");
        assert!(!reorged(anchor, 26_600_114, B256::with_last_byte(8)), "the anchor itself: no claim");
        assert!(!reorged((u64::MAX, B256::ZERO), 0, B256::with_last_byte(1)), "no block follows the last height");
    }

    #[test]
    fn fresh_or_reset_chain_starts_at_head_plus_one() {
        // fresh chain at pin 900 -> 901 (the pin window is the warm-up)
        assert_eq!(next_block(None, 900), (901, Start::Rebased));
        // follow behind the chain head (reth catching up) -> still head + 1
        assert_eq!(next_block(None, 1_000), (1_001, Start::Rebased));
    }
}
