//! The chain engine's CLI: one binary for every chain unit. `run` and
//! `rewind` go to the follower the unit's rows name
//! (`[engine.bundle] driver`); `fork-source`, `endpoint-guard` and
//! `anvil-env` are the same for every chain.
use clap::{Parser, Subcommand};
use diorama_config::bundle::FollowDriver;
use diorama_config::Unit;
use std::path::{Path, PathBuf};

/// What can stop a command.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Config(#[from] diorama_config::ConfigError),
    #[error(transparent)]
    Shell(#[from] diorama_devnet::engine::ShellFault),
    /// The follower the unit names failed (its own taxonomy).
    #[error(transparent)]
    Follower(Box<dyn std::error::Error + Send + Sync>),
    /// The command line asks what the unit's follower does not do.
    #[error("{0}")]
    Usage(String),
}

impl From<crate::parent::Error> for Error {
    fn from(fault: crate::parent::Error) -> Self {
        Self::Follower(Box::new(fault))
    }
}

impl From<crate::window::Error> for Error {
    fn from(fault: crate::window::Error) -> Self {
        Self::Follower(Box::new(fault))
    }
}

/// The chain engine's CLI.
#[derive(Parser)]
#[command(name = "diorama-chain-engine", version, about)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the follower's loops and the HTTP API.
    Run {
        #[arg(long, default_value = diorama_config::boot::DEFAULT_UNIT_PATH)]
        config: PathBuf,
    },
    /// Run the forwarder the unit's anvil forks through (bounded attempts,
    /// failover between the unit's fork sources).
    ForkSource {
        #[arg(long, default_value = diorama_config::boot::DEFAULT_UNIT_PATH)]
        config: PathBuf,
    },
    /// Serve the chain's endpoint in front of the unit's anvil: the real
    /// endpoint's refusals where anvil would not refuse (a log range wider
    /// than the chain's), everything else forwarded.
    EndpointGuard {
        #[arg(long, default_value = diorama_config::boot::DEFAULT_UNIT_PATH)]
        config: PathBuf,
    },
    /// Write the unit's anvil start values to a file the anvil pod sources.
    AnvilEnv {
        #[arg(long, default_value = diorama_config::boot::DEFAULT_UNIT_PATH)]
        config: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Rewind the last N applied parent blocks (parent: journal-based).
    Rewind {
        #[arg(long, default_value = diorama_config::boot::DEFAULT_UNIT_PATH)]
        config: PathBuf,
        #[arg(long)]
        blocks: u64,
    },
}

/// The engine's entrypoint (the bin is the shell over this).
///
/// Boot order (each follower's): wait for the fork, assert the chain, anchor
/// the epoch pin, audit the declared capabilities, then serve the HTTP
/// surface and the loops. A boot fault is fatal: a follower over the wrong
/// chain or an unanchored epoch must not serve. Shutdown: the signal aborts
/// the tasks; every mutation persists its state as it happens, so there is
/// nothing to drain.
pub async fn main_entry(args: Vec<String>) -> Result<(), Error> {
    diorama_config::boot::init_logging();
    let cli: Cli = diorama_config::boot::parse_cli("diorama-chain-engine", args);
    match cli.cmd {
        Cmd::Run { config } => match driver(&config)? {
            FollowDriver::Parent => Ok(crate::parent::service::run(config).await?),
            FollowDriver::Window => Ok(crate::window::service::run(config).await?),
        },
        Cmd::ForkSource { config } => diorama_devnet::fork_source::run(&config).await,
        Cmd::EndpointGuard { config } => diorama_devnet::endpoint_guard::run(&config).await,
        Cmd::AnvilEnv { config, out } => Ok(diorama_config::boot::write_anvil_env(&config, &out)?),
        Cmd::Rewind { config, blocks } => match driver(&config)? {
            FollowDriver::Parent => Ok(crate::parent::service::rewind_cmd(config, blocks).await?),
            FollowDriver::Window => Err(Error::Usage(
                "rewind is the parent follower's (its journal holds the parent's before-values); \
                 this unit's journal holds the engine's own writes: POST /admin/rewind"
                    .into(),
            )),
        },
    }
}

/// The follower the unit names.
fn driver(config: &Path) -> Result<FollowDriver, Error> {
    let (unit, _) = Unit::inspect(config)?;
    let engine = unit.engine.as_ref().ok_or_else(|| diorama_config::ConfigError::Invalid {
        issues: vec!["a chain unit requires [engine]".into()],
    })?;
    Ok(engine.bundle.driver)
}
