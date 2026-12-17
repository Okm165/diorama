//! `diorama-config` — the units' configuration: one grammar, three layers.
//!
//! `config/defaults.toml` (the kinds' shared values; embedded at build time)
//! <- `config/units/<unit>/unit.toml` (the unit's specialization, tracked)
//! <- `config/units/<unit>/host.toml` (this host's endpoints, keys and pins;
//! gitignored, the tracked `host.example.toml` beside it standing in on a
//! fresh clone) <- `DIORAMA__*` environment overrides (operator debug tooling,
//! logged loudly). Tables merge, arrays replace, unknown keys are errors at
//! every level, and a key set in two of the three files is refused: every
//! fact has one home.
//!
//! `${VAR}` references in string values resolve from the environment at load
//! time — but the deployment model forbids them (`scripts/config-lint.sh`
//! fails on any in a TOML layer). [`Unit::inspect`] is the one entry every
//! service and the tooling share: it reports unresolved wiring instead of
//! failing on it — each service then requires only its own sections by name.
//!
//! The loader is the only environment reader: services never call
//! `std::env::var` themselves ([`boot::init_logging`] is the one exception,
//! and it lives here for exactly that reason).

pub mod adapters;
pub mod boot;
pub mod bundle;
mod chain_id;
mod checks;
mod endpoints;
mod env;
mod export;
mod resolve;
mod scenario;
mod sections;
pub mod served;
pub mod shape;
mod unit;

pub use adapters::Protocol;
pub use chain_id::{
    mirror_chain_id, mirrored_chain_id, MIRROR_CHAIN_ID_OFFSET,
};
pub use endpoints::{Capability, EndpointEntry, EndpointGroup, Endpoints, WsEndpoints};
pub use env::{require_resolved, require_resolved_logged};
pub use scenario::{
    PoolList, ScenarioArbitrageur, ScenarioAsset, ScenarioChain, ScenarioPool, ScenarioRelease, ScenarioStock,
    ScenarioTable, VenueMarket, SCENARIO_POOL_CHAINS,
};
pub use sections::{
    AccountMappingSpec, BeaconSection, CctpChain, CctpLane, CctpSection, ClosuresSection, EngineAnvil, EngineSection,
    EngineSource, FeedBridgeSection, FeedSection, FixedSlotsSpec, ForkSourceSection, HttpSection,
    JournalSection, LaneFee, LenderSpec, LoopsSection, MappingSpec, OracleWord, OwnershipSection, PoolsSection, PrintFeed,
    PrintSyncSection, Probe, RelayerMode, SourceSyncSection, Sweep, TotalSpec, VenueSection, VenueSource,
    VerifierSection,
};
pub use unit::{
    MemoryWatch,
    ChainRow, ChainSection, ClientSection, FollowHead, Kind, OwnChain, Unit, UnitMeta,
    WatchEntry, RETH_STATE_WINDOW_BLOCKS, rate_part, Spender,
};

use std::path::{Path, PathBuf};

use serde::Deserialize;

/// The workspace defaults: the single home of every shared number. Embedded
/// so services and the CLI read the same file without a second mount.
pub(crate) const DEFAULTS: &str = include_str!("../../../config/defaults.toml");

/// Rejected at the load point (no partial config ever escapes).
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("reading {path}")]
    Read {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("parsing {what}")]
    Parse {
        what: String,
        #[source]
        source: toml::de::Error,
    },
    #[error("invalid configuration:\n  - {}", issues.join("\n  - "))]
    Invalid { issues: Vec<String> },
}

impl Unit {
    /// The service and tooling entry: the layered load, `${VAR}` expansion
    /// and structural cross-validation. The unit is returned even when
    /// references are unresolved (the deployment environment resolves each
    /// service's own); the names are reported for the caller to require
    /// per-section (`require_resolved` / `require_resolved_logged`).
    pub fn inspect(path: &Path) -> Result<(Self, Vec<String>), ConfigError> {
        let vars: Vec<(String, String)> = std::env::vars().collect();
        let layers = Layers::read(path)?;
        let (mut unit, unresolved) = layers.merge(&vars)?;
        unit.resolve_endpoints()?;
        unit.check()?;
        Ok((unit, unresolved))
    }
}

/// A unit's three files, parsed: the defaults (pruned to the unit's kind),
/// the unit's own file, and this host's.
pub(crate) struct Layers {
    pub(crate) defaults: toml::Value,
    pub(crate) unit: (String, toml::Value),
    pub(crate) host: Option<(String, toml::Value)>,
}

impl Layers {
    /// Read `unit.toml` at `path` and its host file beside it: `host.toml`,
    /// else the tracked `host.example.toml` (loudly: a fresh clone's check);
    /// a deployment mounts the live file and never takes that branch.
    pub(crate) fn read(path: &Path) -> Result<Self, ConfigError> {
        let unit = parse_file(path)?;
        let host = host_file(path).map(|host| parse_file(&host).map(|v| (host.display().to_string(), v))).transpose()?;
        Self::new(unit, path.display().to_string(), host)
    }

    pub(crate) fn new(
        unit: toml::Value,
        unit_name: String,
        host: Option<(String, toml::Value)>,
    ) -> Result<Self, ConfigError> {
        let mut defaults: toml::Value = toml::from_str(DEFAULTS).map_err(|source| ConfigError::Parse {
            what: "config/defaults.toml".into(),
            source,
        })?;
        prune_to_kind(&mut defaults, kind_of(&unit));
        Ok(Self {
            defaults,
            unit: (unit_name, unit),
            host,
        })
    }

    /// Refuse a key set in two layers, then deep-merge, expand `${VAR}`,
    /// apply `DIORAMA__*` overrides and deserialize the typed unit.
    pub(crate) fn merge(self, vars: &[(String, String)]) -> Result<(Unit, Vec<String>), ConfigError> {
        self.check_disjoint()?;
        let what = format!("{} (merged with config/defaults.toml and its host file)", self.unit.0);
        let mut merged = self.defaults;
        merge(&mut merged, self.unit.1);
        if let Some((_, host)) = self.host {
            merge(&mut merged, host);
        }
        let unresolved = env::expand(&mut merged, vars);
        env::apply_overrides(&mut merged, vars)?;
        let unit = Unit::deserialize(merged).map_err(|source| ConfigError::Parse { what, source })?;
        Ok((unit, unresolved))
    }

    /// Every fact has one home: a key (a table's leaf; an array is one leaf)
    /// set in two of the three files is a load error naming both.
    fn check_disjoint(&self) -> Result<(), ConfigError> {
        let mut layers = vec![("config/defaults.toml".to_string(), shape::leaves(&self.defaults))];
        layers.push((self.unit.0.clone(), shape::leaves(&self.unit.1)));
        if let Some((name, host)) = &self.host {
            layers.push((name.clone(), shape::leaves(host)));
        }
        let mut issues = Vec::new();
        for (i, (a, keys_a)) in layers.iter().enumerate() {
            for (b, keys_b) in &layers[i + 1..] {
                for key in keys_a.intersection(keys_b) {
                    issues.push(format!("`{key}` is set in both {a} and {b}; a key has one home"));
                }
            }
        }
        if issues.is_empty() {
            Ok(())
        } else {
            Err(ConfigError::Invalid { issues })
        }
    }
}

/// The host file beside a unit file: `host.toml`, else `host.example.toml`.
fn host_file(unit_path: &Path) -> Option<PathBuf> {
    let live = unit_path.with_file_name("host.toml");
    if live.exists() {
        return Some(live);
    }
    let example = unit_path.with_file_name("host.example.toml");
    example.exists().then(|| {
        tracing::warn!(
            host = %example.display(),
            "the unit's host.toml is absent; loading the tracked host.example.toml"
        );
        example
    })
}

fn parse_file(path: &Path) -> Result<toml::Value, ConfigError> {
    let src = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    toml::from_str(&src).map_err(|source| ConfigError::Parse {
        what: path.display().to_string(),
        source,
    })
}

/// The kind a unit file declares, if it declares one (a missing kind is left
/// to the deserializer, which names it).
fn kind_of(unit: &toml::Value) -> Option<Kind> {
    let raw = unit.get("unit")?.get("kind")?.clone();
    Kind::deserialize(raw).ok()
}

/// Drop the sections the unit's kind does not own from the defaults layer.
fn prune_to_kind(defaults: &mut toml::Value, kind: Option<Kind>) {
    let (Some(kind), Some(root)) = (kind, defaults.as_table_mut()) else {
        return;
    };
    for section in Kind::all_sections() {
        if !kind.sections().contains(&section) {
            root.remove(section);
        }
    }
}

/// Deep merge: tables merge key by key; everything else (scalars, arrays)
/// replaces. Arrays never concatenate - an override is the whole list.
pub(crate) fn merge(base: &mut toml::Value, over: toml::Value) {
    match (base, over) {
        (toml::Value::Table(base), toml::Value::Table(over)) => {
            for (key, value) in over {
                match base.get_mut(&key) {
                    Some(slot) => merge(slot, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        (slot, over) => *slot = over,
    }
}

#[cfg(test)]
mod tests;
