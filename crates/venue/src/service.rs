//! The HyperEVM chain unit's engine entry (the `diorama-venue-engine` bin is
//! the shell over [`main_entry`]).
use crate::ctx::Ctx;
use crate::Result;
use crate::{driver, http};
use clap::{Parser, Subcommand};
use diorama_config::boot;

// ---- the engine entry -----------------------------------------------------

/// The Venue Mirror engine's CLI.
#[derive(Parser)]
#[command(name = "diorama-venue-engine", version, about)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

/// The subcommands: `run` | `selftest` (the same shape as the mainnet
/// engine's, minus `rewind` — the venue's journal holds only the engine's own
/// writes, so a parent-diff rewind is not a venue operation).
#[derive(Subcommand)]
enum Cmd {
    /// Run the engine loops and the HTTP API.
    Run {
        #[arg(long, default_value = diorama_config::boot::DEFAULT_UNIT_PATH)]
        config: std::path::PathBuf,
    },
    /// Run the forwarder anvil V forks through (bounded attempts, failover
    /// between the instance's fork sources).
    ForkSource {
        #[arg(long, default_value = diorama_config::boot::DEFAULT_UNIT_PATH)]
        config: std::path::PathBuf,
    },
    /// Write the unit's anvil start values to a file the anvil pod sources.
    AnvilEnv {
        #[arg(long, default_value = diorama_config::boot::DEFAULT_UNIT_PATH)]
        config: std::path::PathBuf,
        #[arg(long)]
        out: std::path::PathBuf,
    },
    /// End-to-end self test against a public RPC + one scratch Anvil fork.
    Selftest {
        #[arg(long)]
        rpc: String,
        #[arg(long)]
        target_rpc: String,
        #[arg(long, default_value = diorama_config::boot::DEFAULT_UNIT_PATH)]
        config: std::path::PathBuf,
        /// Minimum windows to compose (the run continues until a window
        /// composes a change).
        #[arg(long, default_value_t = 5)]
        windows: u64,
        /// The wait bound for one window's source movement (the operator's
        /// observed source cadence, not a code constant).
        #[arg(long)]
        move_wait_secs: u64,
        /// Stop after this many windows even if none composed a change.
        /// `0` = no code-side cap (the process/Job deadline bounds the run).
        #[arg(long, default_value_t = 0)]
        max_windows: u64,
    },
}

/// The Venue Mirror engine's entrypoint (the bin is the shell over this; the
/// same shell as `diorama-mainnet-engine`, R3).
///
/// Boot order: wait for anvil V, assert the chain, reconcile the
/// registry (reset detection + the epoch rule; the reconcile also anchors the
/// epoch pin before any writes exist — the counterpart of the mainnet
/// engine's explicit boot anchor), run the at-pin probes, then serve the HTTP
/// surface and the driver loop. A boot fault is fatal: a driver over the wrong
/// chain or a broken registry must not serve.
///
/// Shutdown mirrors the mainnet engine's: the signal aborts the tasks; every
/// mutation persists its state as it happens (shadow registry, cursor), so
/// there is nothing to drain.
pub async fn main_entry(args: Vec<String>) -> Result<()> {
    diorama_config::boot::init_logging();
    let cli: Cli = boot::parse_cli("diorama-venue-engine", args);
    match cli.cmd {
        Cmd::Run { config } => run(config).await,
        Cmd::ForkSource { config } => diorama_devnet::fork_source::run(&config).await,
        Cmd::AnvilEnv { config, out } => Ok(diorama_config::boot::write_anvil_env(&config, &out)?),
        Cmd::Selftest {
            rpc,
            target_rpc,
            config,
            windows,
            move_wait_secs,
            max_windows,
        } => {
            selftest_cmd(
                config,
                crate::selftest::Targets {
                    rpc,
                    anvil: target_rpc,
                },
                windows,
                std::time::Duration::from_secs(move_wait_secs),
                max_windows,
            )
            .await
        }
    }
}

/// The `selftest` subcommand: load the instance, run the scratch-anvil
/// pipeline against the real source, and exit with its verdict.
async fn selftest_cmd(
    config: std::path::PathBuf,
    targets: crate::selftest::Targets,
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
            require_wiring(cfg, unresolved, "venue selftest wiring", &[])
                .map_err(crate::error::Error::from)
        },
        move |cfg| {
            Box::pin(crate::selftest::run(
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

async fn run(config: std::path::PathBuf) -> Result<()> {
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
        "venue engine wiring"
    }

    fn urls(cfg: &diorama_config::Unit) -> Result<(diorama_config::Endpoints, String)> {
        Ok(cfg.chain_urls()?)
    }

    fn context(
        cfg: diorama_config::Unit,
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
                tokio::spawn(crate::feeds::run(ctx.clone())),
            ];
            Ok(tasks)
        })
    }
}
