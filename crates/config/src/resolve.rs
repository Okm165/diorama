//! Endpoint references: every `@name` a section writes, expanded against the
//! unit's `[endpoints]` groups before validation, and the attributes (roles,
//! chain id, weight, log cap) a pool recovers for a URL list.
use std::collections::BTreeMap;

use crate::endpoints::EndpointGroup;
use crate::unit::Unit;
use crate::ConfigError;

impl Unit {
    /// Expand every `@name` endpoint reference against `[endpoints]`. The
    /// loader calls this once, after `${VAR}` expansion and before `check`,
    /// so every consumer sees concrete URL lists and the group table stays
    /// the single home of the unit's endpoints.
    pub fn resolve_endpoints(&mut self) -> Result<(), ConfigError> {
        let mut issues = Vec::new();
        self.bind_target_chain_id(&mut issues);
        let groups = self.endpoints.clone();
        self.resolve_chain_endpoints(&groups, &mut issues);
        self.resolve_venue_endpoints(&groups, &mut issues);
        if issues.is_empty() {
            Ok(())
        } else {
            Err(ConfigError::Invalid { issues })
        }
    }

    /// The fork's endpoint group takes its chain id from the chain's row, so
    /// the id is stated once: the group the engine's target names gets
    /// `chain_id = evm_chain_id`, and the pool's per-endpoint chain assert
    /// pins the remapped id. A group that declares a different id is a config
    /// error, never a silent override.
    fn bind_target_chain_id(&mut self, issues: &mut Vec<String>) {
        let Some(evm_chain_id) = self.evm_chain_id() else {
            return;
        };
        let reference = self
            .engine
            .as_ref()
            .and_then(|engine| engine.anvil.target_url.clone());
        let Some(name) = reference.as_deref().and_then(|r| r.strip_prefix('@')) else {
            return;
        };
        let Some(group) = self.endpoints.get_mut(name) else {
            return; // the expansion names the unknown group
        };
        match group.chain_id {
            None => group.chain_id = Some(evm_chain_id),
            Some(declared) if declared == evm_chain_id => {}
            Some(declared) => issues.push(format!(
                "endpoints.{name}.chain_id {declared} disagrees with the chain's \
                 evm_chain_id {evm_chain_id}; drop it (the chain's row is its single home)"
            )),
        }
    }

    /// Recover the attributes of `urls` from the named groups. Expansion
    /// deliberately keeps the URL list as the single value; this map restores
    /// the roles/chain id/weight for the consumer that builds the pool. A URL
    /// not named by any group is an unqualified endpoint (no declared roles,
    /// no chain assert).
    pub fn endpoint_specs(&self, urls: &[String]) -> Vec<diorama_anvil::EndpointSpec> {
        urls.iter()
            .map(|url| {
                let group = self.endpoints.values().find(|group| {
                    group
                        .http_all()
                        .iter()
                        .chain(group.ws_all().iter())
                        .flat_map(|value| value.split(','))
                        .any(|value| value.trim().trim_end_matches('/') == url)
                });
                match group {
                    Some(group) => {
                        // Nested entries carry per-URL capabilities, weight
                        // and log cap; flat-list URLs ride the group-level
                        // attributes. The capability names are parsed here so
                        // a config typo is a load error, not a silent
                        // unclaimed capability at admission time.
                        let capabilities = group
                            .capabilities_for(url)
                            .unwrap_or_default()
                            .into_iter()
                            .map(|cap| cap.as_str().to_string())
                            .collect();
                        let entry = group.entry_attrs(url);
                        // The typed rows: the entry's, else the group's;
                        // a node that states none is one of the mirror's
                        // own (the defaults `EndpointSpec::url` carries),
                        // and a chain's source or fork node must state its
                        // own (`checks::check_node_rows`).
                        let own = diorama_anvil::EndpointSpec::url(url.clone());
                        diorama_anvil::EndpointSpec {
                            url: url.clone(),
                            roles: capabilities,
                            chain_id: entry.and_then(|e| e.chain_id).or(group.chain_id),
                            weight: entry.map(|e| e.weight).unwrap_or(group.weight),
                            max_log_range: entry
                                .and_then(|e| e.max_log_range)
                                .or(group.max_log_range)
                                .unwrap_or(diorama_anvil::DEFAULT_MAX_LOG_RANGE_BLOCKS),
                            state: entry.and_then(|e| e.state).or(group.state).unwrap_or(own.state),
                            batch_max: entry.and_then(|e| e.batch_max).or(group.batch_max).unwrap_or(own.batch_max),
                            rate_per_minute: entry.and_then(|e| e.rate_per_minute).or(group.rate_per_minute),
                            rate_per_second: entry.and_then(|e| e.rate_per_second).or(group.rate_per_second),
                        }
                    }
                    None => diorama_anvil::EndpointSpec::url(url.clone()),
                }
            })
            .collect()
    }

    /// A chain unit's endpoint references: its source, its fork, the engine's
    /// target and the source-sync boundary.
    fn resolve_chain_endpoints(
        &mut self,
        groups: &BTreeMap<String, EndpointGroup>,
        issues: &mut Vec<String>,
    ) {
        if let Some(chain) = &mut self.chain {
            if let Err(error) = chain.source.expand(groups) {
                issues.push(format!("chain.source: {error}"));
            }
            if let Err(error) = chain.fork.expand(groups) {
                issues.push(format!("chain.fork: {error}"));
            }
        }
        if let Some(engine) = &mut self.engine {
            expand_optional_http("engine.anvil.target_url", &mut engine.anvil.target_url, groups, issues);
            expand_http_list("engine.beacon.urls", &mut engine.beacon.urls, groups, issues);
            expand_optional_http(
                "engine.source_sync.engine_url",
                &mut engine.source_sync.engine_url,
                groups,
                issues,
            );
        }
    }

    /// The venue's upstream, its endpoint references resolved.
    fn resolve_venue_endpoints(
        &mut self,
        groups: &BTreeMap<String, EndpointGroup>,
        issues: &mut Vec<String>,
    ) {
        if let Some(venue) = &mut self.venue {
            if let Err(error) = venue.source.rest.expand(groups) {
                issues.push(format!("venue.source.rest: {error}"));
            }
            if let Err(error) = venue.source.ws.expand(groups) {
                issues.push(format!("venue.source.ws: {error}"));
            }
        }
    }
}

/// Expand one optional `@name` reference to the group's primary HTTP URL.
fn expand_optional_http(
    key: &str,
    value: &mut Option<String>,
    groups: &BTreeMap<String, EndpointGroup>,
    issues: &mut Vec<String>,
) {
    if let Some(url) = value {
        expand_http(key, url, groups, issues);
    }
}

/// Expand one `@name` reference to the group's primary HTTP URL.
fn expand_http(
    key: &str,
    value: &mut String,
    groups: &BTreeMap<String, EndpointGroup>,
    issues: &mut Vec<String>,
) {
    let Some(name) = value.strip_prefix('@') else {
        // A singular field (a write/control target) cannot be a comma list:
        // silently taking the first entry would look like failover but is not.
        if value.contains(',') {
            issues.push(format!(
                "{key}: a single endpoint is required, but the value is a comma-separated list"
            ));
        }
        return;
    };
    let Some(group) = groups.get(name) else {
        issues.push(format!("{key}: unknown endpoint group @{name}"));
        return;
    };
    let mut urls = Vec::new();
    for url in group.http_all() {
        for part in url.split(',') {
            push_url(&mut urls, part);
        }
    }
    match urls.as_slice() {
        [url] => *value = url.clone(),
        [] => issues.push(format!(
            "{key}: endpoint group @{name} has no http endpoints"
        )),
        _ => issues.push(format!(
            "{key}: endpoint group @{name} resolves to {} endpoints; a single endpoint is required",
            urls.len()
        )),
    }
}

/// Append one URL unless it is already present (the list's dedup rule).
fn push_url(out: &mut Vec<String>, value: &str) {
    let value = value.trim().trim_end_matches('/');
    if !value.is_empty() && !out.iter().any(|known| known == value) {
        out.push(value.to_string());
    }
}

/// Append a group's HTTP entries (each may itself be comma-separated).
fn append_group_http(out: &mut Vec<String>, group: &EndpointGroup) {
    for url in group.http_all() {
        for part in url.split(',') {
            push_url(out, part);
        }
    }
}

/// Expand `@name` entries in a list to the group's HTTP URLs.
fn expand_http_list(
    key: &str,
    values: &mut Vec<String>,
    groups: &BTreeMap<String, EndpointGroup>,
    issues: &mut Vec<String>,
) {
    let mut out = Vec::new();
    for value in values.drain(..) {
        match value.strip_prefix('@') {
            // The one-env-var form is a comma-separated list for every URL
            // field, not only for the `Endpoints` newtype.
            None => {
                for part in value.split(',') {
                    push_url(&mut out, part);
                }
            }
            Some(name) => match groups.get(name) {
                Some(group) if !group.http_all().is_empty() => append_group_http(&mut out, group),
                _ => issues.push(format!("{key}: unknown or empty endpoint group @{name}")),
            },
        }
    }
    *values = out;
}

