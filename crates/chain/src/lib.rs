//! `diorama-chain` — a chain unit's engine: its fork kept fresh from its
//! source, one image for every chain.
//!
//! The unit's rows choose everything that differs between chains: the
//! follower (`[engine.bundle] driver`), the spine's policies (the rest of the
//! bundle), the chain itself (its `[chains]` row), its feeds and closures.
//! The two followers are the two ways a fork can follow its source:
//!
//! - `parent`: a full node's parent blocks, one at a time — its native block
//!   access lists applied at the parent's height (the trace rung for a block
//!   that carries none), the source's aggregators bridged onto the fork, the
//!   node topped up from its consensus client;
//! - `window`: a public source's poll windows — each window's changes
//!   composed as a BAL from its envelopes, the declared closures and reads,
//!   the named feeds (the mirrored oracle words and the prints) served.
//!
//! The substrate's half is the shared crates': the devnet plane
//! (`diorama-devnet`: the shadow registry, the journal, the cursor and epoch,
//! the admin surface, the spine) and the anvil boundary (`diorama-anvil`).
#[cfg(test)]
mod fake_node;
mod parent;
mod service;
mod window;

pub use service::{main_entry, Error};
