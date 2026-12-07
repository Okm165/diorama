//! The parent-block follower's service: its `run`, `selftest` and `rewind`
//! (the chain engine's CLI dispatches here for a unit whose driver is
//! `parent`), the boot call, and the loop spawner.

use crate::parent::ctx::Ctx;
use crate::parent::error::{Error, Result};
use crate::parent::{driver, feed, http, selftest};
use diorama_config::Unit;
use diorama_devnet::engine::Engine as _;
use std::sync::Arc;

/// The `selftest` subcommand: load the instance, apply the CLI's request
/// timeout, run the scratch-anvil pipeline, and exit with its verdict.
pub(crate) async fn selftest_cmd(
    config: std::path::PathBuf,
    targets: selftest::Targets,
    blocks: u64,
    timeout_secs: u64,
) -> Result<()> {
    diorama_devnet::engine::selftest_entry(
        &config,
        |cfg, unresolved| {
            // The scratch run's endpoints come from the CLI: only the
            // boundaries `Ctx::new` builds regardless are this command's to
            // require.
            require_wiring(cfg, unresolved, "chain selftest wiring", &[]).map_err(Error::from)
        },
        move |mut cfg| {
            Box::pin(async move {
                // The CLI's request timeout wins for the scratch run.
                cfg.engine
                    .as_mut()
                    .ok_or_else(|| {
                        Error::Config(diorama_config::ConfigError::Invalid {
                            issues: vec!["a chain unit requires [engine]".into()],
                        })
                    })?
                    .source
                    .request_timeout_secs = timeout_secs;
                selftest::run(cfg, targets, blocks).await
            })
        },
    )
    .await
}

/// The `rewind` subcommand: undo the last N applied parent blocks on T.
pub(crate) async fn rewind_cmd(config: std::path::PathBuf, blocks: u64) -> Result<()> {
    let (cfg, unresolved) = Unit::inspect(&config)?;
    let (source_urls, target_url) = cfg.chain_urls()?;
    let mut endpoints: Vec<&str> = source_urls.iter().collect();
    endpoints.push(&target_url);
    require_wiring(&cfg, &unresolved, "chain engine wiring", &endpoints)?;
    let ctx = Ctx::new(cfg, &source_urls, &target_url)?;
    let out = ctx.admin().rewind(blocks).await?;
    println!(
        "rewound {blocks} block(s): {} values restored, cursor_t now {}",
        out.restored, out.cursor
    );
    Ok(())
}

pub(crate) async fn run(config: std::path::PathBuf) -> Result<()> {
    diorama_devnet::engine::run_engine::<Ctx>(config).await
}

/// The shell's service hooks (`diorama_devnet::engine::EngineService`): the
/// sequence is the spine's; these are T's own pieces.
impl diorama_devnet::engine::EngineService for Ctx {
    fn wiring_label() -> &'static str {
        "chain engine wiring"
    }

    fn wiring_extra(cfg: &Unit) -> Vec<String> {
        self::wiring_extra(cfg)
    }

    fn urls(cfg: &Unit) -> Result<(diorama_config::Endpoints, String)> {
        Ok(cfg.chain_urls()?)
    }

    fn context(
        cfg: Unit,
        source_urls: &diorama_config::Endpoints,
        target_url: &str,
    ) -> Result<Self> {
        Ctx::new(cfg, source_urls, target_url)
    }

    fn boot(ctx: &Self) -> futures_util::future::BoxFuture<'_, Result<()>> {
        Box::pin(driver::boot(ctx))
    }

    fn log_start(ctx: &Self) {
        tracing::info!(
            source = %diorama_anvil::endpoint_label(ctx.source_rpc.url()),
            anvil_t = %diorama_anvil::endpoint_label(ctx.target_rpc.url()),
            follow = ctx.follow_tag(),
            watchlist = ctx.mirror.scope().watch().accounts.len(),
            "mirror engine starting"
        );
    }

    fn spawn_loops(
        ctx: &Arc<Ctx>,
    ) -> futures_util::future::BoxFuture<'_, Result<Vec<tokio::task::JoinHandle<()>>>> {
        Box::pin(async move {
            let bridge = build_bridge(ctx).await?;
            let mut tasks = Vec::new();
            tasks.push(diorama_devnet::engine::spawn_http(
                ctx,
                http::app(ctx.clone(), bridge.clone()),
            ));
            if ctx.engine_api.is_some() {
                tasks.push(tokio::spawn(driver::source_sync_supervisor(ctx.clone())));
            }
            tasks.push(tokio::spawn(driver::apply_loop(ctx.clone())));
            tasks.push(tokio::spawn(driver::shadow_loop(ctx.clone())));
            if let Some(bridge) = &bridge {
                tasks.push(tokio::spawn(bridge.clone().run(ctx.clone())));
            }
            Ok(tasks)
        })
    }
}

/// This command's wiring, by name: the endpoints plus the boundaries only
/// this profile builds (`wiring_extra`). Unresolved here is a boot error
/// naming the variable, never a literal used as an endpoint.
fn require_wiring(
    cfg: &Unit,
    unresolved: &[String],
    what: &'static str,
    endpoints: &[&str],
) -> std::result::Result<(), diorama_config::ConfigError> {
    let extra = wiring_extra(cfg);
    let refs: Vec<&str> = extra.iter().map(String::as_str).collect();
    diorama_devnet::engine::require_engine_wiring(cfg, unresolved, what, endpoints, &refs)
}

/// The profile-only boundary values this instance must resolve: the journal's
/// ring, the beacon sources, the engine API's URL and JWT — the endpoints and
/// the state dir are the spine's to check.
fn wiring_extra(cfg: &Unit) -> Vec<String> {
    let mut extra: Vec<String> = Vec::new();
    let Some(engine) = cfg.engine.as_ref() else {
        return extra;
    };
    extra.push(engine.journal.dir.to_string_lossy().into_owned());
    extra.extend(engine.beacon.urls.iter().cloned());
    if let Some(url) = &engine.source_sync.engine_url {
        extra.push(url.clone());
    }
    if let Some(jwt) = &engine.source_sync.jwt_path {
        extra.push(jwt.to_string_lossy().into_owned());
    }
    extra
}

/// The feed bridge, when configured. Built before any loop serves: a fault
/// here is fatal (a mis-scaled price would poison every scenario).
async fn build_bridge(ctx: &Arc<Ctx>) -> Result<Option<Arc<feed::FeedBridge>>> {
    if ctx.engine.feed_bridge.feeds.is_empty() {
        return Ok(None);
    }
    let bridge = Arc::new(feed::FeedBridge::new(ctx).await?);
    tracing::info!(feeds = bridge.list().len(), "feed bridge active");
    Ok(Some(bridge))
}
