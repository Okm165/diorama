//! A chain unit's bundle: the follower's choices as row values
//! (`[engine.bundle]`), each a closed set the spine (`diorama_devnet::spine`)
//! reads. Every chain unit carries the same keys; the chains differ in which
//! value each key holds.
//!
//! The values are the spine's own types, defined here once so a unit's file
//! can name them: the clock rule, who produces blocks, when probes run, what
//! the journal holds.
use serde::{Deserialize, Serialize};

/// `[engine.bundle]`.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BundleSection {
    /// The chain tag facts and drift entries carry (`t`, `v`).
    pub label: String,
    pub clock: ClockPolicy,
    pub mine: MinePolicy,
    pub probes: ProbeSchedule,
    pub journal: JournalScope,
}

/// The clock rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockPolicy {
    /// The applied block's context is the source's: timestamp + the plane's
    /// live offset, clamped to last+1 so a deliberate jump can never go
    /// non-monotonic. (The offset is runtime state — `/admin/time` — so it is
    /// read from the plane, not declared here.)
    AlignToSource,
    /// The target's own clock (nothing re-aligns it).
    Native,
}

/// Who produces blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MinePolicy {
    /// One target block per applied source block (the parent stream is the
    /// devnet's block cadence).
    PerAppliedBlock,
    /// Mine only when the devnet's own pool is non-empty (an idle chain stays
    /// static; the harness's mines are extra empty blocks).
    PoolDrain,
}

/// When probes run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeSchedule {
    /// After every apply (the source can serve the applied block).
    PerBlock,
    /// After every composed window, against the composed BAL (the values the
    /// composition expected are the expected side).
    LiveParity,
}

/// What a deployment's journal holds — the rewind's semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalScope {
    /// The engine's *own* writes (the deal faucet's silent storage writes),
    /// keyed by the devnet's coordinate — `/admin/rewind` undoes them.
    OwnWrites,
    /// The applier's parent before-values: a rewind restores the parent's
    /// pre-state and the applier re-derives; mixing the engine's own writes
    /// in would change what a rewind means.
    ParentBeforeValues,
}
