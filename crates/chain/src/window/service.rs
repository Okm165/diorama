//! The poll-window follower's service: its `run` and `selftest` (the chain
//! engine's CLI dispatches here for a unit whose driver is `window`), the boot
//! call, and the loop spawner. It has no `rewind`: its journal holds only the
//! engine's own writes, so a parent-diff rewind is not its operation.
use crate::window::ctx::Ctx;
use crate::window::Result;
use crate::window::{driver, http};

/// The `selftest` subcommand: load the instance, run the scratch-anvil
/// pipeline against the real source, and exit with its verdict.
pub(crate) async fn selftest_cmd(
    config: std::path::PathBuf,
    targets: crate::window::selftest::Targets,
    windows: u64,
    move_wait: std::time::Duration,
    max_windows: u64,
) -> Result<()> {
    diorama_devnet::engine::selftest_entry(
        &config,
        |cfg, unresolved| {
            // The scratch run's endpoints come from the CLI: only the
            // boundaries `Ctx::new` builds regardless are this command's to
            // require.
            require_wiring(cfg, unresolved, "chain selftest wiring", &[])
                .map_err(crate::window::error::Error::from)
        },
        move |cfg| {
            Box::pin(crate::window::selftest::run(
                cfg,
                targets,
                windows,
                move_wait,
                max_windows,
            ))
        },
    )
    .await
}

pub(crate) async fn run(config: std::path::PathBuf) -> Result<()> {
    diorama_devnet::engine::run_engine::<Ctx>(config).await
}

/// This command's wiring, by name: the endpoint values it needs (`endpoints`
/// — empty when the CLI supplies them) plus the state dir, which `Ctx::new`
/// builds unconditionally. Unresolved here is a boot error naming the
/// variable, never a literal used as an endpoint; the other services'
/// references in the same instance file are not this pod's to provide.
fn require_wiring(
    cfg: &diorama_config::Unit,
    unresolved: &[String],
    what: &'static str,
    endpoints: &[&str],
) -> std::result::Result<(), diorama_config::ConfigError> {
    diorama_devnet::engine::require_engine_wiring(cfg, unresolved, what, endpoints, &[])
}

/// The shell's service hooks (`diorama_devnet::engine::EngineService`): the
/// sequence is the spine's; these are V's own pieces.
impl diorama_devnet::engine::EngineService for Ctx {
    fn wiring_label() -> &'static str {
        "chain engine wiring"
    }

    fn urls(cfg: &diorama_config::Unit) -> Result<(diorama_config::Endpoints, String)> {
        Ok(cfg.chain_urls()?)
    }

    fn context(
        cfg: diorama_config::Unit,
        source_urls: &diorama_config::Endpoints,
        target_url: &str,
    ) -> Result<Self> {
        let ctx = Ctx::new(cfg, source_urls, target_url)?;
        // The follow's two needs, refused at start when no node of the
        // configured set declares them: the system transactions of every
        // block, and state at a named block (the oracle words, read at the
        // head the follow saw when no node of the set batches the
        // head-witnessed form).
        let pool = ctx.source_rpc.pool();
        // Listed in a node's full blocks, or served by the method.
        if pool.require("the follow's system transactions", &["system_txs_in_blocks"], diorama_anvil::StateRead::None).is_err() {
            pool.require("the follow's system transactions", &["system_txs"], diorama_anvil::StateRead::None)?;
        }
        pool.require("the follow's oracle words at a named block", &[], diorama_anvil::StateRead::ByHash)?;
        Ok(ctx)
    }

    fn boot(ctx: &Self) -> futures_util::future::BoxFuture<'_, Result<()>> {
        Box::pin(driver::boot(ctx))
    }

    fn log_start(ctx: &Self) {
        tracing::info!(
            source = %diorama_anvil::endpoint_label(ctx.source_rpc.url()),
            target_rpc = %diorama_anvil::endpoint_label(ctx.target_rpc.url()),
            pin = ?diorama_devnet::pin::resolved_pin(&ctx.pin),
            watchlist = ctx.mirror.scope().watch().accounts.len(),
            "mirror engine starting"
        );
    }

    fn spawn_loops(
        ctx: &std::sync::Arc<Ctx>,
    ) -> futures_util::future::BoxFuture<'_, Result<Vec<tokio::task::JoinHandle<()>>>> {
        Box::pin(async move {
            let tasks = vec![
                diorama_devnet::engine::spawn_http(ctx, http::app(ctx.clone())),
                tokio::spawn(driver::follow_loop(ctx.clone())),
                tokio::spawn(driver::mine_loop(ctx.clone())),
                tokio::spawn(driver::base_fee_loop(ctx.clone())),
                tokio::spawn(crate::window::feeds::run(ctx.clone())),
            ];
            Ok(tasks)
        })
    }
}
