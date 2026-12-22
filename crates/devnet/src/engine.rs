//! The shared engine shell: the one home for the wiring both engines run —
//! the admin surface's construction, `/admin/epoch`'s re-pin, the boot
//! asserts, the status document's shared fields, the HTTP serve, and the
//! service's shutdown tail.
//!
//! A mirror implements [`Engine`] on its own context, in its own folder: the
//! required methods are exactly the facts that differ (its chain, its source
//! URL, its journal semantics, its probes, its scan counters, its status
//! document, its metric exposition); the provided methods and the free
//! functions here are the shell, so the two engines share one implementation
//! of everything else. [`ShellError`] is the error contract those helpers
//! need.
use crate::admin::{AdminSurface, EpochResponse};
use crate::plane::Plane;
use crate::probes::ProbeOutcome;
use crate::scan::ScanWalk;
use crate::spine::Mirror;
use axum::response::IntoResponse;
use diorama_anvil::Rpc;
use diorama_config::served::Requests;
use diorama_config::{Endpoints, EngineSection};
use futures_util::future::BoxFuture;
use std::sync::Arc;
use std::time::Duration;

/// The shell's view of a mirror's engine context.
/// The context facts every shell reads through [`Engine`]: the plane, the
/// mirror bundle, the devnet chain, the source URL and the engine section —
/// borrowed from the mirror's own context, so the trait provides the
/// accessors once and each `impl Engine` supplies only this view plus its
/// genuinely profile-specific pieces (the scan counters, the exposition, the
/// probes and the status document).
pub struct EngineCore<'a> {
    pub plane: &'a Plane,
    pub mirror: &'a Arc<dyn Mirror>,
    pub target: &'a Arc<Rpc>,
    /// The source endpoint set (the follow source's RPC pool): the boot audit
    /// and the probes read it.
    pub source: &'a Arc<Rpc>,
    pub engine: &'a EngineSection,
}

pub trait Engine: Send + Sync + Sized + 'static {
    /// The mirror's error taxonomy (the HTTP mapping classifies it).
    type Error: ShellError;
    /// The mirror's `/status` document: its own typed fields beside the
    /// shared ones (flatten a [`SharedStatus`]). The shell serves it without
    /// knowing the fields — the mirror's struct pins the names.
    type Status: serde::Serialize + Send + 'static;

    /// The shared facts, borrowed from the mirror's own context (see
    /// [`EngineCore`]) — the one data hook the accessors below read.
    fn core(&self) -> EngineCore<'_>;

    /// What the plane's gap latch means on this mirror, as the follow view
    /// and the heartbeat name it: T's applier stops until a fresh epoch
    /// (`paused`); V's follow keeps composing bounded windows until it
    /// reaches the head (it overrides with `catching_up`).
    fn gap_latch(&self) -> &'static str {
        "paused"
    }

    /// The shared plane: registry, journal, cursor state, admin gauges.
    fn plane(&self) -> &Plane {
        self.core().plane
    }
    /// The divergence bundle (source, reset detector, policies, scope).
    fn mirror(&self) -> &Arc<dyn Mirror> {
        self.core().mirror
    }
    /// The devnet chain the shell drives.
    fn target(&self) -> &Arc<Rpc> {
        self.core().target
    }
    /// The source endpoint the boot audit and the probes read.
    fn source_rpc(&self) -> &Arc<Rpc> {
        self.core().source
    }
    /// Run the epoch rule against the target: the shared reconcile with this
    /// shell's plane, target and chunk size (the counters and the publish
    /// conditionals stay the mirror's).
    fn epoch_rule(
        &self,
        pin: Option<u64>,
    ) -> BoxFuture<'_, crate::Result<crate::epoch::Epoch, Self::Error>> {
        Box::pin(async move {
            Ok(crate::epoch::reconcile(
                self.plane(),
                self.target(),
                self.engine().loops.chunk_size,
                pin,
            )
            .await?)
        })
    }
    /// The primary source URL `/admin/epoch` re-pins from. The read pool may
    /// use any endpoint; the first is the deployment's declared fork source.
    fn source_url(&self) -> &str {
        self.source_rpc().url()
    }
    /// The engine's section: loops, HTTP, verifier.
    fn engine(&self) -> &EngineSection {
        self.core().engine
    }
    /// Run the mirror's probes now (`/admin/probes`; the bodies differ —
    /// per-block parity vs at-pin).
    fn probes_now(&self) -> BoxFuture<'_, crate::Result<ProbeOutcome, Self::Error>>;
    /// Record one shadow-scan walk in the mirror's counters.
    fn record_scan(&self, walk: &ScanWalk);
    /// The mirror's own metric exposition (rendered before the shared admin
    /// gauges).
    fn profile_metrics(&self) -> String;
    /// The mirror's `/status` document.
    fn status(&self) -> BoxFuture<'_, crate::Result<Self::Status, Self::Error>>;

    /// Whether a scenario holds `feed` through the mirror's named-feed routes
    /// (`/admin/feed/override`, `/pause`). The silent `POST /admin/feed`
    /// control refuses a held feed: its unscripted writer comes through that
    /// door and must not fight a scenario or end an outage.
    fn scenario_holds_feed(&self, feed: alloy_primitives::Address) -> bool {
        let _ = feed;
        false
    }

    /// The chain tag facts and the status carry ("t" | "v").
    fn label(&self) -> &'static str {
        self.mirror().label()
    }

    /// The devnet admin surface, wired to this engine's chain and re-sync
    /// source: one formula over the facts above.
    fn admin(&self) -> AdminSurface<'_> {
        self.plane().admin(
            self.target(),
            self.mirror().source().as_ref(),
            self.engine().loops.chunk_size,
            self.mirror().journal_scope(),
        )
    }

    /// Re-pin the chain to the source's latest block (`/admin/epoch`).
    fn epoch_repin(&self) -> BoxFuture<'_, crate::Result<EpochResponse, Self::Error>> {
        Box::pin(
            async move { Ok(AdminSurface::epoch_repin(self.target(), self.source_url()).await?) },
        )
    }
}

/// The shared shell faults: the boundaries the spine's own helpers cross —
/// the listener's bind, the HTTP api's IO, the chain-identity refusal. The
/// *fields* live here once (the spine constructs them); each shell maps them
/// into its own taxonomy through `From`, so the message stays the mirror's
/// own ("anvil-t is not the mainnet chain", "anvil-v is not the venue
/// chain").
#[derive(Debug, thiserror::Error)]
pub enum ShellFault {
    #[error("binding the http api at {addr}")]
    Bind {
        addr: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{what}: {path}")]
    Io {
        what: &'static str,
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{anvil} answered with chain id {got}, expected {want}")]
    WrongChain {
        anvil: &'static str,
        got: u64,
        want: u64,
    },
}

/// The conversion every shell's taxonomy needs from the shared faults: the
/// three variants (`Bind`, `Io`, `WrongChain`) are the contract, the enum is
/// the mirror's own (its `#[error]` wording stays at the definition). One
/// expansion, so a new [`ShellFault`] shape is a compile error in one place,
/// not two.
#[macro_export]
macro_rules! shell_fault_conversion {
    ($ty:ty) => {
        impl From<$crate::engine::ShellFault> for $ty {
            fn from(fault: $crate::engine::ShellFault) -> Self {
                match fault {
                    $crate::engine::ShellFault::Bind { addr, source } => {
                        Self::Bind { addr, source }
                    }
                    $crate::engine::ShellFault::Io { what, path, source } => Self::Io {
                        what,
                        path: path.into(),
                        source,
                    },
                    $crate::engine::ShellFault::WrongChain { anvil, got, want } => {
                        Self::WrongChain { anvil, got, want }
                    }
                }
            }
        }
    };
}

/// The selftest's scratch targets: the source RPC and the devnet chain's
/// anvil endpoint (the CLI flags stay per-engine — `--anvil-t`/`--anvil-v` —
/// and map into this one struct).
pub struct ScratchTargets {
    pub rpc: String,
    pub anvil: String,
}

/// The selftest banner both mirrors print: the identity line, the endpoints,
/// the pin, then the profile's own unit line. One shape, so the two runs read
/// alike.
pub fn selftest_banner(name: &str, rpc: &str, anvil: &str, pin: u64, unit: &str) {
    println!("== {name} ==");
    println!("rpc:      {rpc}");
    println!("anvil:    {anvil}");
    println!("pin:      {pin}");
    println!("{unit}");
    println!();
}

/// The selftest verdict: named, so a caller's `Verdict::Failed` reads as the
/// decision it is (the exit code is [`diorama_config::boot::exit_verdict`]'s;
/// the printed line is the human spelling, one spelling).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Passed,
    Failed,
}

/// The selftest verdict line.
pub fn selftest_verdict(verdict: Verdict) {
    println!(
        "== selftest {} ==",
        match verdict {
            Verdict::Passed => "PASSED",
            Verdict::Failed => "FAILED",
        }
    );
}

/// The boot prefix both engines share: wait for the chain, assert its
/// identity and take block production, then audit the follow source's declared
/// capabilities against the live endpoint (a declaration that disagrees is
/// named here, never discovered mid-window). Read-only: the profile's own
/// first write (the epoch anchor / the pin reconcile) follows.
/// One client per endpoint, shared (`Arc`): the context, the source objects
/// and the composer's target all reference the same handle.
pub fn build_clients(
    source_pool: diorama_anvil::EndpointPool,
    target_url: &str,
    timeout: std::time::Duration,
) -> diorama_anvil::Result<(std::sync::Arc<Rpc>, std::sync::Arc<Rpc>)> {
    Ok((
        std::sync::Arc::new(Rpc::with_pool(source_pool, timeout)?),
        // The target is a **single** endpoint: writes must never fan out.
        std::sync::Arc::new(Rpc::new(target_url, timeout)?),
    ))
}

/// Build the source pool from the instance's attributed endpoints and shared
/// policy. One constructor for both mirrors: the roles/chain ids/cooldowns are
/// the config's, never a per-profile default. A node the fork-source reads too
/// carries the engine's part of its rate rows (`Unit::spender_specs`).
pub fn source_pool(
    cfg: &diorama_config::Unit,
    urls: &Endpoints,
) -> diorama_anvil::Result<diorama_anvil::EndpointPool> {
    diorama_anvil::EndpointPool::from_specs(
        cfg.spender_specs(urls.as_slice(), diorama_config::Spender::Engine),
        diorama_anvil::Scheme::Http,
        cfg.endpoint_policy(),
    )
}

/// The profile loops' halt gate: while `/admin/pause` holds the loops, sleep
/// one cadence and hold where you are. `true` means the caller continues.
/// The follow's heartbeat: one INFO line per interval, the same fields on
/// both mirrors. The steady DEBUG line only speaks for an *idle* chain — the
/// venue's live source is never at the followed height, so its following was
/// invisible in the logs (measured: 7 DEBUG lines in 20 minutes against the
/// mainnet's 1697). `applied` counts the mirror's own unit: parent blocks
/// (T), composed windows (V).
/// The source's short identity for the steady lines: the URL's host without
/// the scheme or port (the mainnet's local node, the venue's live
/// RPC host) — a heartbeat's reader should never have to guess which chain
/// the numbers describe. The userinfo, the path and the query never reach it
/// ([`diorama_anvil::endpoint_host`]): the URL can carry a key in any of them.
pub fn source_host(url: &str) -> &str {
    diorama_anvil::endpoint_host(url)
}

/// The source set's short identity: every node's host, joined by `+` (the
/// heartbeat's `via`; naming only the first misled a reader into thinking
/// one node served every read, measured 2026-12-13).
pub fn source_set(urls: &[String]) -> String {
    urls.iter().map(|url| source_host(url)).collect::<Vec<_>>().join("+")
}

pub struct FollowStatus<'a> {
    /// The source's short identity (see [`source_host`]).
    pub via: &'a str,
    pub source_head: u64,
    pub followed: u64,
    pub applied: u64,
    /// The gap guard's latch, read from the plane (the same state the pause
    /// edges write), named.
    pub guard: GapGuard,
}

/// The gap guard's state for the heartbeat: the plane's own latch, named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapGuard {
    /// The guard is holding: the source ran past the policy's window (T:
    /// the applier stops until a fresh epoch).
    Paused,
    /// The latch on a follow that keeps composing bounded windows until it
    /// reaches the head (V): it is applying, not paused.
    CatchingUp,
    /// The guard is clear: the follow composes (or idles) normally.
    Clear,
}

impl GapGuard {
    /// The plane's latch, converted once at the boundary.
    pub fn of(paused: bool) -> Self {
        if paused {
            GapGuard::Paused
        } else {
            GapGuard::Clear
        }
    }

    /// V's latch, converted once at the boundary: catching up, not paused.
    pub fn catching_up(latched: bool) -> Self {
        if latched {
            GapGuard::CatchingUp
        } else {
            GapGuard::Clear
        }
    }
}

impl<'a> FollowStatus<'a> {
    /// One line when `interval_ms` has passed since `last` (a ms stamp the
    /// caller owns).
    pub fn log_if_due(&self, mirror: &str, last: &mut u64, interval_ms: u64) {
        let now = diorama_config::boot::now_ms();
        if now.saturating_sub(*last) < interval_ms {
            return;
        }
        *last = now;
        let lag = self.source_head.saturating_sub(self.followed);
        let behind = self.followed.saturating_sub(self.source_head);
        let guard = follow_state(self.guard, self.source_head, self.followed);
        if behind > 0 {
            // the source unwound blocks the mirror still holds, or stopped on a stale view: the mirror cannot
            // follow until it is past them again, and must not read as caught up
            tracing::warn!(
                mirror,
                via = self.via,
                source_head = self.source_head,
                followed = self.followed,
                behind_blocks = behind,
                applied = self.applied,
                guard,
                "follow status: the source is behind the mirror"
            );
        } else {
            tracing::info!(
                mirror,
                via = self.via,
                source_head = self.source_head,
                followed = self.followed,
                lag_blocks = lag,
                applied = self.applied,
                guard,
                "follow status"
            );
        }
    }
}

/// What the follow is doing, from the guard and the two heads: paused by the guard; idle when the mirror holds
/// the source's head; following when the source is ahead; and source-behind when the source reports a head
/// below what the mirror already applied (an unwind, or a source stuck on a stale view), which is never idle.
pub fn follow_state(guard: GapGuard, source_head: u64, followed: u64) -> &'static str {
    match guard {
        GapGuard::Paused => "paused",
        GapGuard::CatchingUp => "catching_up",
        GapGuard::Clear if source_head < followed => "source-behind",
        GapGuard::Clear if source_head == followed => "idle",
        GapGuard::Clear => "following",
    }
}

pub async fn halt_gate<E: Engine>(ctx: &E, poll: std::time::Duration) -> bool {
    if ctx.plane().is_halted() {
        tokio::time::sleep(poll).await;
        true
    } else {
        false
    }
}

/// The config-declared source capabilities: the union of the pool's endpoint
/// specs' roles parsed through the config vocabulary. A role that names no
/// source capability (`batch`, the market planes) maps to `None` and is
/// skipped — those gate admission, not the composer.
pub fn config_declared_capabilities(
    pool: &diorama_anvil::EndpointPool,
) -> Vec<diorama_config::Capability> {
    let mut out = Vec::new();
    for spec in pool.specs() {
        for role in &spec.roles {
            if let Some(cap) = diorama_config::Capability::parse(role) {
                if !out.contains(&cap) {
                    out.push(cap);
                }
            }
        }
    }
    out
}

/// The boot's two chain identities, which are different numbers: the devnet
/// chain answers its wire id (`target`, the instance's `evm_chain_id`, the
/// mirror rule's `900_000_000 + N`), while the source it follows is the real
/// chain N (`source`, a code fact).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChainIds {
    pub target: u64,
    pub source: u64,
}

pub async fn boot_prefix<E: Engine>(
    ctx: &E,
    anvil: &'static str,
    ids: ChainIds,
    wait: std::time::Duration,
    source_what: &str,
) -> crate::Result<(), E::Error> {
    assert_chain(ctx, anvil, ids.target, wait).await?;
    // The target assert above is not enough: a wrong-chain *source* endpoint
    // would answer every read with the wrong state. Assert the whole pool
    // before the first window is composed.
    ctx.source_rpc().verify_chain(ids.source).await?;
    let declared = ctx.mirror().follow_source().capabilities();
    // The config↔profile cross-check, in the operationally meaningful
    // direction: every capability the composer *needs* must be claimed by at
    // least one endpoint in the pool. The inverse (a claimed capability the
    // composer does not use) is a per-endpoint fact, not an error — the pool
    // may legitimately carry richer endpoints than this profile consumes.
    let measured = declared.names();
    if !measured.is_empty() {
        let claimed: Vec<crate::source::Capability> =
            config_declared_capabilities(ctx.source_rpc().pool())
                .into_iter()
                .filter_map(crate::source::Capability::from_config)
                .collect();
        let unclaimed: Vec<&str> = measured
            .iter()
            .filter(|need| !claimed.contains(need))
            .map(|need| need.name())
            .collect();
        if !unclaimed.is_empty() {
            tracing::warn!(
                unclaimed = %unclaimed.join(","),
                "the composer needs capabilities no pool endpoint claims — add them to the \
                 [endpoints] entries or expect follow failures"
            );
        }
    }
    crate::source::audit_capabilities(source_what, declared.clone(), ctx.source_rpc()).await?;
    if let Err(error) = crate::scan::classify_created(ctx.plane(), ctx.target(), ctx.source_rpc()).await {
        tracing::warn!(%error, "ownership: naming the contracts the fork created failed; their keys stay counted as they were");
    }
    Ok(())
}

/// The engine service's hooks: what each profile's `run` differs in. The
/// sequence — inspect the instance, resolve the endpoints, require the
/// wiring, assemble the context, boot, log, spawn the loops, shut down — is
/// one invariant in [`run_engine`]; these are the profile's own pieces.
pub trait EngineService: Engine {
    /// The wiring check, in the shell: the endpoints plus the profile's own
    /// boundaries (`wiring_extra`), under the profile's label
    /// (`wiring_label`). The profiles implement the two hooks, not this
    /// method.
    fn require_wiring(
        cfg: &diorama_config::Unit,
        unresolved: &[String],
        source_urls: &Endpoints,
        target_url: &str,
    ) -> Result<(), Self::Error> {
        let extra = Self::wiring_extra(cfg);
        let mut endpoints: Vec<&str> = source_urls.iter().collect();
        endpoints.push(target_url);
        let extra_refs: Vec<&str> = extra.iter().map(String::as_str).collect();
        require_engine_wiring(
            cfg,
            unresolved,
            Self::wiring_label(),
            &endpoints,
            &extra_refs,
        )
        .map_err(Self::Error::from)
    }

    /// The boot error's label (`"<profile> engine wiring"`).
    fn wiring_label() -> &'static str;

    /// The profile-only boundary values beside the endpoints and the state
    /// dir (the journal's ring, the CL sources, the engine API's URL and
    /// JWT). Empty by default — a profile with no extra boundaries implements
    /// only the label.
    fn wiring_extra(cfg: &diorama_config::Unit) -> Vec<String> {
        let _ = cfg;
        Vec::new()
    }
    /// The instance's endpoints for this engine (source pool, target).
    fn urls(cfg: &diorama_config::Unit) -> Result<(Endpoints, String), Self::Error>;
    /// The context assembly.
    fn context(
        cfg: diorama_config::Unit,
        source_urls: &Endpoints,
        target_url: &str,
    ) -> Result<Self, Self::Error>;
    /// The profile's boot (the shared prefix + its own tail).
    fn boot(ctx: &Self) -> BoxFuture<'_, Result<(), Self::Error>>;
    /// The start log's fields.
    fn log_start(ctx: &Self);
    /// The profile's loops, the shared HTTP task included (the mainnet builds
    /// its feed bridge here too — a fault before any loop serves is fatal).
    fn spawn_loops(
        ctx: &Arc<Self>,
    ) -> BoxFuture<'_, Result<Vec<tokio::task::JoinHandle<()>>, Self::Error>>;
}

/// The engine service future, one sequence for both mirrors. One instance
/// file, many readers: `inspect` reports the other services' unresolved
/// references instead of failing on them; this engine's own sections are then
/// required by name (via the profile's [`EngineService::require_wiring`]).
pub async fn run_engine<S: EngineService>(config: std::path::PathBuf) -> Result<(), S::Error> {
    let (cfg, unresolved) = diorama_config::Unit::inspect(&config)?;
    let (source_urls, target_url) = S::urls(&cfg)?;
    S::require_wiring(&cfg, &unresolved, &source_urls, &target_url)?;
    let ctx = Arc::new(S::context(cfg, &source_urls, &target_url)?);
    S::boot(&ctx).await?;
    S::log_start(&ctx);
    let tasks = S::spawn_loops(&ctx).await?;
    supervise(tasks).await;
    Ok(())
}

/// The selftest command's skeleton both engines share: inspect the instance,
/// run the command's wiring check, hand the instance to the profile's
/// pipeline, and exit with its verdict (the k8s Jobs read the exit code).
pub async fn selftest_entry<E, C, F>(config: &std::path::Path, check: C, run: F) -> Result<(), E>
where
    E: From<diorama_config::ConfigError>,
    C: FnOnce(&diorama_config::Unit, &[String]) -> Result<(), E>,
    F: FnOnce(diorama_config::Unit) -> BoxFuture<'static, Result<Verdict, E>>,
{
    let (cfg, unresolved) = diorama_config::Unit::inspect(config)?;
    check(&cfg, &unresolved)?;
    let verdict = run(cfg).await?;
    // The exit-code boundary (the runner's own currency); the decision itself
    // is the named verdict.
    diorama_config::boot::exit_verdict(matches!(verdict, Verdict::Passed));
}

/// The boot wiring check both engines share: every value the instance
/// references must be resolvable — the profile's `endpoints`, the engine's own
/// state dir, and `extra` (the boundaries only that profile builds).
/// `Ok(())` when the instance has no engine section (nothing to check).
pub fn require_engine_wiring(
    cfg: &diorama_config::Unit,
    unresolved: &[String],
    what: &'static str,
    endpoints: &[&str],
    extra: &[&str],
) -> Result<(), diorama_config::ConfigError> {
    let Some(engine) = cfg.engine.as_ref() else {
        return Ok(());
    };
    let state_dir = engine.state_dir.to_string_lossy().into_owned();
    let mut values: Vec<&str> = endpoints.to_vec();
    values.push(&state_dir);
    values.extend_from_slice(extra);
    diorama_config::require_resolved_logged(what, &values, unresolved)
}

/// The shell's error contract: the conversions the shared helpers need (the
/// devnet's own errors, the anvil boundary, the shared faults above). The
/// rest of each taxonomy is the mirror's own.
pub trait ShellError:
    std::error::Error
    + IntoResponse
    + From<crate::Error>
    + From<diorama_anvil::Error>
    + From<ShellFault>
    + From<diorama_config::ConfigError>
    + Send
    + 'static
{
}

/// The shared status fields every engine reports: one gathering, so the
/// names the scripts read (`cursor`, `halted`, `shadowed*`) cannot drift
/// between the two surfaces. A mirror flattens this beside its own typed
/// fields.
#[derive(Debug, serde::Serialize)]
pub struct SharedStatus {
    /// The devnet chain's head, when the chain answered. `None` is a fault,
    /// never a height: a diagnostic must not report genesis for an unreachable
    /// node.
    pub head: Option<u64>,
    /// The cursor: the last processed chain block.
    pub cursor: Option<u64>,
    /// Whether `/admin/pause` is holding the loops.
    pub halted: bool,
    pub shadowed_slots: usize,
    pub shadowed_accounts: usize,
    /// The shadowed account list, not just counts: the devnet's own writes
    /// are copy-on-write, so these accounts are expected to differ from the
    /// parent chain — parity checks must skip them.
    pub shadowed: Vec<String>,
    /// Per contract: the keys the fork owns by declaration, the declared
    /// totals following the source plus its net change, the keys of a
    /// contract owned whole or created by the fork, and the keys it owns that
    /// no declaration names (`crate::shadow::OwnershipCount`; a roll checks
    /// `undeclared` is 0 on every contract the deployment acts on).
    pub ownership: Vec<crate::shadow::OwnershipCount>,
    /// What the follow source declares it can serve (the audited capability
    /// matrix).
    pub capabilities: crate::source::Capabilities,
    /// The follow as an operator and a consumer's health read it
    /// ([`FollowView`], the same view `/readyz` judges).
    pub follow: FollowView,
}

/// The follow as an operator, the unit's readiness and a consumer's health
/// read it: the source block the mirror last applied, that block's own
/// time and the mirrored state's age, the source head and the lag, the
/// guard, and the verdict. Measured 2026-12-13 on the live HyperEVM engine:
/// its follow stopped applying for 2.5 h while the chain's head stayed
/// fresh, so every head-based health stayed green; the age is what moved.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct FollowView {
    pub applied_block: Option<u64>,
    /// The applied source block's own timestamp (seconds).
    pub applied_time: Option<u64>,
    /// Now minus `applied_time`, seconds: how old the mirrored state is.
    pub age_secs: Option<u64>,
    pub source_head: Option<u64>,
    pub lag_blocks: Option<u64>,
    /// `following`; the mirror's gap latch word ([`Engine::gap_latch`]:
    /// `paused` on T, `catching_up` on V); or `halted` (`/admin/pause`).
    pub guard: &'static str,
    /// The unit's bound (`[engine.loops] ready_max_age_secs`).
    pub max_age_secs: u64,
    pub ready: bool,
    /// Why not ready, or empty.
    pub reason: String,
}

impl FollowView {
    /// The plane's follow at `now_secs`, judged against `max_age_secs`.
    ///
    /// # Errors
    /// A poisoned state read.
    pub fn of(plane: &Plane, gap_latch: &'static str, max_age_secs: u64, now_secs: u64) -> crate::Result<Self> {
        let source_head = Some(plane.source_head.load(std::sync::atomic::Ordering::Relaxed)).filter(|head| *head > 0);
        let latch = plane.is_gap_paused().then_some(gap_latch);
        Ok(Self::judge(plane.state.applied()?, source_head, (plane.is_halted(), latch), max_age_secs, now_secs))
    }

    /// The verdict. Ready only while the mirrored state is at most
    /// `max_age_secs` old: nothing applied yet, or older, is not ready, and
    /// the reason names the figures. A halt or a catch-up is named in the
    /// guard; it fails readiness through the age it lets grow. Pure.
    #[must_use]
    pub fn judge(applied: Option<(u64, u64)>, source_head: Option<u64>, (halted, latch): (bool, Option<&'static str>), max_age_secs: u64, now_secs: u64) -> Self {
        let guard = if halted { "halted" } else { latch.unwrap_or("following") };
        let age_secs = applied.map(|(_, time)| now_secs.saturating_sub(time));
        let lag_blocks = applied.zip(source_head).map(|((block, _), head)| head.saturating_sub(block));
        let reason = match (applied, age_secs) {
            (None, _) | (_, None) => "nothing applied yet".to_string(),
            (Some((block, _)), Some(age)) if age > max_age_secs => format!(
                "the mirrored state is {age} s old (applied source block {block}; lag {} blocks; {guard}), over the bound of {max_age_secs} s",
                lag_blocks.map_or_else(|| "unknown".to_string(), |lag| lag.to_string())
            ),
            _ => String::new(),
        };
        Self {
            applied_block: applied.map(|(block, _)| block),
            applied_time: applied.map(|(_, time)| time),
            age_secs,
            source_head,
            lag_blocks,
            guard,
            max_age_secs,
            ready: reason.is_empty(),
            reason,
        }
    }
}

impl SharedStatus {
    /// Gather the shared fields: a head read that fails is `None` (a
    /// diagnostic must not fail, and must not claim height 0 either); the
    /// registry read is typed.
    pub async fn gather(target: &Rpc, plane: &Plane, mirror: &dyn Mirror, (gap_latch, max_age_secs): (&'static str, u64)) -> crate::Result<Self> {
        let head = target.block_number().await.ok();
        let follow = FollowView::of(plane, gap_latch, max_age_secs, crate::engine::now_secs())?;
        let cursor = plane.state.cursor()?;
        let shadow = plane.shadow.lock()?;
        Ok(Self {
            head,
            cursor: cursor.as_ref().map(|c| c.block),
            halted: plane.is_halted(),
            shadowed_slots: shadow.slot_count(),
            shadowed_accounts: shadow.accounts.len(),
            shadowed: shadow.shadowed_addresses(),
            ownership: shadow.ownership_counts(),
            capabilities: mirror.follow_source().capabilities(),
            follow,
        })
    }
}

/// The wall clock in seconds (the follow view's "now").
#[must_use]
pub fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Wait for the chain, assert its identity, and take block production: the
/// boot asserts both engines run, one home. A coordinated restart must not
/// become CrashLoopBackOff (the wait); a wrong chain would mirror the wrong
/// state silently — state, addresses and every measured fact follow from
/// the id; automine must be off because the engine is the block producer
/// (an anvil restart resets it to on, so a reset path re-asserts it through
/// this same call).
pub async fn assert_chain<E: Engine>(
    ctx: &E,
    anvil: &'static str,
    chain_id: u64,
    wait: Duration,
) -> crate::Result<(), E::Error> {
    ctx.target().wait_until_up(anvil, wait).await?;
    let got = ctx.target().chain_id().await?;
    if got != chain_id {
        return Err(E::Error::from(ShellFault::WrongChain {
            anvil,
            got,
            want: chain_id,
        }));
    }
    ctx.target()
        .anvil_set_automine(diorama_anvil::Automine::Off)
        .await?;
    Ok(())
}

/// Bind the configured address and serve the router until the process is
/// torn down.
pub async fn serve<E: Engine>(ctx: &E, router: axum::Router) -> crate::Result<(), E::Error> {
    let addr = format!("{}:{}", ctx.engine().http.addr, ctx.engine().http.port);
    serve_router("engine http api", Requests::Control, addr, router).await
}

/// Serve one router on one listener: the bind fault, the listening line and
/// the serve fault in one place — every listener (the engines' HTTP api, the
/// simulator's two ports, the bridge's) crosses the same boundary, and the
/// label names the service in the log and in the fault. Every request it
/// answers is logged as `what` (`diorama_config::served`), as loud as its
/// surface's `requests` say.
pub async fn serve_router<E>(
    what: &'static str,
    requests: Requests,
    addr: String,
    router: axum::Router,
) -> Result<(), E>
where
    E: From<ShellFault>,
{
    let router = diorama_config::served::logged(what, requests, router);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|source| {
            E::from(ShellFault::Bind {
                addr: addr.clone(),
                source,
            })
        })?;
    tracing::info!(addr, "{} listening", what);
    axum::serve(listener, router).await.map_err(|source| {
        E::from(ShellFault::Io {
            what,
            path: addr,
            source,
        })
    })
}

/// Serve one router that is its whole process (the forwarders: the fork
/// source, the endpoint guard) until it faults or `shutdown` resolves, then
/// end. A forwarder is its container's PID 1, and the kernel delivers PID 1
/// no signal it has no handler for: without one, SIGTERM was dropped and a
/// pod's stop waited out its whole grace period. Measured 2026-12-10 on the
/// Ethereum fork's roll: anvil wrote its exit dump 1.8 s after SIGTERM
/// (11:42:04.8Z), the endpoint guard beside it lived on to the SIGKILL of
/// the 600 s grace (the new pod at 11:52:31Z), answering 502 to every call
/// meanwhile: ten minutes without a chain for nothing to save. After the
/// signal it serves `drain` more ([`FORWARDER_DRAIN`]), then ends; requests
/// still in flight then are dropped: a forwarder keeps nothing.
pub async fn serve_router_until<E>(
    what: &'static str,
    requests: Requests,
    addr: String,
    router: axum::Router,
    (shutdown, drain): (impl std::future::Future<Output = ()>, Duration),
) -> Result<(), E>
where
    E: From<ShellFault>,
{
    let serving = serve_router(what, requests, addr, router);
    tokio::pin!(serving);
    tokio::select! {
        served = &mut serving => return served,
        () = shutdown => {
            let drain_ms = u64::try_from(drain.as_millis()).unwrap_or(u64::MAX);
            tracing::info!(drain_ms, "{} stopping: shutdown signal received; serving while its endpoints are withdrawn", what);
        }
    }
    tokio::select! {
        served = &mut serving => served,
        () = tokio::time::sleep(drain) => Ok(()),
    }
}

/// How long a forwarder serves after its stop signal. Decided 22 Dec 2026
/// (DIORPC, diorama mechanics): anvil-t's cold reads were refused at
/// 02:35:49Z, after the new fork source was ready (listening 02:35:43Z, its
/// 5 s readiness probe) and the old one had stopped listening at its SIGTERM,
/// while the Service still routed to the old pod's IP (endpoints and
/// kube-proxy rules follow a pod's termination by seconds). Serving on
/// through that window turns the refusals into answers. Rejected: a preStop
/// sleep (the image is the engine's, with no shell guaranteed); more replicas
/// (each pod's stop races the same way). Inside the fork source's 25 s and
/// the guard's 30 s grace. Wrong if the endpoints withdraw slower than this:
/// then refusals return at a roll, and the drain grows.
pub const FORWARDER_DRAIN: Duration = Duration::from_secs(5);

/// Spawn the HTTP surface as a task: a serve fault is logged, never fatal —
/// the shutdown signal ends the process.
pub fn spawn_http<E: Engine>(ctx: &Arc<E>, router: axum::Router) -> tokio::task::JoinHandle<()> {
    let ctx = ctx.clone();
    tokio::spawn(async move {
        if let Err(e) = serve(&*ctx, router).await {
            tracing::error!(error = %e, "http server exited");
        }
    })
}

/// Stop every task and wait (bounded) for it to end: an aborted task releases its resources at its next await,
/// and the process must not exit while a final save is still running.
async fn stop_tasks(tasks: Vec<tokio::task::JoinHandle<()>>) {
    for t in &tasks {
        t.abort();
    }
    for t in tasks {
        let _ = tokio::time::timeout(Duration::from_secs(5), t).await;
    }
}

/// Supervise the service: wait for the signal or for any loop to end on its own. A loop that ends before the
/// signal is a fault (a panic or an early return); it stops the rest instead of leaving a half-dead process.
pub async fn supervise(tasks: Vec<tokio::task::JoinHandle<()>>) {
    let signal = diorama_config::boot::shutdown_signal();
    tokio::pin!(signal);
    let mut tasks = tasks;
    let ended = tokio::select! {
        () = &mut signal => {
            tracing::info!("shutdown signal received");
            None
        }
        (result, index, _) = futures_util::future::select_all(tasks.iter_mut()) => {
            tracing::error!(task = index, ?result, "a service task ended before shutdown; stopping the service");
            Some(index)
        }
    };
    if let Some(index) = ended {
        // The completed handle was polled to its end by select_all; awaiting it again is a panic. Drop it and
        // stop and join every loop still running.
        drop(tasks.remove(index));
    }
    stop_tasks(tasks).await;
}

/// The service's shutdown tail: wait for the signal, abort the loops and join them. Every mutation persists as it
/// happens, so there is nothing to drain.
pub async fn shutdown(tasks: Vec<tokio::task::JoinHandle<()>>) {
    diorama_config::boot::shutdown_signal().await;
    tracing::info!("shutdown signal received");
    stop_tasks(tasks).await;
}

#[cfg(test)]
mod tests {
    use super::ShellFault;

    #[test]
    fn source_host_strips_scheme_port_and_path() {
        assert_eq!(super::source_host("http://reth:8545"), "reth");
        assert_eq!(
            super::source_host("https://rpc.hyperliquid.xyz/evm"),
            "rpc.hyperliquid.xyz"
        );
        // A key in the userinfo is not the host.
        assert_eq!(
            super::source_host("https://k3yK3yk3yK3y@rpc.hyperliquid.xyz/evm"),
            "rpc.hyperliquid.xyz"
        );
        // A value that is not a URL is never echoed.
        assert_eq!(
            super::source_host("reth"),
            diorama_anvil::UNREADABLE_ENDPOINT
        );
    }

    #[derive(Debug, thiserror::Error)]
    enum TestErr {
        #[error("{what}: {path}")]
        Io {
            what: &'static str,
            path: std::path::PathBuf,
            #[source]
            source: std::io::Error,
        },
        #[error("binding at {addr}")]
        Bind {
            addr: String,
            #[source]
            source: std::io::Error,
        },
        #[error("{anvil} is not the chain")]
        WrongChain {
            anvil: &'static str,
            got: u64,
            want: u64,
        },
    }

    crate::shell_fault_conversion!(TestErr);

    /// The conversion macro's full contract: every shared fault shape maps
    /// field-for-field into a taxonomy carrying the three variants (the
    /// mirrors' own tests pin `WrongChain` through their taxonomies; this pins
    /// the macro itself, all three arms).
    #[test]
    fn the_shell_fault_conversion_covers_every_variant() {
        let bind = TestErr::from(ShellFault::Bind {
            addr: "0.0.0.0:8080".into(),
            source: std::io::Error::other("in use"),
        });
        assert!(matches!(bind, TestErr::Bind { ref addr, .. } if addr == "0.0.0.0:8080"));
        let io = TestErr::from(ShellFault::Io {
            what: "state",
            path: "/tmp/x".into(),
            source: std::io::Error::other("missing"),
        });
        assert!(matches!(io, TestErr::Io { what: "state", .. }));
        let chain = TestErr::from(ShellFault::WrongChain {
            anvil: "anvil-t",
            got: 1,
            want: 2,
        });
        assert!(matches!(
            chain,
            TestErr::WrongChain {
                got: 1,
                want: 2,
                ..
            }
        ));
    }
}

#[cfg(test)]
mod follow_state_tests {
    use super::{follow_state, GapGuard};

    /// On 4 Dec 2026 the mainnet mirror's source (a reth node) unwound to block 26,560,467 after the mirror
    /// had applied 26,560,500, and stayed there; the follow reported `idle` for hours, the state of a mirror
    /// caught up. A source below the mirror is its own state.
    #[test]
    fn a_source_behind_the_mirror_is_never_idle() {
        assert_eq!(
            follow_state(GapGuard::Clear, 26_560_467, 26_560_500),
            "source-behind"
        );
        assert_eq!(
            follow_state(GapGuard::Clear, 26_560_500, 26_560_500),
            "idle"
        );
        assert_eq!(
            follow_state(GapGuard::Clear, 26_560_502, 26_560_500),
            "following"
        );
        assert_eq!(
            follow_state(GapGuard::Paused, 26_560_467, 26_560_500),
            "paused"
        );
    }
}

#[cfg(test)]
mod follow_view_tests {
    use super::FollowView;

    const NOW: u64 = 1_797_200_000;

    /// Law (the live HyperEVM engine, 2026-12-13: applying stopped at
    /// 20:04Z, the head stayed fresh, every health stayed green for 2.5 h):
    /// readiness is the mirrored state's age. Within the bound the follow is
    /// ready; past it, not ready, the reason naming the age, the applied
    /// block, the lag and the guard; before anything is applied, not ready.
    #[test]
    fn a_stale_follow_is_not_ready_whatever_the_head() {
        let live = FollowView::judge(Some((53_817_288, NOW - 20)), Some(53_817_300), (false, None), 120, NOW);
        assert!(live.ready && live.reason.is_empty());
        assert_eq!((live.age_secs, live.lag_blocks, live.guard), (Some(20), Some(12), "following"));
        let stalled = FollowView::judge(Some((53_817_288, NOW - 9_000)), Some(53_826_350), (false, Some("catching_up")), 120, NOW);
        assert!(!stalled.ready);
        assert_eq!(stalled.guard, "catching_up");
        assert_eq!(
            stalled.reason,
            "the mirrored state is 9000 s old (applied source block 53817288; lag 9062 blocks; catching_up), over the bound of 120 s"
        );
        let fresh_boot = FollowView::judge(None, Some(53_826_350), (false, None), 120, NOW);
        assert!(!fresh_boot.ready && fresh_boot.reason == "nothing applied yet");
        let halted = FollowView::judge(Some((1, NOW - 121)), None, (true, None), 120, NOW);
        assert!(!halted.ready && halted.guard == "halted" && halted.reason.contains("lag unknown blocks"));
        assert!(FollowView::judge(Some((1, NOW - 120)), None, (false, None), 120, NOW).ready, "the bound itself is ready");
        let t_paused = FollowView::judge(Some((1, NOW - 10)), None, (false, Some("paused")), 120, NOW);
        assert_eq!(t_paused.guard, "paused", "each mirror names its own latch");
        assert_eq!(super::source_set(&["https://rpc.hyperliquid.xyz/evm".into(), "https://rpc.hyperlend.finance/archive".into()]), "rpc.hyperliquid.xyz+rpc.hyperlend.finance");
    }
}

#[cfg(test)]
mod supervise_tests {
    use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

    use super::supervise;

    struct Marked(Arc<AtomicBool>);

    impl Drop for Marked {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// Law: a loop that ends before the shutdown signal is a service fault. Supervision stops and joins the
    /// remaining loops instead of leaving a half-dead process running.
    #[tokio::test]
    async fn an_early_task_end_stops_and_joins_the_other_loops() {
        let stopped = Arc::new(AtomicBool::new(false));
        let mark = Arc::clone(&stopped);
        let background = tokio::spawn(async move {
            let _held = Marked(mark);
            futures_util::future::pending::<()>().await;
        });
        supervise(vec![tokio::spawn(async {}), background]).await;
        assert!(stopped.load(Ordering::SeqCst), "the background loop was stopped and joined");
    }
}
