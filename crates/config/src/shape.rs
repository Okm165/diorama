//! A unit's shape: the keys it is configured with, and the rule that every
//! unit of a kind has the same ones. Units of a kind differ in values (a
//! chain's id, a list's entries), never in keys or sections — a key one chain
//! has and another lacks is a difference in kind hidden as configuration.
//!
//! The shape is read over the tracked layers (the defaults and the unit's
//! file): a host's file is a host's. Rows keyed by name (`[chains.<name>]`,
//! `[endpoints.<name>]`, `[venue.<name>]`) are compared by their keys, not
//! their names; a venue's `adapter` table is its protocol's (checked by
//! [`crate::adapters`]), and an array is one leaf.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::unit::Kind;
use crate::{ConfigError, Layers};

/// The tables whose keys are row names, not keys.
const ROWS: [&str; 3] = ["chains", "endpoints", "venue"];

/// Every leaf key of a TOML value, as a dotted path (an array is a leaf).
pub(crate) fn leaves(value: &toml::Value) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    walk(value, "", &mut out, false);
    out
}

/// A unit's shape: its leaves, row names folded to `*`, a venue row's
/// adapter table and the free-form `client.env` taken whole.
pub fn of(value: &toml::Value) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    walk(value, "", &mut out, true);
    out
}

fn walk(value: &toml::Value, prefix: &str, out: &mut BTreeSet<String>, fold: bool) {
    let Some(table) = value.as_table() else {
        out.insert(prefix.to_string());
        return;
    };
    for (key, item) in table {
        let parent_is_rows = ROWS.contains(&prefix);
        let segment = if fold && parent_is_rows { "*" } else { key.as_str() };
        let path = if prefix.is_empty() {
            segment.to_string()
        } else {
            format!("{prefix}.{segment}")
        };
        let opaque = fold && (path == "client.env" || path.starts_with("venue.*.adapter"));
        if opaque {
            out.insert(path);
        } else {
            walk(item, &path, out, fold);
        }
    }
}

/// The units at `paths`, grouped by kind, each kind's shapes compared: one
/// issue per key a unit has and another of its kind lacks.
pub fn check_units(paths: &[impl AsRef<Path>]) -> Result<(), ConfigError> {
    let mut by_kind: BTreeMap<Kind, Vec<(String, BTreeSet<String>)>> = BTreeMap::new();
    for path in paths {
        let path = path.as_ref();
        let layers = Layers::read(path)?;
        let kind = kind_from(&layers.unit.1, path)?;
        let mut tracked = layers.defaults;
        crate::merge(&mut tracked, layers.unit.1);
        by_kind.entry(kind).or_default().push((path.display().to_string(), of(&tracked)));
    }
    let mut issues = Vec::new();
    for units in by_kind.values() {
        for (a, shape_a) in units {
            for (b, shape_b) in units {
                for key in shape_a.difference(shape_b) {
                    issues.push(format!("{a} sets `{key}` and {b}, a unit of the same kind, does not"));
                }
            }
        }
    }
    if issues.is_empty() {
        Ok(())
    } else {
        Err(ConfigError::Invalid { issues })
    }
}

fn kind_from(unit: &toml::Value, path: &Path) -> Result<Kind, ConfigError> {
    unit.get("unit")
        .and_then(|meta| meta.get("kind"))
        .cloned()
        .and_then(|raw| serde::Deserialize::deserialize(raw).ok())
        .ok_or_else(|| ConfigError::Invalid {
            issues: vec![format!("{}: [unit] kind is missing or unknown", path.display())],
        })
}
