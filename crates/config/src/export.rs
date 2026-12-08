//! What a unit renders for others: the client-facing endpoint block
//! (`export-env --section client`), the anvil pod's start values
//! (`--section anvil`). Every name and URL is derived from the unit's rows —
//! a chain's keys from its real id, a venue's from its row's name — never
//! spelled per kind.
use crate::unit::{mismatch, required, Kind, Unit};
use crate::ConfigError;

impl Unit {
    /// Shell-ready `KEY=VALUE` lines for one section.
    pub fn export_env(&self, section: &str) -> Result<Vec<String>, ConfigError> {
        match section {
            "anvil" => self.anvil_env(),
            "client" => self.client_env(),
            other => Err(ConfigError::Invalid {
                issues: vec![format!("unknown section `{other}` (known: anvil, client)")],
            }),
        }
    }

    /// The anvil pod's start values: the id it answers on the wire, the
    /// offset it forks behind the source head, and the explicit pin when the
    /// host sets one. A chain unit's only.
    pub fn anvil_env(&self) -> Result<Vec<String>, ConfigError> {
        let chain = required(self.chain.as_ref(), "export-env anvil requires a chain unit")?;
        let evm_chain_id = required(self.evm_chain_id(), "export-env anvil requires a chain unit")?;
        let mut vars = vec![
            format!("EVM_CHAIN_ID={evm_chain_id}"),
            format!("FORK_OFFSET={}", chain.fork_offset),
            format!("MEMORY_STOP_AT_PERCENT={}", chain.memory_watch.stop_at_percent),
            format!("MEMORY_CHECK_SECS={}", chain.memory_watch.check_secs),
        ];
        if let Some(pin) = chain.fork_pin {
            vars.push(format!("FORK_PIN={pin}"));
        }
        Ok(vars)
    }

    /// The client-facing endpoint block: a chain's `CHAIN_<id>_*` keys, a
    /// venue's API and control API by its unit's name, the pool keeper's
    /// control API, the bridge's Iris base; then the unit's own `[client.env]`. In-cluster
    /// URLs, qualified with the unit's namespace for a consumer in another.
    fn client_env(&self) -> Result<Vec<String>, ConfigError> {
        let mut vars = match self.unit.kind {
            Kind::Chain => self.client_env_chain()?,
            Kind::Venue => self.client_env_venue()?,
            Kind::Pools => self.client_env_pools()?,
            Kind::Bridge => self.client_env_bridge()?,
        };
        for (key, value) in &self.client.env {
            validate_client_env(key, value, &vars)?;
            vars.push(format!("{key}={value}"));
        }
        Ok(vars)
    }

    /// A chain unit's block: its real id, its wire id, its fork's RPC and WS
    /// URLs and its engine's admin API, under `CHAIN_<id>_*`.
    fn client_env_chain(&self) -> Result<Vec<String>, ConfigError> {
        let row = self.chain_row(&self.unit.name)?;
        let id = row.id;
        Ok(vec![
            format!("CHAIN_{id}_CHAIN_ID={id}"),
            format!("CHAIN_{id}_EVM_CHAIN_ID={}", row.evm_chain_id),
            format!("CHAIN_{id}_RPC_URL={}", row.rpc),
            format!("CHAIN_{id}_WS_URL={}", ws_of(&row.rpc)),
            format!("CHAIN_{id}_ADMIN_URL={}", row.admin),
        ])
    }

    /// A venue unit's block: its API and its control API, each on the
    /// Service named after the unit (`VENUE_<NAME>_API_URL`,
    /// `VENUE_<NAME>_CONTROL_URL`).
    fn client_env_venue(&self) -> Result<Vec<String>, ConfigError> {
        let venue = required(self.venue.as_ref(), "export-env client requires [venue]")?;
        let (name, namespace) = (&self.unit.name, &self.unit.namespace);
        let key = name.to_uppercase().replace('-', "_");
        Ok(vec![
            format!(
                "VENUE_{key}_API_URL={}",
                cluster_url(&format!("http://{name}:{}", venue.api.port), namespace)
            ),
            format!(
                "VENUE_{key}_CONTROL_URL={}",
                cluster_url(&format!("http://{name}:{}", venue.control.port), namespace)
            ),
        ])
    }

    /// The pool keeper's block: its control API (the pool routes).
    fn client_env_pools(&self) -> Result<Vec<String>, ConfigError> {
        let pools = required(self.pools.as_ref(), "export-env client requires [pools]")?;
        Ok(vec![format!(
            "POOLS_CONTROL_URL={}",
            cluster_url(&format!("http://pool-keeper:{}", pools.control.port), &self.unit.namespace)
        )])
    }

    /// The bridge's block: the Iris base the consumer relay points at (the
    /// relay appends `/v2/messages/...` itself) and its health route.
    fn client_env_bridge(&self) -> Result<Vec<String>, ConfigError> {
        let cctp = self
            .bridge
            .as_ref()
            .ok_or_else(|| mismatch("export-env client requires [bridge]"))?;
        let namespace = &self.unit.namespace;
        Ok(vec![
            format!(
                "IRIS_API_URL={}",
                cluster_url(&format!("http://cctp-bridge:{}", cctp.iris.iris.port), namespace)
            ),
            format!(
                "CCTP_BRIDGE_HEALTH_URL={}",
                cluster_url(&format!("http://cctp-bridge:{}/health", cctp.control.port), namespace)
            ),
        ])
    }
}

/// Validate one extra client env pair: an uppercase shell name, one concrete
/// line, and no collision with the generated block.
fn validate_client_env(key: &str, value: &str, generated: &[String]) -> Result<(), ConfigError> {
    let valid_key = !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && key
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_uppercase() || c == '_');
    if !valid_key {
        return Err(ConfigError::Invalid {
            issues: vec![format!(
                "client.env key `{key}` must be an uppercase shell name"
            )],
        });
    }
    if value.contains("${") {
        return Err(ConfigError::Invalid {
            issues: vec![format!(
                "client.env `{key}` is not resolved (deployment wiring)"
            )],
        });
    }
    if value.contains('\n') || value.contains('\r') {
        return Err(ConfigError::Invalid {
            issues: vec![format!("client.env `{key}` must be one line")],
        });
    }
    if generated
        .iter()
        .any(|line| line.starts_with(&format!("{key}=")))
    {
        return Err(ConfigError::Invalid {
            issues: vec![format!(
                "client.env `{key}` duplicates a generated export key"
            )],
        });
    }
    Ok(())
}

/// Qualify a short Kubernetes service DNS name with the instance's namespace:
/// `http://engine:8080` becomes
/// `http://engine.diorama-venue.svc.cluster.local:8080` for a consumer in
/// another namespace. A host that already carries a dot (a FQDN, an IP, a
/// public endpoint) is left alone, so the export never rewrites a real URL.
fn cluster_url(url: &str, namespace: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let host_end = rest.find(['/', ':', '?', '#']).unwrap_or(rest.len());
    let host = &rest[..host_end];
    if host.is_empty() || host.contains('.') || host.parse::<std::net::IpAddr>().is_ok() {
        return url.to_string();
    }
    format!(
        "{scheme}://{host}.{namespace}.svc.cluster.local{}",
        &rest[host_end..]
    )
}

/// The websocket form of an http URL — anvil serves WS on its HTTP port.
fn ws_of(url: &str) -> String {
    match url.strip_prefix("http") {
        Some(rest) => format!("ws{rest}"),
        None => url.to_string(),
    }
}

