//! The mainnet engine's context: the source's and the target's clients, the
//! devnet plane
//! (registry, journal, cursor state, admin gauges and flags) as one [`Plane`]
//! — the same bundle the venue engine embeds — and the mainnet's own metrics.
//!
//! One target chain (T, the local devnet) and one source plane (the chain-1
//! node). The spine's seams are wired here,
//! chosen at boot: the source ([`NativeSource`] — native BALs with the trace
//! rung), the reset detector (cursor hash), and the scope (whole accounts).
//! The composer itself is the spine's generic one (`diorama_devnet::bal`).
use crate::parent::error::{Error, Result};
use crate::parent::metrics::ParentMetrics;
use diorama_anvil::Rpc;
use diorama_config::{ChainSection, Endpoints, EngineSection, Unit};
use diorama_devnet::drift::Drift;
use diorama_devnet::engine::{Engine, EngineCore};
use diorama_devnet::metrics::Registry as _;
use diorama_devnet::plane::Plane;
use diorama_devnet::probes::ProbeOutcome;
use diorama_devnet::scan::ScanWalk;
use diorama_devnet::source::Source;
use diorama_devnet::spine::Mirror;
use futures_util::future::BoxFuture;
use std::sync::Arc;
use std::time::Duration;

pub struct Ctx {
    /// Whether the operator controls are served (`[unit] controls`): the
    /// feed override and pause, and the clock's offset.
    pub(crate) controls: bool,
    /// The chain's section (the source, follow policy, fork offset).
    pub(crate) chain: ChainSection,
    /// The id the fork answers on the wire (the chain's row).
    pub(crate) evm_chain_id: u64,
    /// The chain the fork mirrors, by its real id (its `[chains]` row's
    /// `id`): the source endpoints must serve it.
    pub(crate) source_chain_id: u64,
    /// The fork's name in every fault it raises (`anvil-<label>`).
    pub(crate) fork: &'static str,
    /// The engine's section (the run path moved it out of the instance: the
    /// context carries exactly the sections it reads).
    pub(crate) engine: EngineSection,
    pub(crate) target_rpc: Arc<Rpc>,
    pub(crate) source_rpc: Arc<Rpc>,
    /// The mirror bundle: the chain-1 node as source, the cursor-hash reset detector, the
    /// whole-account scope, and the policies (see `profile.rs` — the
    /// divergence set, in the profile's own folder).
    pub(crate) mirror: Arc<dyn Mirror>,
    /// The composer's target side: T itself (shared with the anvil handle).
    pub(crate) target: Arc<dyn Source>,
    /// The devnet plane: the shadow registry, the journal, the cursor state,
    /// the shared admin gauges and flags — the same bundle the venue engine
    /// embeds (one home for the wiring that must not drift).
    pub(crate) plane: Plane,
    /// The profile's own set (source/T heads, the applier's counters, the
    /// probes); rendered beside the shared admin gauges.
    pub(crate) follow_metrics: ParentMetrics,
    /// Each probe's run of mismatched blocks across the applier's per-block
    /// runs: a lag up to the chain's `follow_margin_blocks` (live, one block a
    /// slot: the margin's own duration) is an info line.
    pub(crate) probe_lags: diorama_devnet::probes::Lags,
    /// The declared lender reserves and which are past the tolerated rate
    /// gap (`crate::parent::reserves`).
    pub(crate) lenders: crate::parent::reserves::Lenders,
    /// The feed bridge's counters (shared with the bridge task; /metrics
    /// renders them whether or not the bridge is configured).
    pub(crate) feed_bridge_metrics: Arc<crate::parent::feed::FeedBridgeMetrics>,
    /// Wakes the feed bridge when the applier lands a source block. The
    /// source's feeds can only move in a block, so this is the event that
    /// makes marks follow the mirror instead of a timer. The bridge's own
    /// interval remains the reconciliation net.
    pub(crate) feed_wake: Arc<tokio::sync::Notify>,
    pub(crate) drift: Drift,
    /// The start from the pin the applier last announced
    /// (`crate::parent::driver::RebasedAt`): none while it runs from a cursor.
    pub(crate) rebased_at: std::sync::Mutex<Option<crate::parent::driver::RebasedAt>>,
}

impl Ctx {
    /// Build the context. Every boundary that must exist for the engine to be
    /// correct is fallible here (clients, state files, the drift log): a
    /// missing boundary is a boot error naming it, never a degraded start.
    pub fn new(mut cfg: Unit, source_urls: &Endpoints, target_url: &str) -> Result<Self> {
        let own = cfg.take_chain()?;
        let (chain, engine, keyed, evm_chain_id, source_chain_id) = (own.chain, own.engine, own.keyed, own.row.evm_chain_id, own.row.id);
        let fork: &'static str = Box::leak(format!("anvil-{}", engine.bundle.label).into_boxed_str());
        let plane = Plane::from_engine(&engine)?;
        plane.own_whole(cfg.owned_whole_on_write())?;
        let drift = Drift::from_engine(&engine)?;
        // The timeout is the config's: source queries race the sync. The
        // source pool carries the instance's endpoint attributes and policy.
        let pool = diorama_devnet::engine::source_pool(&cfg, source_urls)?;
        let (source_rpc, target_rpc) = diorama_devnet::engine::build_clients(
            pool,
            target_url,
            Duration::from_secs(engine.source.request_timeout_secs),
        )?;
        let wiring = crate::parent::profile::build(
            &engine,
            crate::parent::profile::Deps {
                state: plane.state.clone(),
                source_rpc: source_rpc.clone(),
                target_rpc: target_rpc.clone(),
                watch: cfg.watch_set(),
                keyed,
            },
        );
        Ok(Self {
            controls: cfg.unit.controls,
            probe_lags: diorama_devnet::probes::Lags::new(chain.follow_margin_blocks),
            chain,
            evm_chain_id,
            source_chain_id,
            fork,
            lenders: crate::parent::reserves::Lenders::new(engine.ownership.lenders.clone()),
            engine,
            target_rpc,
            source_rpc,
            mirror: wiring.mirror,
            target: wiring.target,
            plane,
            follow_metrics: ParentMetrics::default(),
            feed_bridge_metrics: Arc::new(crate::parent::feed::FeedBridgeMetrics::default()),
            feed_wake: Arc::new(tokio::sync::Notify::new()),
            drift,
            rebased_at: std::sync::Mutex::new(None),
        })
    }

    /// The source's follow head (safe/latest/finalized per config).
    pub async fn follow_head(&self) -> Result<Option<u64>> {
        Ok(self.follow_head_block().await?.map(|(number, _)| number))
    }

    /// The source's follow head and its timestamp (seconds): one read.
    pub async fn follow_head_block(&self) -> Result<Option<(u64, u64)>> {
        let tag = self.chain.follow.tag();
        let block = self
            .source_rpc
            .block_by_tag(tag, diorama_anvil::Txs::Hashes)
            .await?;
        Ok(block.map(|b| (b.header.number, b.header.timestamp)))
    }

    /// The source's follow tag (safe/latest/finalized per config) — the config's own
    /// mapping, never a second copy.
    pub fn follow_tag(&self) -> &'static str {
        self.chain.follow.tag()
    }
}

/// The shell's view of this context (`diorama_devnet::engine::Engine`): the
/// facts that differ, in one place — the chain (T), the source URL, the
/// journal semantics (the applier's parent before-values), the probes, the
/// counters, the status document, and the metric exposition. The admin
/// surface, the epoch re-pin, the boot asserts, the HTTP surface and the
/// service tail are the shell's.
impl Engine for Ctx {
    type Error = Error;
    type Status = crate::parent::http::StatusResponse;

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
        Box::pin(crate::parent::driver::probes_now(self))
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
        out.push_str(&self.feed_bridge_metrics.render());
        diorama_anvil::render_upstream_headers(&mut out);
        diorama_anvil::render_upstream(&mut out, "source", self.source_rpc.pool());
        out
    }

    fn status(&self) -> BoxFuture<'_, Result<Self::Status>> {
        Box::pin(crate::parent::http::status_doc(self))
    }
}

#[cfg(test)]
mod keyed_tests {
    use super::Ctx;
    use alloy_eips::eip7928::{AccountChanges, BlockAccessIndex, SlotChanges, StorageChange};
    use alloy_primitives::{address, Address, U256};
    use diorama_devnet::cow::filter_bal;
    use diorama_devnet::shadow::Shadow;

    /// Law: the context the service runs keeps a modelled holder's key of a
    /// keyed token and drops a stranger's. The keys are derived from the
    /// engine section, which the context moves out of the unit to build
    /// itself; a derivation read after the move would find no mappings, and
    /// USDC and USDT would follow their plain words alone (aEthUSDT's balance
    /// would keep the pin's value while mainnet's moves). So the law
    /// builds the context the service builds, not a scope from an unmoved
    /// unit.
    #[test]
    fn the_running_context_follows_a_modelled_holders_key_of_a_keyed_token() {
        let unit = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/units/ethereum/unit.toml");
        let (mut cfg, _) = diorama_config::Unit::inspect(&unit).unwrap();
        let dir = std::env::temp_dir().join(format!("diorama-chain-keyed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = cfg.engine.as_mut().unwrap();
        engine.state_dir = dir.clone();
        engine.journal.dir = dir.join("journal");
        let nowhere = "http://127.0.0.1:1";
        let sources = diorama_config::Endpoints::parse([nowhere.to_string()]).unwrap();
        let ctx = Ctx::new(cfg, &sources, nowhere).unwrap();

        let (tether, tether_atoken) = (
            address!("dAC17F958D2ee523a2206206994597C13D831ec7"),
            address!("23878914EFE38d27C4D67Ab83ed1b93A74D4086a"),
        );
        let (modelled, stranger) = (
            diorama_config::mapping_key(tether_atoken, U256::from(2)),
            diorama_config::mapping_key(Address::repeat_byte(0xee), U256::from(2)),
        );
        let change = |key: U256| SlotChanges::with_capacity(key, 1).with_change(StorageChange::new(BlockAccessIndex::new(1), U256::from(7)));
        let bal = vec![AccountChanges::new(tether).with_storage_change(change(modelled)).with_storage_change(change(stranger))];
        let (out, _) = filter_bal(ctx.mirror.scope().watch(), &Shadow::default(), bal);
        let kept: Vec<U256> = out.iter().filter(|a| a.address == tether).flat_map(|a| a.storage_changes.iter().map(|s| s.slot)).collect();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(kept, vec![modelled], "aEthUSDT's USDT balance is followed and a stranger's is not");
    }
}
