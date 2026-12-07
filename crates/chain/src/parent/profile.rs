//! The parent-stream follower's wiring: the [`Bundle`] filled from the unit's
//! rows (`Bundle::of`: the label, clock, mining, probes and journal of
//! `[engine.bundle]`, the prepend budget and gap guard of `[engine.loops]`)
//! with what this follower builds itself — one native source serving both the
//! truth and the follow reads (a full node answers at any block, its native
//! BAL rung with the trace fallback), the cursor-hash reset detector, the
//! whole-account scope.
//!
//! The composer itself is generic (`diorama_devnet::bal::compose`): it picks the
//! native rung from `Capabilities::native_bal` and synthesizes otherwise, so
//! the two followers differ in *data* (source, scope), not in algorithm.
use crate::parent::reset::CursorHash;
use diorama_config::EngineSection;
use diorama_devnet::cow::Scope;
use diorama_devnet::source::Source;
use diorama_devnet::spine::{Bundle, Mirror, ResetDetector};
use std::sync::Arc;

/// The engine's build step (the profile's wiring, kept beside the bundle so
/// `ctx.rs` reads as assembly).
pub struct Wiring {
    pub mirror: Arc<dyn Mirror>,
    /// The composer's target side: T itself (the synthesis rung diffs the
    /// source's values against it; the native rung does not need it).
    pub target: Arc<dyn Source>,
}

/// The wiring's inputs: the spine's one `ProfileDeps` (the venue profile's
/// `Deps` is the same struct — the roles, not the chains, name the fields).
pub use diorama_devnet::spine::ProfileDeps as Deps;

pub fn build(engine: &EngineSection, deps: Deps) -> Wiring {
    let Deps {
        state,
        source_rpc,
        target_rpc,
        watch,
    } = deps;
    let source: Arc<dyn Source> = crate::parent::source::native(source_rpc);
    let reset: Arc<dyn ResetDetector> = Arc::new(CursorHash::new(state));
    // The mainnet watches whole accounts: the BAL enumerates every changed
    // slot, so no closures are needed (the scope's slot set stays empty).
    let scope = Scope::from_config(watch, &engine.closures);
    let target: Arc<dyn Source> = diorama_devnet::source::target(target_rpc);
    Wiring {
        mirror: Arc::new(Bundle::of(engine, (Arc::clone(&source), source), reset, scope)),
        target,
    }
}
