//! Cross-validation: every unit's structural rules, each failure naming the
//! key and the reason. The kind decides which sections a unit carries; the
//! chains table is checked for every unit (it is shared).
use alloy_primitives::Address;
use std::collections::{BTreeMap, HashSet};

use crate::endpoints::{EndpointGroup, Endpoints, WsEndpoints, HTTPS_SCHEME, HTTP_SCHEME};
use crate::sections::{CctpSection, EngineAnvil, EngineSection, FeedBridgeSection, VenueSource};
use crate::chain_id::mirror_chain_id;
use crate::unit::{Kind, Unit, RETH_STATE_WINDOW_BLOCKS};
use crate::ConfigError;

/// The attributes one endpoint group or nested entry declares for its URLs:
/// the capability set, the chain the endpoint must answer, its pool weight
/// and its `eth_getLogs` cap.
type Attributes = (
    std::collections::BTreeSet<String>,
    Option<u64>,
    u32,
    Option<u64>,
);

/// The one cross-group conflict check, shared by flat URLs and nested
/// entries: a URL declared twice must carry the same capabilities, chain,
/// weight and log cap, or the pool's admission would depend on which
/// declaration the loader happened to expand first.
fn check_seen(
    seen: &mut BTreeMap<String, Attributes>,
    key: &str,
    url: &str,
    attributes: &Attributes,
    issues: &mut Vec<String>,
) {
    match seen.get(url) {
        None => {
            seen.insert(url.to_string(), attributes.clone());
        }
        Some(known) if known == attributes => {}
        Some(_) => issues.push(format!(
            "{key}: {} is also declared in another endpoint group with \
             different capabilities/chain_id/weight/max_log_range",
            diorama_anvil::endpoint_label(url)
        )),
    }
}

/// One nested entry: its capability names must parse through the typed
/// vocabulary, its URLs must carry a valid scheme, and its attribute tuple
/// participates in the same cross-group conflict check as flat URLs.
fn check_endpoint_entry(
    key: &str,
    group: &EndpointGroup,
    entry: &crate::endpoints::EndpointEntry,
    seen: &mut BTreeMap<String, Attributes>,
    issues: &mut Vec<String>,
) {
    if let Err(why) = group.capabilities_for(&entry.url) {
        issues.push(format!("{key}: {why}"));
    }
    if entry.capabilities.is_empty() {
        issues.push(format!(
            "{key}: entry {} declares no capabilities (state what it serves)",
            diorama_anvil::endpoint_label(&entry.url)
        ));
    }
    let entry_attributes = (
        entry.capabilities.iter().cloned().collect(),
        entry.chain_id,
        entry.weight,
        entry.max_log_range,
    );
    for url in [Some(&entry.url), entry.ws.as_ref()] {
        let Some(url) = url else { continue };
        if !url.starts_with("http://")
            && !url.starts_with("https://")
            && !url.starts_with("ws://")
            && !url.starts_with("wss://")
        {
            issues.push(format!(
                "{key}: entry {} is not an http(s)/ws(s) URL",
                diorama_anvil::endpoint_label(url)
            ));
        }
        check_seen(seen, key, url, &entry_attributes, issues);
    }
    if entry.weight == 0 {
        issues.push(format!(
            "{key}: entry {} weight must be >= 1",
            diorama_anvil::endpoint_label(&entry.url)
        ));
    }
    if entry.max_log_range == Some(0) {
        issues.push(format!(
            "{key}: entry {} max_log_range must be > 0",
            diorama_anvil::endpoint_label(&entry.url)
        ));
    }
}

impl Unit {
    /// Cross-validation. Every failure names the key and the reason.
    pub fn check(&self) -> Result<(), ConfigError> {
        let mut issues = Vec::new();
        self.check_kind(&mut issues);
        self.check_chains(&mut issues);
        self.check_endpoint_groups(&mut issues);
        self.check_node_rows(&mut issues);
        self.check_endpoint_policy(&mut issues);
        self.check_sections(&mut issues);
        if issues.is_empty() {
            Ok(())
        } else {
            Err(ConfigError::Invalid { issues })
        }
    }

    /// Exactly the kind's sections are present: a chain unit carries its
    /// chain and engine, a venue unit its venue, a bridge its bridge. Composition happens across units, never
    /// inside one file.
    fn check_kind(&self, issues: &mut Vec<String>) {
        let present = [
            ("chain", self.chain.is_some()),
            ("engine", self.engine.is_some()),
            ("watchlist", !self.watchlist.is_empty()),
            ("venue", self.venue.is_some()),
            ("pools", self.pools.is_some()),
            ("bridge", self.bridge.is_some()),
        ];
        let own = self.unit.kind.sections();
        let required: &[&str] = match self.unit.kind {
            Kind::Chain => &["chain", "engine"],
            Kind::Venue => &["venue"],
            Kind::Pools => &["pools"],
            Kind::Bridge => &["bridge"],
        };
        let kind = format!("{:?}", self.unit.kind).to_lowercase();
        for (section, is_present) in present {
            if is_present && !own.contains(&section) {
                issues.push(format!("a {kind} unit must not carry [{section}]"));
            }
            if !is_present && required.contains(&section) {
                issues.push(format!("a {kind} unit requires [{section}]"));
            }
        }
    }

    /// A chain unit's engine and its guard reach the chain's node (its row's
    /// `node` Service), never the guard: the guard refuses the cheatcodes
    /// the engine calls, and a guard fronting itself would loop.
    fn check_drives_the_node(&self, issues: &mut Vec<String>) {
        let Some(row) = (self.unit.kind == Kind::Chain)
            .then(|| self.chains.get(&self.unit.name))
            .flatten()
        else {
            return;
        };
        let node = service_of(&row.node).unwrap_or_default();
        let target = self
            .engine
            .as_ref()
            .and_then(|engine| engine.anvil.target_url.as_deref());
        let upstream = self
            .chain
            .as_ref()
            .map(|chain| chain.endpoint_guard.upstream.as_str());
        for (key, url) in [
            ("engine.anvil.target_url", target),
            ("chain.endpoint_guard.upstream", upstream),
        ] {
            if let Some(url) = url.filter(|url| service_of(url) != Some(node)) {
                issues.push(format!(
                    "{key} names `{}`, not the chain's node `{node}` (chains.{}.node)",
                    diorama_anvil::endpoint_label(url),
                    self.unit.name
                ));
            }
        }
    }

    /// The chains table: every row's wire id is the mirror of its real id,
    /// its addresses are http URLs; a chain unit is a row.
    fn check_chains(&self, issues: &mut Vec<String>) {
        for (name, row) in &self.chains {
            check_evm_chain_id(&format!("chains.{name}"), row.evm_chain_id, row.id, issues);
            check_http_url(&format!("chains.{name}.rpc"), &row.rpc, issues);
            check_http_url(&format!("chains.{name}.node"), &row.node, issues);
            check_http_url(&format!("chains.{name}.admin"), &row.admin, issues);
            if service_of(&row.node) == service_of(&row.rpc) {
                issues.push(format!(
                    "chains.{name}.node names `{}`, the Service of chains.{name}.rpc: that is the endpoint a consumer is \
                     given, which refuses the cheatcodes; diorama's services drive the node itself (`anvil-<label>-node`)",
                    service_of(&row.node).unwrap_or_default()
                ));
            }
        }
        self.check_drives_the_node(issues);
        if self.unit.kind == Kind::Chain && !self.chains.contains_key(&self.unit.name) {
            issues.push(format!(
                "unit.name `{}` is a chain unit's name but not a row of [chains]",
                self.unit.name
            ));
        }
        if let Some(chain) = &self.chain {
            if chain.fork_offset >= RETH_STATE_WINDOW_BLOCKS {
                issues.push(format!(
                    "chain.fork_offset {} is outside the source's {}-block state window",
                    chain.fork_offset, RETH_STATE_WINDOW_BLOCKS
                ));
            }
            if chain.fork_pin == Some(0) {
                issues.push("chain.fork_pin must be a positive block number".into());
            }
            let watch = chain.memory_watch;
            if !(1..=99).contains(&watch.stop_at_percent) {
                issues.push(format!(
                    "chain.memory_watch.stop_at_percent {} must be in 1..=99 (a share of the container's limit)",
                    watch.stop_at_percent
                ));
            }
            if watch.check_secs == 0 {
                issues.push("chain.memory_watch.check_secs must be > 0".into());
            }
            check_http_urls("chain.source", &chain.source, issues);
            check_http_urls("chain.fork", &chain.fork, issues);
        }
    }

    /// The shared pool policy is a config table, so a value that would make a
    /// call return without an attempt or spin hot is a config error here, not
    /// a runtime surprise in a lane.
    fn check_endpoint_policy(&self, issues: &mut Vec<String>) {
        let policy = &self.endpoint_defaults;
        if policy.rounds == 0 {
            issues.push("endpoint_defaults.rounds must be >= 1".into());
        }
        if policy.max_attempts == 0 {
            issues.push("endpoint_defaults.max_attempts must be >= 1".into());
        }
        if policy.cooldown_base_ms == 0 {
            issues.push("endpoint_defaults.cooldown_base_ms must be > 0".into());
        }
        if policy.cooldown_max_ms < policy.cooldown_base_ms {
            issues.push("endpoint_defaults.cooldown_max_ms must be >= cooldown_base_ms".into());
        }
        if policy.emergency_probe_ms == 0 {
            issues.push("endpoint_defaults.emergency_probe_ms must be > 0".into());
        }
    }

    /// Endpoint groups: attributes must be usable, and one URL must not be
    /// declared twice with different roles/chain id/weight/log cap. The
    /// loader expands a URL list before the pool sees it, so a conflicting
    /// duplicate across groups would otherwise be resolved by group order.
    fn check_endpoint_groups(&self, issues: &mut Vec<String>) {
        let mut seen: BTreeMap<String, Attributes> = BTreeMap::new();
        for (name, group) in &self.endpoints {
            let key = format!("endpoints.{name}");
            if group.weight == 0 {
                issues.push(format!("{key}.weight must be >= 1"));
            }
            if group.max_log_range == Some(0) {
                issues.push(format!("{key}.max_log_range must be > 0"));
            }
            // Every endpoint states what it serves: a flat URL list rides the
            // group's roles, which must be non-empty and in the vocabulary
            // (the resolver would otherwise drop an unknown name silently).
            let flat = group.http.iter().chain(group.ws.iter()).any(|url| !url.trim().is_empty());
            if flat && group.roles.is_empty() {
                issues.push(format!(
                    "{key}.roles must declare what its URLs serve (at least one capability)"
                ));
            }
            for role in &group.roles {
                if crate::endpoints::Capability::parse(role).is_none() {
                    issues.push(format!("{key}.roles: unknown capability {role:?}"));
                }
            }
            let attributes = (
                group.roles.iter().cloned().collect(),
                group.chain_id,
                group.weight,
                group.max_log_range,
            );
            for entry in &group.entries {
                check_endpoint_entry(&key, group, entry, &mut seen, issues);
            }
            for url in group.http.iter().chain(group.ws.iter()) {
                for part in url.split(',') {
                    let part = part.trim().trim_end_matches('/');
                    if part.is_empty() {
                        continue;
                    }
                    check_seen(&mut seen, &key, part, &attributes, issues);
                }
            }
        }
    }

    /// The multiplexer's node rows. Every stated limit names its source (an
    /// orphan value is a guess); a chain's source and fork nodes state their
    /// state depth, batch cap and rate source (the rate may be absent, its
    /// source saying why); and a fork's set holds a node that serves state at
    /// a past block (the fork's pin), so the need is refused here rather than
    /// at runtime.
    fn check_node_rows(&self, issues: &mut Vec<String>) {
        use crate::endpoints::Sources;
        let orphans = |key: &str, (state, batch, rate, per_second): (bool, bool, bool, bool), sources: &Sources, issues: &mut Vec<String>| {
            for (stated, source, field) in [
                (state, &sources.state, "state"),
                (batch, &sources.batch_max, "batch_max"),
                (rate, &sources.rate_per_minute, "rate_per_minute"),
                (per_second, &sources.rate_per_second, "rate_per_second"),
            ] {
                if stated && source.is_none() {
                    issues.push(format!("{key}: `{field}` is stated without `sources.{field}`"));
                }
            }
        };
        for (name, group) in &self.endpoints {
            let key = format!("endpoints.{name}");
            orphans(&key, (group.state.is_some(), group.batch_max.is_some(), group.rate_per_minute.is_some(), group.rate_per_second.is_some()), &group.sources, issues);
            if group.batch_max == Some(0) || group.rate_per_minute == Some(0) || group.rate_per_second == Some(0) {
                issues.push(format!("{key}: batch_max, rate_per_minute and rate_per_second must be >= 1"));
            }
            for entry in &group.entries {
                let key = format!("{key} entry {}", diorama_anvil::endpoint_label(&entry.url));
                orphans(&key, (entry.state.is_some(), entry.batch_max.is_some(), entry.rate_per_minute.is_some(), entry.rate_per_second.is_some()), &entry.sources, issues);
                if entry.batch_max == Some(0) || entry.rate_per_minute == Some(0) || entry.rate_per_second == Some(0) {
                    issues.push(format!("{key}: batch_max, rate_per_minute and rate_per_second must be >= 1"));
                }
            }
        }
        self.check_chain_rows(issues);
    }

    /// A chain's source and fork nodes state their rows, and the fork's set
    /// holds a node that serves state at a past block ([`Self::check_node_rows`]).
    fn check_chain_rows(&self, issues: &mut Vec<String>) {
        use crate::endpoints::EndpointEntry;
        let Some(chain) = &self.chain else {
            return;
        };
        let row = |url: &str| -> Option<(&crate::endpoints::EndpointGroup, Option<&EndpointEntry>)> {
            self.endpoints.values().find_map(|group| {
                let listed = group.http_all().iter().flat_map(|v| v.split(',').map(str::trim).map(str::to_owned).collect::<Vec<_>>()).any(|v| v.trim_end_matches('/') == url);
                listed.then(|| (group, group.entry_attrs(url)))
            })
        };
        let mut fork_archive = chain.fork.as_slice().is_empty();
        for (lane, urls) in [("chain.source", chain.source.as_slice()), ("chain.fork", chain.fork.as_slice())] {
            for url in urls {
                let label = diorama_anvil::endpoint_label(url);
                let Some((group, entry)) = row(url.trim_end_matches('/')) else {
                    issues.push(format!("{lane}: {label} is in no [endpoints] group, so it states no capabilities"));
                    continue;
                };
                let state = entry.and_then(|e| e.state).or(group.state);
                let sources = entry.map_or(&group.sources, |e| &e.sources);
                let batch = entry.and_then(|e| e.batch_max).or(group.batch_max);
                if state.is_none() || batch.is_none() || sources.rate_per_minute.is_none() {
                    issues.push(format!("{lane}: {label} must state `state`, `batch_max` and `sources.rate_per_minute` (its own row, each sourced)"));
                }
                // The fork reads state at its pin through the multiplexer,
                // which never asks a latest-only node for it: the set needs
                // one node that serves that depth, the rest may be latest-only.
                if lane == "chain.fork" && state.is_some_and(|depth| depth != diorama_anvil::StateDepth::Latest) {
                    fork_archive = true;
                }
            }
        }
        if !fork_archive {
            issues.push("chain.fork: no node of the set serves state at a past block; the fork reads state at its pin".into());
        }
        // A node the engine and the forwarder both spend is split between them
        // (`Unit::spender_specs`): a row of 1 has no part for both.
        for spec in self.endpoint_specs(chain.fork.as_slice()) {
            let one = spec.rate_per_minute == Some(1) || spec.rate_per_second == Some(1);
            if one && self.spent_by_both(&spec) {
                issues.push(format!(
                    "chain.fork: {} has a rate row of 1, which the engine and the fork-source cannot split",
                    diorama_anvil::endpoint_label(&spec.url)
                ));
            }
        }
    }

    fn check_sections(&self, issues: &mut Vec<String>) {
        if let Some(eng) = &self.engine {
            check_engine(eng, issues);
        }
        if let Some(venue) = &self.venue {
            self.check_venue(venue, issues);
        }
        self.check_pools(issues);
        if let Some(cctp) = &self.bridge {
            check_cctp(self, cctp, issues);
        }
    }

    /// The venue: a gateway that is a chain, a clock of chains, its protocol's own parameters,
    /// its upstream, its state root, every cadence and timeout positive, and
    /// two listeners on two ports.
    fn check_venue(&self, venue: &crate::sections::VenueSection, issues: &mut Vec<String>) {
        if !self.chains.contains_key(&venue.gateway) {
            issues.push(format!("venue.gateway `{}` is not a row of [chains]", venue.gateway));
        }
        for chain in &venue.clock {
            if !self.chains.contains_key(chain) {
                issues.push(format!("venue.clock `{chain}` is not a row of [chains] (the moment is read from its engine)"));
            }
        }
        if let Err(why) = venue.protocol.check(venue, &self.unit.name) {
            issues.push(why);
        }
        check_source("venue.source", &venue.source, issues);
        require_path(&venue.state_dir, "venue.state_dir", issues);
        for (field, value) in [
            ("gateway_poll_interval_ms", venue.gateway_poll_interval_ms),
            ("terminal_orders", venue.terminal_orders as u64),
            ("tick_interval_ms", venue.tick_interval_ms),
            ("heartbeat_interval_secs", venue.heartbeat_interval_secs),
            ("rpc_timeout_secs", venue.rpc_timeout_secs),
            ("admin_timeout_secs", venue.admin_timeout_secs),
        ] {
            if value == 0 {
                issues.push(format!("venue.{field} must be > 0"));
            }
        }
        if venue.api.port == venue.control.port {
            issues.push(format!("venue.api.port {} is also venue.control's", venue.api.port));
        }
    }

    /// The pool keeper: each venue's control API an http URL, every timeout
    /// positive.
    fn check_pools(&self, issues: &mut Vec<String>) {
        let Some(pools) = &self.pools else {
            return;
        };
        require_path(&pools.scenario, "pools.scenario", issues);
        if pools.venues.is_empty() {
            issues.push("pools.venues names no venue (the reference prices are read from one)".into());
        }
        for (name, url) in &pools.venues {
            check_http_url(&format!("pools.venues.{name}"), url, issues);
        }
        for (field, value) in [
            ("rpc_timeout_secs", pools.rpc_timeout_secs),
            ("admin_timeout_secs", pools.admin_timeout_secs),
        ] {
            if value == 0 {
                issues.push(format!("pools.{field} must be > 0"));
            }
        }
    }
}

/// The composable CCTP topology: unique chain ids/domains, concrete
/// addresses, and lanes that name declared chains. Every topology states its
/// lanes, so the direction is never guessed.
fn check_cctp_chains(unit: &Unit, cctp: &CctpSection, issues: &mut Vec<String>) {
    let ids = check_cctp_chain_list(unit, cctp, issues);
    // A bridge needs two ends. A one-chain topology parses and passes a naive
    // check but cannot boot (`build_lanes` refuses it); reject it here, where
    // the operator reads the error.
    if cctp.chains.len() < 2 {
        issues.push(
            "bridge.chains must declare at least two chains (a bridge needs a source \
             and a destination)"
                .into(),
        );
    }
    if cctp.lanes.is_empty() {
        issues.push("bridge.lanes must state the directed lanes (at least one [[bridge.lanes]])".into());
    }
    check_cctp_lanes(cctp, &ids, issues);
}

/// The chain list: each a row of `[chains]`, named once, on a domain of its
/// own, with concrete contract addresses. Returns the declared names for the
/// lane check.
fn check_cctp_chain_list(unit: &Unit, cctp: &CctpSection, issues: &mut Vec<String>) -> HashSet<String> {
    let mut ids = HashSet::new();
    let mut domains = HashSet::new();
    for (index, chain) in cctp.chains.iter().enumerate() {
        let key = format!("bridge.chains[{index}]");
        if !unit.chains.contains_key(&chain.chain) {
            issues.push(format!("{key}.chain `{}` is not a row of [chains]", chain.chain));
        }
        if !ids.insert(chain.chain.clone()) {
            issues.push(format!("{key}.chain `{}` is duplicated", chain.chain));
        }
        if !domains.insert(chain.domain) {
            issues.push(format!(
                "{key}.domain {} is duplicated (a CCTP domain is unique)",
                chain.domain
            ));
        }
        for (field, address) in [
            ("usdc", chain.usdc),
            ("token_messenger", chain.token_messenger),
            ("message_transmitter", chain.message_transmitter),
        ] {
            if address == Address::ZERO {
                issues.push(format!("{key}.{field} must not be the zero address"));
            }
        }
        if chain.token_minter == Some(Address::ZERO) {
            issues.push(format!(
                "{key}.token_minter must not be the zero address when present"
            ));
        }
        check_cctp_confirmations(&key, chain, issues);
    }
    ids
}

/// A chain's attestation waits in blocks: each count at least one (the burn's
/// own block), and a Fast source states its finality count too (it returns
/// the allowance debits), Fast's under it.
fn check_cctp_confirmations(key: &str, chain: &crate::sections::CctpChain, issues: &mut Vec<String>) {
    for (field, count) in [("finality_confirmations", chain.finality_confirmations), ("fast_confirmations", chain.fast_confirmations)] {
        if count == Some(0) {
            issues.push(format!("{key}.{field} must be at least 1 (the burn's own block)"));
        }
    }
    match (chain.fast_confirmations, chain.finality_confirmations) {
        (Some(_), None) => issues.push(format!(
            "{key}.fast_confirmations needs finality_confirmations: a Fast burn's allowance debit returns at its finality"
        )),
        (Some(fast), Some(finality)) if fast > finality => issues.push(format!(
            "{key}.fast_confirmations {fast} is above finality_confirmations {finality}"
        )),
        _ => {}
    }
}

/// The directed lanes: both endpoints declared, no self-lane, no duplicate.
fn check_cctp_lanes(cctp: &CctpSection, ids: &HashSet<String>, issues: &mut Vec<String>) {
    let mut lanes = HashSet::new();
    for (index, lane) in cctp.lanes.iter().enumerate() {
        let key = format!("bridge.lanes[{index}]");
        if !ids.contains(&lane.source) {
            issues.push(format!(
                "{key}.source `{}` is not a declared chain",
                lane.source
            ));
        }
        if !ids.contains(&lane.destination) {
            issues.push(format!(
                "{key}.destination `{}` is not a declared chain",
                lane.destination
            ));
        }
        if lane.source == lane.destination {
            issues.push(format!("{key} must not burn and mint on the same chain"));
        }
        if !lanes.insert((lane.source.clone(), lane.destination.clone())) {
            issues.push(format!(
                "{key} duplicates the lane {} -> {}",
                lane.source, lane.destination
            ));
        }
        let mut thresholds = HashSet::new();
        for (fee_index, fee) in lane.fees.iter().enumerate() {
            if fee.finality_threshold == 0 {
                issues.push(format!(
                    "{key}.fees[{fee_index}].finalityThreshold must be > 0"
                ));
            }
            if !thresholds.insert(fee.finality_threshold) {
                issues.push(format!(
                    "{key}.fees[{fee_index}] duplicates finalityThreshold {}",
                    fee.finality_threshold
                ));
            }
        }
    }
}

/// The CCTP bridge's coherence: endpoints, the secret-shaped relay key (never
/// a path), the deterministic attester seed, and ordered gas thresholds.
fn check_cctp(unit: &Unit, cctp: &CctpSection, issues: &mut Vec<String>) {
    require_path(&cctp.state_dir, "bridge.state_dir", issues);
    check_cctp_chains(unit, cctp, issues);
    // After `${VAR}` expansion the value must be the 32-byte hex key; a raw
    // reference is checked once the deployment expands it.
    if !cctp.signer.relay_key.contains("${") && !looks_like_secret(&cctp.signer.relay_key) {
        issues.push(
            "bridge.relay_key must be a 32-byte hex key (or a ${VAR} reference), \
             never a path"
                .into(),
        );
    }
    if cctp.signer.attester_seed.trim().is_empty() {
        issues.push("bridge.attester_seed must not be empty".into());
    }
    if cctp.scan_chunk_blocks == 0 {
        issues.push("bridge.scan_chunk_blocks must be > 0".into());
    }
    check_cctp_timing(cctp, issues);
    if cctp.gas.balance_critical_wei >= cctp.gas.balance_low_wei {
        issues
            .push("bridge.balance_critical_wei must be below balance_low_wei".into());
    }
}

/// The bridge's receipt/retry cadence: every value positive, and the poll no
/// longer than the timeout it sits inside.
fn check_cctp_timing(cctp: &CctpSection, issues: &mut Vec<String>) {
    if cctp.poll_interval_ms == 0 {
        issues.push("bridge.poll_interval_ms must be > 0".into());
    }
    if cctp.rpc_timeout_secs == 0 {
        issues.push("bridge.rpc_timeout_secs must be > 0".into());
    }
    if cctp.boot_timeout_secs == 0 {
        issues.push("bridge.boot_timeout_secs must be > 0".into());
    }
    if cctp.receipt_timeout_secs == 0 {
        issues.push("bridge.receipt_timeout_secs must be > 0".into());
    }
    if cctp.receipt_poll_ms == 0 {
        issues.push("bridge.receipt_poll_ms must be > 0".into());
    }
    if cctp.receipt_poll_ms > cctp.receipt_timeout_secs.saturating_mul(1_000) {
        issues.push(
            "bridge.receipt_poll_ms must not exceed receipt_timeout_secs".into(),
        );
    }
    if cctp.max_send_attempts == 0 {
        issues.push("bridge.max_send_attempts must be > 0".into());
    }
    if cctp.status_log_interval_ms == 0 {
        issues.push("bridge.status_log_interval_ms must be > 0".into());
    }
}

/// One chain section's wire id against the mirror rule.
fn check_evm_chain_id(key: &str, evm_chain_id: u64, real: u64, issues: &mut Vec<String>) {
    let want = mirror_chain_id(real);
    if evm_chain_id != want {
        issues.push(format!(
            "{key}.evm_chain_id {evm_chain_id} breaks the mirror rule: a mirror of chain {real} \
             answers {want} (900_000_000 + {real}), never the real id"
        ));
    }
}


fn require_path(path: &std::path::Path, field: &str, issues: &mut Vec<String>) {
    if path.as_os_str().is_empty() {
        issues.push(format!("{field} must not be empty"));
    }
}

fn check_http_url(key: &str, value: &str, issues: &mut Vec<String>) {
    check_url(key, value, [HTTP_SCHEME, HTTPS_SCHEME], "http(s)", issues);
}

/// The Kubernetes Service an in-cluster URL names: its host's first label
/// (`anvil-t` in `http://anvil-t:8545` and in
/// `http://anvil-t.diorama-mainnet.svc.cluster.local:8545`). Pure.
fn service_of(url: &str) -> Option<&str> {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let host = rest.split(['/', ':', '?']).next()?;
    host.split('.').next().filter(|label| !label.is_empty())
}

/// A list check: every entry is a concrete HTTP URL (or an unresolved
/// `${VAR}`, which `require_resolved` reports at the owning service).
fn check_http_urls(key: &str, values: &Endpoints, issues: &mut Vec<String>) {
    for (index, value) in values.iter().enumerate() {
        check_url(
            &format!("{key}[{index}]"),
            value,
            [HTTP_SCHEME, HTTPS_SCHEME],
            "http(s)",
            issues,
        );
    }
}

/// A venue's upstream, checked the same way for every venue: its URLs, a
/// cadence and a timeout that are not zero, at least one market followed.
fn check_source(key: &str, source: &VenueSource, issues: &mut Vec<String>) {
    if source.markets.is_empty() {
        issues.push(format!("{key}.markets must name at least one market"));
    }
    check_http_urls(&format!("{key}.rest"), &source.rest, issues);
    check_ws_urls(&format!("{key}.ws"), &source.ws, issues);
    if source.poll_interval_ms == 0 {
        issues.push(format!("{key}.poll_interval_ms must be > 0"));
    }
    if source.timeout_secs == 0 {
        issues.push(format!("{key}.timeout_secs must be > 0"));
    }
}

fn check_ws_urls(key: &str, values: &WsEndpoints, issues: &mut Vec<String>) {
    for (index, value) in values.iter().enumerate() {
        check_url(
            &format!("{key}[{index}]"),
            value,
            [crate::endpoints::WS_SCHEME, crate::endpoints::WSS_SCHEME],
            "ws(s)",
            issues,
        );
    }
}

/// One URL check: the value carries one of `schemes` and a host — or it is a
/// deploy-time `${VAR}` reference, validated after expansion (`inspect`
/// reports the unresolved names separately).
fn check_url(key: &str, value: &str, schemes: [&str; 2], what: &str, issues: &mut Vec<String>) {
    if value.contains("${") {
        return;
    }
    if value.contains(',') {
        issues.push(format!(
            "{key} is a comma-separated list; a single {what} URL is required here"
        ));
        return;
    }
    let host = schemes.iter().find_map(|s| value.strip_prefix(s));
    let ok = matches!(host, Some(h) if !h.is_empty() && !h.starts_with('/') && !h.contains(char::is_whitespace));
    if !ok {
        // The entry is named by its key and its label, never its text: a
        // malformed URL is as likely to hold a key as a valid one.
        issues.push(format!(
            "{key} ({}) is not a {what} URL with a host",
            diorama_anvil::endpoint_label(value)
        ));
    }
}

/// A 64+ character hex blob is secret material, not a path.
fn looks_like_secret(value: &str) -> bool {
    let hex = value.trim().strip_prefix("0x").unwrap_or(value.trim());
    hex.len() >= 64 && hex.chars().all(|c| c.is_ascii_hexdigit())
}

/// The anvil shape: the profile's target endpoint, a parseable http URL. One
/// field for both profiles (the endpoint is a deployment fact).
fn check_engine_anvil(anvil: &EngineAnvil, issues: &mut Vec<String>) {
    match &anvil.target_url {
        Some(url) => check_http_url("engine.anvil.target_url", url, issues),
        None => issues.push("the engine requires [engine.anvil].target_url".into()),
    }
}

/// The engine's declared bounds: a zero boot budget or rotation threshold
/// would disable the wait or grow the log without limit.
fn check_engine_bounds(eng: &EngineSection, issues: &mut Vec<String>) {
    if eng.boot_timeout_secs == 0 {
        issues.push("engine.boot_timeout_secs must be > 0".into());
    }
    if eng.drift_rotate_bytes == 0 {
        issues.push("engine.drift_rotate_bytes must be > 0".into());
    }
    if eng.scripted_feed_heartbeat_secs == 0 {
        issues.push("engine.scripted_feed_heartbeat_secs must be > 0".into());
    }
    check_oracle_words(eng, issues);
    let fork = &eng.fork_source;
    if fork.point_read_timeouts_ms.is_empty() || fork.other_timeouts_ms.is_empty() {
        issues.push("engine.fork_source: each timeout list needs at least one attempt".into());
    }
    // anvil gives up on a fork request after its own --timeout (20 s in the
    // manifests): the forwarder must have answered before that.
    for (name, list) in [
        ("point_read_timeouts_ms", &fork.point_read_timeouts_ms),
        ("other_timeouts_ms", &fork.other_timeouts_ms),
    ] {
        if list.contains(&0) || list.iter().sum::<u64>() > 18_000 {
            issues.push(format!(
                "engine.fork_source.{name}: every attempt needs a budget and the attempts must sum to at most 18000 ms (anvil stops waiting at 20 s)"
            ));
        }
    }
    if !(1..=99).contains(&fork.rate_share_percent) {
        issues.push("engine.fork_source.rate_share_percent must be 1-99: the engine and the forwarder each need a part of a shared node's rows".into());
    }
}

/// The named oracle words: unique names, and every word is one the follow
/// mirrors (a fixed closure of its adapter). A word the follow does not write
/// would be listed as following its source while nothing wrote it.
fn check_oracle_words(eng: &EngineSection, issues: &mut Vec<String>) {
    let mut names = HashSet::new();
    for (i, word) in eng.oracle_words.iter().enumerate() {
        if word.name.is_empty() || !names.insert(word.name.as_str()) {
            issues.push(format!(
                "engine.oracle_words[{i}].name `{}` must be non-empty and unique",
                word.name
            ));
        }
        let mirrored = eng
            .closures
            .fixed
            .iter()
            .any(|fixed| fixed.contract == word.adapter && fixed.slots.contains(&word.slot));
        if !mirrored {
            issues.push(format!(
                "engine.oracle_words[{i}] `{}`: its slot is not in a [[engine.closures.fixed]] of adapter {}, so the follow would never write it",
                word.name, word.adapter
            ));
        }
        let id = &word.data_feed_id;
        if id.is_empty() || id.len() > 32 || !id.is_ascii() {
            issues.push(format!(
                "engine.oracle_words[{i}] `{}`: data_feed_id `{id}` must be 1 to 32 ASCII bytes (the adapter's ValueUpdate names it)",
                word.name
            ));
        }
    }
}

/// The engine's section: the anvil shape, the state dirs, and the feed
/// bridge.
/// `[engine.loops]`: every cadence, size and bound is positive.
fn check_engine_loops(loops: &crate::sections::LoopsSection, issues: &mut Vec<String>) {
    for (name, value) in [
        ("poll_interval_ms", loops.poll_interval_ms),
        ("chunk_size", loops.chunk_size as u64),
        ("ready_max_age_secs", loops.ready_max_age_secs),
        ("status_log_interval_ms", loops.status_log_interval_ms),
    ] {
        if value == 0 {
            issues.push(format!("engine.loops.{name} must be > 0"));
        }
    }
}

fn check_engine(eng: &EngineSection, issues: &mut Vec<String>) {
    check_engine_anvil(&eng.anvil, issues);
    check_engine_bounds(eng, issues);
    check_engine_loops(&eng.loops, issues);
    require_path(&eng.state_dir, "engine.state_dir", issues);
    require_path(&eng.journal.dir, "engine.journal.dir", issues);
    check_feed_bridge(&eng.feed_bridge, issues);
    check_feed_ownership(&eng.feed_bridge, &eng.fixture_addresses, issues);
}

/// A bridged feed's target is the aggregator behind its source proxy, owned
/// whole (`fixture_addresses`: the source's writes never land in it), and its
/// proxy is the source's, never owned: the proxy follows the source and reads
/// the target, as in production.
fn check_feed_ownership(
    fb: &FeedBridgeSection,
    fixtures: &[Address],
    issues: &mut Vec<String>,
) {
    for (i, feed) in fb.feeds.iter().enumerate() {
        if feed.source == feed.target {
            issues.push(format!(
                "engine.feed_bridge.feeds[{i}] (`{}`): the target is the aggregator behind the \
                 source proxy, not the proxy itself",
                feed.name
            ));
        }
        if !fixtures.contains(&feed.target) {
            issues.push(format!(
                "engine.feed_bridge.feeds[{i}] (`{}`): the target must be in \
                 engine.fixture_addresses",
                feed.name
            ));
        }
        if fixtures.contains(&feed.source) {
            issues.push(format!(
                "engine.feed_bridge.feeds[{i}] (`{}`): the source proxy must not be in \
                 engine.fixture_addresses (it follows the source)",
                feed.name
            ));
        }
    }
}

/// The feed bridge: a cadence, and unique feed names (an empty list is a
/// chain whose feeds are not bridged).
fn check_feed_bridge(fb: &FeedBridgeSection, issues: &mut Vec<String>) {
    if fb.poll_interval_ms == 0 {
        issues.push("engine.feed_bridge.poll_interval_ms must be > 0".into());
    }
    let mut names = HashSet::new();
    for (i, feed) in fb.feeds.iter().enumerate() {
        if feed.name.is_empty() {
            issues.push(format!(
                "engine.feed_bridge.feeds[{i}].name must not be empty"
            ));
        }
        if !names.insert(feed.name.clone()) {
            issues.push(format!(
                "engine.feed_bridge.feeds[{i}].name `{}` is duplicated",
                feed.name
            ));
        }
    }
}

