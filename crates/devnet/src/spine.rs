//! The spine's divergence seams: the decisions that may differ per mirror,
//! each an interface the shared pipeline consumes — so the pipeline itself has
//! none.
//!
//! 1. the truth followed ([`crate::source::Source`]: reth | the HL public API);
//! 2. the BAL rung ([`crate::bal::compose`]: native | synthesized — the
//!    generic composer selects it from the source's declared capabilities);
//! 3. the reset signal ([`ResetDetector`]);
//! 4. the clock rule ([`ClockPolicy`]);
//! 5. block production ([`MinePolicy`]);
//! 6. probe cadence ([`ProbeSchedule`]).
//!
//! The policies' values are a chain unit's rows (`[engine.bundle]`,
//! `diorama_config::bundle`): the profiles fill the bundle from them.
//!
//! [`Mirror`] bundles them: one object per mirror, implemented in that
//! mirror's own folder (`crates/mainnet`, `crates/venue`), holding the
//! profile's wiring and reading its label, sources, reset detector, policies
//! and scope. COW ([`crate::cow`]) and everything after are shared.
use crate::cow::Scope;
use diorama_config::bundle::{ClockPolicy, JournalScope, MinePolicy, ProbeSchedule};
use crate::error::Result;
use crate::source::Source;
use diorama_anvil::Rpc;
use diorama_config::EngineSection;
use futures_util::future::BoxFuture;
use std::sync::Arc;

/// What a profile's `build` needs (the context assembles it): the shared
/// state handle, the source and target endpoints, the watch set. The field
/// names are the roles, not the chains — each profile passes its own handles
/// (reth / the HL public API; T / V).
pub struct ProfileDeps {
    pub state: crate::shared::Shared<crate::state::StateFile>,
    pub source_rpc: Arc<Rpc>,
    pub target_rpc: Arc<Rpc>,
    pub watch: std::collections::HashSet<alloy_primitives::Address>,
}

/// One mirror's divergence bundle — the single object the engines read
/// everything profile-specific through. The implementations live in the
/// mirror folders; this crate never names one.
pub trait Mirror: Send + Sync {
    /// The chain tag facts and drift entries carry (the unit's
    /// `[engine.bundle] label`).
    fn label(&self) -> &'static str;
    /// The truth for state reads (re-sync/hand-back): reth at a block | the
    /// fork source at the pin.
    fn source(&self) -> &Arc<dyn Source>;
    /// The composer's read side: the same object as [`Self::source`] unless a
    /// mirror's follow reads differ from its truth reads — the venue's
    /// latest-reading source, whose pin guard would refuse the follow's reads
    /// (reth serves both roles on the mainnet, so the default is exact there).
    fn follow_source(&self) -> &Arc<dyn Source> {
        self.source()
    }
    /// The reset seam: how a chain reset is witnessed.
    fn reset(&self) -> &Arc<dyn ResetDetector>;
    /// The profile's decisions, as data.
    fn policies(&self) -> Policies;
    /// What this deployment's journal holds — the rewind's semantics, data
    /// (see [`JournalScope`]).
    fn journal_scope(&self) -> JournalScope;
    /// What the mirror keeps fresh: the watch set and declared closures the
    /// composer plans from and the COW filter keeps.
    fn scope(&self) -> &Scope;
}

/// The divergence bundle — the spine's own struct, one per mirror. The
/// profiles *fill* it (their choices are data, which is the whole point of
/// the seam list above), so [`Mirror`] has exactly one implementation and the
/// profiles carry no accessor bodies.
pub struct Bundle {
    pub label: &'static str,
    pub source: Arc<dyn Source>,
    /// The composer's read side: the same object as [`Self::source`] unless
    /// the mirror's follow reads differ (the venue's latest-reading source,
    /// whose pin guard would refuse the follow's reads). The profiles pass a
    /// clone when one object serves both roles.
    pub follow_source: Arc<dyn Source>,
    pub reset: Arc<dyn ResetDetector>,
    pub policies: Policies,
    pub journal_scope: JournalScope,
    pub scope: Scope,
}

impl Bundle {
    /// A unit's bundle: its label and journal scope from its rows
    /// (`[engine.bundle]`), its policies ([`Policies::of`]), and the profile's
    /// own wiring (the truth and follow sources, the reset detector, the
    /// scope). The label is read once at boot and lives for the process.
    pub fn of(
        engine: &EngineSection,
        (source, follow_source): (Arc<dyn Source>, Arc<dyn Source>),
        reset: Arc<dyn ResetDetector>,
        scope: Scope,
    ) -> Self {
        Self {
            label: Box::leak(engine.bundle.label.clone().into_boxed_str()),
            source,
            follow_source,
            reset,
            policies: Policies::of(engine),
            journal_scope: engine.bundle.journal,
            scope,
        }
    }
}

impl Mirror for Bundle {
    fn label(&self) -> &'static str {
        self.label
    }

    fn source(&self) -> &Arc<dyn Source> {
        &self.source
    }

    fn follow_source(&self) -> &Arc<dyn Source> {
        &self.follow_source
    }

    fn reset(&self) -> &Arc<dyn ResetDetector> {
        &self.reset
    }

    fn policies(&self) -> Policies {
        self.policies
    }

    fn journal_scope(&self) -> JournalScope {
        self.journal_scope
    }

    fn scope(&self) -> &Scope {
        &self.scope
    }
}

/// What a reset check saw — the witness, not just a boolean: the evidence
/// decides what an operator reads and what the fact stream reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetSignal {
    /// The cursor still belongs to this chain instance.
    Steady,
    /// The cursor's position is stale: it sits below the chain's fork base
    /// (a re-pin moved the base past it).
    BaseMoved { base: Option<u64>, cursor: u64 },
    /// The cursor's block no longer carries its recorded hash.
    HashMismatch {
        block: u64,
        expected: alloy_primitives::B256,
        found: Option<alloy_primitives::B256>,
    },
    /// The recorded chain instance's canary word is gone or foreign (the
    /// venue's witness: heights below a fork's pin resolve to the source, so
    /// cursor hashes are unsound there — ADR 0002). `expected` is the
    /// registry's recorded epoch pin; `found` is what the witness saw (the
    /// detector answers with the canary's decoded pin; a caller that
    /// re-derives the witness from the chain answers with its current pin).
    PinMismatch {
        expected: Option<u64>,
        found: Option<u64>,
    },
}

/// The detector's signal as the fact's witness, with the log line that names
/// what was seen — one home, so the fact and the wording cannot drift between
/// the mirrors (the mainnet's cursor-hash detector answers three of the
/// variants, the venue's canary one; each detector is defensive about the
/// others, and every non-`Steady` signal is a reset by definition).
/// `Steady` = no reset at all: `None`.
pub fn witness_for(signal: ResetSignal) -> Option<crate::facts::ResetWitness> {
    use crate::facts::ResetWitness;
    match signal {
        ResetSignal::Steady => None,
        ResetSignal::BaseMoved { base, cursor } => {
            tracing::warn!(
                ?base,
                cursor,
                "cursor below the fork base (re-pin) - reconciling"
            );
            Some(ResetWitness::Position { base, cursor })
        }
        ResetSignal::HashMismatch {
            block,
            expected,
            found,
        } => {
            tracing::warn!(
                block,
                ?expected,
                ?found,
                "cursor hash not found on chain (reset or re-pin) - reconciling"
            );
            Some(ResetWitness::Hash {
                block,
                expected,
                found,
            })
        }
        ResetSignal::PinMismatch { expected, found } => {
            tracing::warn!(
                ?expected,
                ?found,
                "chain instance mismatch (the canary is gone or foreign) - reconciling"
            );
            Some(ResetWitness::Pin { expected, found })
        }
    }
}

/// How a chain reset is detected. The detector is self-sufficient: it holds
/// the state whose expectation it validates (the cursor or the recorded
/// instance), reads the chain, and answers with the witness. Each mirror's
/// detector lives in its own folder — `crates/mainnet/src/reset.rs` (the
/// cursor hash; a cursor below the fork base is stale by position) and
/// `crates/venue/src/reset.rs` (the pin canary: the recorded instance's
/// storage word must read back its pin).
pub trait ResetDetector: Send + Sync {
    fn detect<'a>(&'a self, target: &'a Rpc) -> BoxFuture<'a, Result<ResetSignal>>;
}

/// The steady detector: never a reset. The identity element of the
/// `ResetDetector` algebra — the profiles' tests use it (one home for the
/// copies that stood in each profile's test module and this one's).
pub struct NoReset;

impl ResetDetector for NoReset {
    fn detect<'a>(&'a self, _target: &'a Rpc) -> BoxFuture<'a, Result<ResetSignal>> {
        Box::pin(async { Ok(ResetSignal::Steady) })
    }
}

/// The profile's decisions, as data — the only per-profile behavior.
#[derive(Debug, Clone, Copy)]
pub struct Policies {
    pub clock: ClockPolicy,
    pub mine: MinePolicy,
    pub probes: ProbeSchedule,
    /// Rounds of prepend (devnet txs mined before the source's writes land):
    /// the mainnet profile's configured round budget (a steady stream must
    /// not starve the parent block); `None` on V, which never prepends —
    /// mining drains the pool every pass (`MinePolicy::PoolDrain`).
    pub prepend_rounds: Option<u8>,
    /// Pause when the follow head runs this far ahead; `None` = no guard.
    pub gap: Option<u64>,
}

impl Policies {
    /// A unit's policies: its clock, mining and probe rows
    /// (`[engine.bundle]`), its prepend round budget (`[engine.loops]
    /// prepend_rounds`: a tx arriving mid-apply would be mined against a
    /// state its gas was never estimated on, measured ~5 % short and
    /// reverted, so the pool is drained first, bounded so a steady stream
    /// cannot starve the parent block; 0 = never) and its gap guard
    /// (`max_gap_blocks`; a rebased cursor gets the 10,064-block replay bound
    /// instead, the caller's branch).
    pub fn of(engine: &EngineSection) -> Self {
        let (bundle, loops) = (&engine.bundle, &engine.loops);
        Self {
            clock: bundle.clock,
            mine: bundle.mine,
            probes: bundle.probes,
            prepend_rounds: (loops.prepend_rounds > 0).then_some(loops.prepend_rounds),
            gap: Some(loops.max_gap_blocks),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cow::{Scope, WatchSet};
    use crate::source::{RawSource, Source};
    use std::collections::HashSet;
    use std::sync::Arc;

    /// The bundle reports exactly what it was built with — the label, the two
    /// source roles, the policies, and the journal scope (the newest
    /// divergence row: it drives `/admin/rewind`).
    #[test]
    fn a_bundle_reports_what_it_was_built_with() {
        let rpc =
            Arc::new(Rpc::new("http://127.0.0.1:1", std::time::Duration::from_secs(1)).unwrap());
        let source: Arc<dyn Source> = Arc::new(RawSource::target(rpc));
        let bundle = Bundle {
            label: "t",
            source: Arc::clone(&source),
            follow_source: Arc::clone(&source),
            reset: Arc::new(NoReset),
            policies: Policies {
                clock: ClockPolicy::AlignToSource,
                mine: MinePolicy::PerAppliedBlock,
                probes: ProbeSchedule::PerBlock,
                prepend_rounds: Some(3),
                gap: Some(32),
            },
            journal_scope: JournalScope::ParentBeforeValues,
            scope: Scope::new(WatchSet::new(HashSet::new()), Vec::new()),
        };
        assert_eq!(bundle.label(), "t");
        assert!(Arc::ptr_eq(bundle.source(), &source));
        assert_eq!(bundle.policies().gap, Some(32));
        assert_eq!(
            bundle.journal_scope(),
            JournalScope::ParentBeforeValues
        );
    }

    /// The divergence table as the tracked units' rows: each chain's bundle
    /// is its file's values (the label, the clock, mining, probes, prepend
    /// and the journal), and the same keys on both.
    #[test]
    fn the_tracked_units_rows_are_their_bundles() {
        let engine = |name: &str| {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../config/units/{name}/unit.toml"));
            let (mut unit, _) = diorama_config::Unit::inspect(&path).unwrap();
            unit.take_chain().unwrap().engine
        };
        let rpc = Arc::new(Rpc::new("http://127.0.0.1:1", std::time::Duration::from_secs(1)).unwrap());
        let source: Arc<dyn Source> = Arc::new(RawSource::target(rpc));
        let scope = || Scope::new(WatchSet::new(HashSet::new()), Vec::new());
        let parent = Bundle::of(&engine("ethereum"), (Arc::clone(&source), Arc::clone(&source)), Arc::new(NoReset), scope());
        let p = parent.policies();
        assert_eq!((parent.label(), p.clock, p.mine, p.probes), ("t", ClockPolicy::AlignToSource, MinePolicy::PerAppliedBlock, ProbeSchedule::PerBlock));
        assert!(p.prepend_rounds.is_some());
        assert_eq!(parent.journal_scope(), JournalScope::ParentBeforeValues);
        let window = Bundle::of(&engine("hyperevm"), (Arc::clone(&source), source), Arc::new(NoReset), scope());
        let p = window.policies();
        assert_eq!((window.label(), p.clock, p.mine, p.probes), ("v", ClockPolicy::Native, MinePolicy::PoolDrain, ProbeSchedule::LiveParity));
        assert_eq!(p.prepend_rounds, None, "a zero round budget never prepends");
        assert_eq!(window.journal_scope(), JournalScope::OwnWrites);
    }
}
