//! The poll-window follower's wiring: the [`Bundle`] filled from the unit's
//! rows (`Bundle::of`: the label, clock, mining, probes and journal of
//! `[engine.bundle]`, the gap guard of `[engine.loops]`) with what this
//! follower builds itself — two views of the public source (the pin-exact
//! truth and the forward-reading follow: the pin guard would refuse the
//! follow's reads), the pin canary, the declared scope.
//!
//! The composer itself is generic (`diorama_devnet::bal::compose`): it
//! synthesizes the window's BAL from its envelopes, the declared closures and
//! reads.
use crate::window::reset::PinCanary;
use diorama_config::EngineSection;
use diorama_devnet::cow::Scope;
use diorama_devnet::source::Source;
use diorama_devnet::spine::{Bundle, Mirror, ResetDetector};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

/// The engine's build step (the profile's wiring, kept beside the bundle so
/// `ctx.rs` reads as assembly).
pub struct Wiring {
    pub mirror: Arc<dyn Mirror>,
    /// V's fork pin, shared with the spine's [`PinnedSource`].
    pub pin: Arc<AtomicU64>,
    /// The composer's target side: V itself (shared with the anvil handle).
    pub target: Arc<dyn Source>,
}

/// What the wiring needs: the spine's one `ProfileDeps` (the mainnet
/// profile's `Deps` is the same struct — the roles, not the chains, name the
/// fields).
pub use diorama_devnet::spine::ProfileDeps as Deps;

pub fn build(engine: &EngineSection, deps: Deps) -> Wiring {
    let Deps {
        state,
        source_rpc,
        target_rpc,
        watch,
        keyed,
    } = deps;
    let pin = Arc::new(AtomicU64::new(diorama_devnet::pin::PIN_UNRESOLVED));
    let source: Arc<dyn Source> = crate::window::source::pinned(source_rpc.clone(), pin.clone());
    let follow: Arc<dyn Source> = crate::window::source::follow(source_rpc, state.clone());
    let reset: Arc<dyn ResetDetector> = Arc::new(PinCanary::new(state));
    let scope = Scope::from_config(watch, &engine.closures).with_keyed(keyed);
    let target: Arc<dyn Source> = diorama_devnet::source::target(target_rpc);
    let mirror: Arc<dyn Mirror> = Arc::new(Bundle::of(engine, (source, follow), reset, scope));
    Wiring {
        mirror,
        pin,
        target,
    }
}
