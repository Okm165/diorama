//! `diorama-config`: check | shape | scenario | get | export-env
//! (`--section client` renders the consumer-facing endpoint block, `--section
//! anvil` a chain fork's start values).
//!
//! The single owner of config semantics: the layered loader lives in this
//! package's library; this binary is the scripting surface for it.
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "diorama-config",
    version,
    about = "The units' configuration CLI"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Validate a unit (its three layers, structural checks, a deploy-time
    /// wiring report).
    Check {
        /// Path to config/units/<unit>/unit.toml.
        unit: PathBuf,
    },
    /// Compare units' shapes: every unit of a kind must carry the same keys.
    Shape {
        /// Paths to config/units/<unit>/unit.toml, any kinds.
        units: Vec<PathBuf>,
    },
    /// Validate the scenario table (`config/scenario.toml`): the asset rows,
    /// the chain-999 pools and their declared writer.
    Scenario {
        /// Path to config/scenario.toml.
        table: PathBuf,
    },
    /// Print one value by dotted path (e.g. `chain.fork_offset`).
    Get {
        /// Path to config/units/<unit>/unit.toml.
        unit: PathBuf,
        /// Dotted path into the merged unit.
        path: String,
    },
    /// Print shell-ready KEY=VALUE lines for one section.
    ExportEnv {
        /// Path to config/units/<unit>/unit.toml.
        unit: PathBuf,
        /// Section name (known: anvil, client).
        #[arg(long, alias = "for", default_value = "anvil")]
        section: String,
    },
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            // The config error's Display already renders the issue list; the
            // cause chain is appended when a lower boundary named one.
            eprintln!("Error: {e}");
            let mut source = std::error::Error::source(&e);
            while let Some(s) = source {
                eprintln!("  caused by: {s}");
                source = s.source();
            }
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), diorama_config::ConfigError> {
    match Cli::parse().cmd {
        Cmd::Check { unit } => {
            let (inst, unresolved) = diorama_config::Unit::inspect(&unit)?;
            println!("{}: ok", inst.unit.name);
            if !unresolved.is_empty() {
                println!("deploy-time wiring (resolved from the pod environment):");
                for var in unresolved {
                    println!("  ${{{var}}}");
                }
            }
        }
        Cmd::Scenario { table } => {
            let scenario = diorama_config::ScenarioTable::load(&table)?;
            println!("{}: ok", table.display());
            for pool in scenario.pools() {
                println!(
                    "  pool {} on chain {} ({}): held to the venue's {}, arbitrage {}",
                    pool.pool,
                    pool.chain,
                    pool.asset,
                    pool.reference,
                    if pool.arbitrage { "on" } else { "off" }
                );
            }
        }
        Cmd::Shape { units } => {
            diorama_config::shape::check_units(&units)?;
            println!("{} units: every unit of a kind has one shape", units.len());
        }
        Cmd::Get { unit, path } => {
            let (inst, _) = diorama_config::Unit::inspect(&unit)?;
            println!("{}", render(&inst.get(&path)?));
        }
        Cmd::ExportEnv { unit, section } => {
            let (inst, _) = diorama_config::Unit::inspect(&unit)?;
            for line in inst.export_env(&section)? {
                println!("{line}");
            }
        }
    }
    Ok(())
}

fn render(value: &toml::Value) -> String {
    match value {
        toml::Value::String(s) => s.clone(),
        toml::Value::Integer(i) => i.to_string(),
        toml::Value::Float(f) => f.to_string(),
        toml::Value::Boolean(b) => b.to_string(),
        // A list prints one element per line (a script reads it with `read`).
        toml::Value::Array(items) => items.iter().map(render).collect::<Vec<_>>().join("\n"),
        other => toml::to_string_pretty(other).unwrap_or_else(|_| format!("{other:?}")),
    }
}
