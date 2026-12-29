//! The venue engine's context: V's client, the devnet plane (registry,
//! journal, cursor state, admin gauges and flags) as one [`Plane`] — the same
//! bundle the mainnet engine embeds — and the venue's own metrics.
//!
//! Narrow by construction: the context carries exactly the sections the venue
//! profile reads (the run path moves them out of the instance), so a venue
//! build never sees the mainnet sections and vice versa. The divergence set
//! itself lives in the mirror bundle (`profile.rs`): the context only assembles
//! it. One client handle per endpoint (`Arc`): the context, the source views,
//! the composer's target and the driver all reference the same objects.
use crate::window::error::{Error, Result};
use crate::window::metrics::WindowMetrics;
use diorama_anvil::Rpc;
use diorama_config::{Endpoints, EngineSection};
use diorama_devnet::drift::Drift;
use diorama_devnet::engine::{Engine, EngineCore};
use diorama_devnet::metrics::Registry as _;
use diorama_devnet::plane::Plane;
use diorama_devnet::probes::ProbeOutcome;
use diorama_devnet::scan::ScanWalk;
use diorama_devnet::source::Source;
use diorama_devnet::spine::Mirror;
use futures_util::future::BoxFuture;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::Duration;

pub struct Ctx {
    /// The engine's section (cadence, chunk size, probes, http) — the same
    /// `[engine]` section every chain unit carries, read for this
    /// profile's fields.
    pub(crate) engine: EngineSection,
    /// The id V answers on the wire (its `[chains]` row's `evm_chain_id`, the mirror
    /// rule's 900000999): the boot and post-reset chain asserts pin it. The
    /// source V forks is still chain 999.
    pub(crate) evm_chain_id: u64,
    /// The chain the fork mirrors, by its real id (its `[chains]` row's
    /// `id`): the source endpoints must serve it.
    pub(crate) source_chain_id: u64,
    /// The fork's name in every fault it raises (`anvil-<label>`).
    pub(crate) fork: &'static str,
    /// The target chain's client (the local devnet, forking chain 999).
    pub(crate) target_rpc: Arc<Rpc>,
    /// The fork source V derives from (the unshadow re-sync truth at the pin).
    pub(crate) source_rpc: Arc<Rpc>,
    /// V's fork pin ([`diorama_devnet::pin::PIN_UNRESOLVED`] until the
    /// driver's reconcile resolves it): the anchor the pinned source reads at
    /// (V's base state *is* the source's state at the pin) and the driver's
    /// epoch key. Shared with the source, set by the driver's reconcile.
    pub(crate) pin: Arc<AtomicU64>,
    /// The mirror bundle: the HL public API as the truth (hand-back and follow
    /// views), the pin canary, the declared scope, and the policies (see
    /// `profile.rs` — the divergence set, in the profile's own folder).
    pub(crate) mirror: Arc<dyn Mirror>,
    /// The composer's target side: V itself (shared with the anvil handle).
    pub(crate) target: Arc<dyn Source>,
    /// The devnet plane: the shadow registry, the journal, the cursor state,
    /// the shared admin gauges and flags — the same bundle the mainnet engine
    /// embeds. The venue never freezes and has no clock offset; those fields
    /// keep the shared surface's shape (documented on the plane).
    pub(crate) plane: Plane,
    /// The venue's own gauges/counters.
    pub(crate) follow_metrics: WindowMetrics,
    /// The shared forensic log (`drift.jsonl`, one home for both mirrors):
    /// the follow's anomalies — a gap-guard pause, a source reorg, uncovered
    /// log emitters — the mainnet applier's counterpart.
    pub(crate) drift: Drift,
    /// The uncovered emitters the drift log has already carried. The counter
    /// counts every window; only emitters *new* to the log are written —
    /// a busy chain's narrow scope would otherwise write one line per window
    /// forever (measured live: ~40 emitters per window, mostly different
    /// bots). A restart re-reports the first window's set once.
    pub(crate) uncovered_seen: std::sync::Mutex<std::collections::HashSet<String>>,
    /// The turn to put source state on V. Two tasks do it — a follow window
    /// and a feed's release — and each reads the source, then writes V; held
    /// from the read through the write, the turn keeps one task's older read
    /// from landing over the other's newer one.
    pub(crate) source_turn: tokio::sync::Mutex<()>,
    /// The named feeds `/admin/feed` serves and the holds a scenario has on
    /// them (the oracle words the follow mirrors).
    pub(crate) feeds: crate::window::feeds::NamedFeeds,
    /// The source head's base fee as the follow last read it (wei; 0 until
    /// a read): V's next block takes it (`driver::base_fee_loop`).
    pub(crate) source_base_fee: std::sync::atomic::AtomicU64,
}

impl Ctx {
    /// Build the context. Every boundary that must exist for the driver to be
    /// correct is fallible here (clients, state files): a missing boundary is
    /// a boot error naming it, never a degraded start.
    pub fn new(
        mut cfg: diorama_config::Unit,
        source_urls: &Endpoints,
        v_url: &str,
    ) -> Result<Self> {
        let own = cfg.take_chain()?;
        let (evm_chain_id, engine) = (own.row.evm_chain_id, own.engine);
        let source_chain_id = own.row.id;
        let fork: &'static str = Box::leak(format!("anvil-{}", engine.bundle.label).into_boxed_str());
        let feeds = crate::window::feeds::NamedFeeds::new(&engine)?;
        let plane = Plane::from_engine(&engine)?;
        plane.own_whole(cfg.owned_whole_on_write())?;
        let drift = Drift::from_engine(&engine)?;
        // The engine's configured RPC budget, the same one the source reads
        // use: V is a local anvil and the public source is the slow side.
        let pool = diorama_devnet::engine::source_pool(&cfg, source_urls)?;
        let timeout = Duration::from_secs(engine.source.request_timeout_secs);
        let (source_rpc, target_rpc) = diorama_devnet::engine::build_clients(pool, v_url, timeout)?;
        let uncovered_seen = std::sync::Mutex::new(std::collections::HashSet::new());
        let follow_metrics = WindowMetrics::default();
        let wiring = crate::window::profile::build(
            &engine,
            crate::window::profile::Deps {
                state: plane.state.clone(),
                source_rpc: source_rpc.clone(),
                target_rpc: target_rpc.clone(),
                watch: cfg.watch_set(),
                keyed: cfg.watch_keyed(),
            },
        );
        Ok(Self {
            engine,
            evm_chain_id,
            source_chain_id,
            fork,
            target_rpc,
            source_rpc,
            pin: wiring.pin,
            mirror: wiring.mirror,
            target: wiring.target,
            plane,
            follow_metrics,
            drift,
            uncovered_seen,
            source_turn: tokio::sync::Mutex::new(()),
            feeds,
            source_base_fee: std::sync::atomic::AtomicU64::new(0),
        })
    }
}

#[cfg(test)]
impl Ctx {
    /// The follower's context for a law: the tracked HyperEVM unit over the
    /// given source and fork, its state under a scratch directory named for
    /// the law (returned beside it). IO: the unit file, the scratch
    /// directory.
    pub(crate) fn for_law(law: &str, source: &str, fork: &str) -> (Self, std::path::PathBuf) {
        Self::for_law_timed(law, source, fork, None)
    }

    /// [`Self::for_law`] with the clients' request timeout set (seconds).
    pub(crate) fn for_law_timed(
        law: &str,
        source: &str,
        fork: &str,
        request_timeout_secs: Option<u64>,
    ) -> (Self, std::path::PathBuf) {
        let unit = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/units/hyperevm/unit.toml");
        let (mut cfg, _) = diorama_config::Unit::inspect(&unit).unwrap();
        let dir = std::env::temp_dir().join(format!("diorama-chain-window-{law}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = cfg.engine.as_mut().unwrap();
        engine.state_dir = dir.clone();
        engine.journal.dir = dir.join("journal");
        if let Some(secs) = request_timeout_secs {
            engine.source.request_timeout_secs = secs;
        }
        let sources = Endpoints::parse([source.to_string()]).unwrap();
        (Self::new(cfg, &sources, fork).unwrap(), dir)
    }
}

/// The shell's view of this context (`diorama_devnet::engine::Engine`): the
/// facts that differ, in one place — the chain (V), the source URL, the
/// journal semantics (the engine's own writes), the probes, the counters,
/// the status document, and the metric exposition. The admin surface, the
/// epoch re-pin, the boot asserts, the HTTP surface and the service tail are
/// the shell's.
impl Engine for Ctx {
    type Error = Error;
    type Status = crate::window::http::StatusResponse;

    /// V's gap latch bounds the windows; the follow keeps applying.
    fn gap_latch(&self) -> &'static str {
        "catching_up"
    }

    fn core(&self) -> EngineCore<'_> {
        EngineCore {
            plane: &self.plane,
            mirror: &self.mirror,
            target: &self.target_rpc,
            source: &self.source_rpc,
            engine: &self.engine,
        }
    }

    fn probes_now(&self) -> BoxFuture<'_, Result<ProbeOutcome>> {
        Box::pin(crate::window::driver::probes_now(self))
    }

    fn record_scan(&self, walk: &ScanWalk) {
        self.follow_metrics.record_scan(
            walk,
            &self.follow_metrics.shadow_scanned_blocks,
            &self.follow_metrics.shadow_skipped_empty_blocks,
        );
    }

    fn profile_metrics(&self) -> String {
        let mut out = self.follow_metrics.render();
        diorama_anvil::render_upstream_headers(&mut out);
        diorama_anvil::render_upstream(&mut out, "source", self.source_rpc.pool());
        out
    }

    fn status(&self) -> BoxFuture<'_, Result<Self::Status>> {
        Box::pin(crate::window::http::status_doc(self))
    }
}
