//! One unit's configuration: its identity and kind, the shared chains table,
//! and its kind's sections. A unit is one deployable thing (a chain, the
//! venue, the pool keeper, a bridge); every unit of a kind has the same shape
//! and differs from the others in values only.
use alloy_primitives::{Address, U256};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};

use crate::endpoints::{EndpointGroup, Endpoints};
use crate::sections::{CctpSection, EngineSection, PoolsSection, VenueSection};
use crate::ConfigError;

/// One unit, merged from its three layers (`config/defaults.toml`, its
/// `unit.toml`, this host's `host.toml`).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Unit {
    pub unit: UnitMeta,
    /// Every chain any unit may reach, by name (the defaults' table).
    pub chains: BTreeMap<String, ChainRow>,
    /// The unit's named endpoint groups: the single home of every URL list. A
    /// field writes `@name`; the loader expands it before validation.
    #[serde(default)]
    pub endpoints: BTreeMap<String, EndpointGroup>,
    /// The shared endpoint-pool policy (rounds, cooldown, attempt budget).
    /// Every lane — JSON-RPC, REST, WS, beacon — reads this one table.
    #[serde(default)]
    pub endpoint_defaults: diorama_anvil::PoolPolicy,
    /// Extra client-facing environment values. The exporter renders these
    /// after the generated endpoint block; a duplicate key is a config error.
    #[serde(default)]
    pub client: ClientSection,
    /// Kind "chain": the watched addresses (the follow's scope).
    #[serde(default)]
    pub watchlist: Vec<WatchEntry>,
    /// Kind "chain": how the fork follows its source.
    pub chain: Option<ChainSection>,
    /// Kind "chain": the fork follower.
    pub engine: Option<EngineSection>,
    /// Kind "venue": the venue the unit runs.
    pub venue: Option<VenueSection>,
    /// Kind "pools": the pool keeper.
    pub pools: Option<PoolsSection>,
    /// Kind "bridge": attest and relay.
    pub bridge: Option<CctpSection>,
}

/// `[unit]`: what the unit is called, what kind of thing it is, and the
/// namespace it runs in.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct UnitMeta {
    /// The unit's name; a chain unit's is its row in `[chains]`.
    pub name: String,
    pub kind: Kind,
    pub namespace: String,
    /// Whether the unit serves its operator controls: the routes that write a
    /// book, a funding rate, a stall, an account or a clock (a venue sim's
    /// scenario and fixture routes, a chain engine's time). Off unless a unit
    /// says so (the owner's order, 2026-12-11); a test stack or a proof turns
    /// them on. Reads, funding deals and the services' own writers stay. A
    /// price move (a venue's price, crash or rally, an engine's feed override
    /// or pause, the keeper's priced step or hold) is not among them: it is
    /// served everywhere and taken only inside a recorded test run naming it
    /// (`diorama_devnet::runs`, the owner's decision of 2026-12-13).
    #[serde(default)]
    pub controls: bool,
}

/// The kinds of unit. Each kind has one section shape; its units differ in
/// values.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// A chain's fork, its follower and the fork's source forwarder.
    Chain,
    /// One order-book venue over the shared market core (one pod).
    Venue,
    /// Pools kept at the venues' reference prices.
    Pools,
    /// Attest and relay between chains.
    Bridge,
}

impl Kind {
    /// The kind's own top-level sections (the defaults' others are dropped
    /// for a unit of this kind).
    pub(crate) fn sections(self) -> &'static [&'static str] {
        match self {
            Kind::Chain => &["chain", "engine", "watchlist"],
            Kind::Venue => &["venue"],
            Kind::Pools => &["pools"],
            Kind::Bridge => &["bridge"],
        }
    }

    /// Every kind's sections, for the pruning.
    pub(crate) fn all_sections() -> BTreeSet<&'static str> {
        [Kind::Chain, Kind::Venue, Kind::Pools, Kind::Bridge]
            .iter()
            .flat_map(|kind| kind.sections().iter().copied())
            .collect()
    }
}

/// `[chains.<name>]`: one chain any unit may reach.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ChainRow {
    /// The real chain's id: the protocol's name for the chain everywhere but
    /// on the wire.
    pub id: u64,
    /// The id the mirror answers on the wire (`eth_chainId`, EIP-155, EIP-712
    /// domains): 900_000_000 + `id`, so nothing signed on the mirror is valid
    /// on the chain it mirrors. The anvil pod reads it (`anvil-env`) and
    /// refuses to start without it.
    pub evm_chain_id: u64,
    /// The chain unit's fork, in-cluster: its `endpoint-guard`, the fork as
    /// the real chain's endpoint serves it. The endpoint a consumer is given
    /// (`make endpoints` exports it as `CHAIN_<id>_RPC_URL`); no diorama
    /// service drives the chain through it.
    pub rpc: String,
    /// The chain unit's anvil itself, in-cluster (its `anvil-<label>-node`
    /// Service): the node diorama's own services drive, cheatcodes included
    /// (the engine, the bridge, the pool keeper, the venues' gateways, the
    /// guard's upstream). Never handed to a consumer, and never the Service
    /// of `rpc` (config-checked).
    pub node: String,
    /// The chain unit's engine admin API, in-cluster.
    pub admin: String,
    /// The real endpoint's widest `eth_getLogs`, as `to - from` (reth's
    /// `max_blocks_per_filter`): the chain's `endpoint-guard` refuses a
    /// wider range as that endpoint does, and every client of the row that
    /// reads log ranges (the CCTP watcher, a venue's gateway) splits its
    /// scans under it.
    pub max_block_range: u64,
}

/// `[chain]`: how a chain unit's fork follows its source.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ChainSection {
    /// The source's read endpoints, in preference order (`@name` of the
    /// host's group): the engine fans out over them.
    pub source: Endpoints,
    /// The fork's sources, in preference order: the `fork-source` forwarder
    /// fails over between them. Every one must serve **pinned** state.
    pub fork: Endpoints,
    /// The head the follow reads.
    pub follow: FollowHead,
    /// Blocks the follow stays behind its head.
    pub follow_margin_blocks: u64,
    /// The source's block time, when it has a fixed one (a published figure,
    /// cited at the unit): a follow at its head sleeps until the next block
    /// is due instead of polling the head at the loop's cadence. Unset: the
    /// loop's cadence (`[engine.loops] poll_interval_ms`).
    #[serde(default)]
    pub block_time_ms: Option<u64>,
    /// Blocks between the source head and the fork base when no pin is set.
    pub fork_offset: u64,
    /// The explicit fork base (the host's, written by `make epoch`). `None`
    /// resolves a fresh pin at every start; a configured pin preserves the
    /// epoch across restarts.
    #[serde(default)]
    pub fork_pin: Option<u64>,
    /// When the anvil stops itself cleanly before its pod's memory limit.
    pub memory_watch: MemoryWatch,
    /// The `endpoint-guard` in front of the anvil, in its pod.
    pub endpoint_guard: crate::sections::EndpointGuardSection,
}

/// `[chain.memory_watch]`: the anvil container's watcher. Above
/// `stop_at_percent` of the container's memory limit (its anonymous memory,
/// read every `check_secs`), it stops anvil with SIGTERM: anvil dumps its
/// state and exits, and the container restarts in the same pod from that
/// dump - no OOM kill, so no rewind to an older dump, and no second pod on the
/// volume.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MemoryWatch {
    pub stop_at_percent: u8,
    pub check_secs: u64,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum FollowHead {
    /// Justified checkpoint block: ~1 epoch behind head, reorg-immune in practice.
    #[default]
    Safe,
    Latest,
    Finalized,
}

impl FollowHead {
    pub fn tag(self) -> &'static str {
        match self {
            FollowHead::Safe => "safe",
            FollowHead::Latest => "latest",
            FollowHead::Finalized => "finalized",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WatchEntry {
    pub address: Address,
    #[serde(default)]
    pub note: Option<String>,
    /// Once the devnet writes any of this contract's storage, the follow
    /// leaves the whole contract to it, until a hand-back returns it. For a
    /// contract whose slots are only consistent together (an AMM pool's
    /// price, active liquidity and ticks): followed slot by slot after a
    /// local swap, a pool keeps its own price and liquidity while the
    /// source's mints and burns rewrite its ticks, and the next swap that
    /// crosses one underflows (Uniswap v3's `LS`).
    #[serde(default)]
    pub own_whole: bool,
    /// Which holders' entries of the contract's account mappings are followed.
    /// `all` (the default): every changed slot of the contract, the whole
    /// account. `watched`: only the contract's plain words (a slot below
    /// 2^64, the proxy's implementation and admin slots) and, for each mapping
    /// `[engine.ownership].accounts` declares on it, the entries of the mirror's
    /// modelled holders ([`Unit::modelled_holders`]: the watch-list and the
    /// fixtures). Every other holder keeps the fork's value
    /// from the epoch's pin, unless the mirror itself writes it.
    /// Decided for a token with an open-ended holder set (USDC, USDT): each
    /// mainnet transfer's balance slots otherwise join the fork's local state
    /// for good, and anvil keeps a full copy of that state per kept block.
    /// Rejected: whole accounts (unbounded memory, times the kept blocks).
    /// Wrong if a reader on the mirror needs the live mainnet balance of a
    /// holder the mirror does not model; that holder is then watched.
    #[serde(default)]
    pub holders: Holders,
}

/// [`WatchEntry::holders`].
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Holders {
    #[default]
    All,
    Watched,
}

/// The key of `holder`'s entry in the mapping at `slot` (Solidity's
/// `keccak(holder . slot)`).
#[must_use]
pub fn mapping_key(holder: Address, slot: U256) -> U256 {
    let mut word = [0u8; 64];
    word[12..32].copy_from_slice(holder.as_slice());
    word[32..].copy_from_slice(&slot.to_be_bytes::<32>());
    U256::from_be_bytes(alloy_primitives::keccak256(word).0)
}

/// The key of `owner`'s entry for `spender` in the nested mapping at `slot`
/// (`keccak(spender . keccak(owner . slot))`).
#[must_use]
pub fn nested_key(owner: Address, spender: Address, slot: U256) -> U256 {
    mapping_key(spender, mapping_key(owner, slot))
}

/// The client-facing export's extra values: a unit can add the env pairs its
/// consumer needs without teaching the loader a new key.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct ClientSection {
    /// `KEY = "VALUE"` pairs rendered by `export-env --section client`.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// A chain unit's own sections, moved out for the run path.
#[derive(Debug, Clone)]
pub struct OwnChain {
    /// The chain's row in `[chains]`.
    pub row: ChainRow,
    pub chain: ChainSection,
    pub engine: EngineSection,
    /// The keyed contracts and the keys each follows besides its plain words
    /// (`Unit::watch_keyed`), derived as the engine section is moved out.
    /// Decided: the moved value carries what is derived from it, so no reader
    /// of the unit after the move can find the engine section gone and get
    /// an empty set (with it, a keyed token follows its plain words alone and
    /// a modelled holder's balance keeps the pin's value). Rejected: deriving
    /// it before the move at each call site (the next caller re-orders it
    /// silently). Wrong if a run path needs the keys under an engine section
    /// other than the one moved here.
    pub keyed: Vec<(Address, BTreeSet<U256>)>,
}

/// reth's state window: a pin deeper than this cannot be replayed (measured:
/// the BAL/state serve window is 10,064 blocks). Public because the applier's
/// rebased-cursor gap bound is the same measured window, not a second copy.
pub const RETH_STATE_WINDOW_BLOCKS: u64 = 10_064;

/// The two processes of a chain unit that read the same upstream nodes, each
/// pacing its own pool ([`Unit::spender_specs`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spender {
    /// The engine's source pool (the follow, the verifier, the probes).
    Engine,
    /// The `fork-source` forwarder (anvil's fork reads).
    ForkSource,
}

/// One spender's part of a rate row of `rate`. The fork-source takes `percent`
/// of it, rounded down, kept in `1..=rate-1`; the engine takes the rest. The
/// parts sum to exactly `rate`, and a per-second part becomes a slot gap
/// rounded up (`diorama_anvil`), so paced together they never exceed the row.
/// A row of 1 cannot be split: `check` refuses it on a node both spend.
#[must_use]
pub fn rate_part(rate: u32, percent: u32, spender: Spender) -> u32 {
    let fork = u32::try_from(u64::from(rate) * u64::from(percent) / 100).unwrap_or(rate);
    let fork = fork.clamp(1, rate.saturating_sub(1).max(1));
    match spender {
        Spender::ForkSource => fork,
        Spender::Engine => rate.saturating_sub(fork).max(1),
    }
}

impl Unit {
    /// The addresses watched whole, as the engine's COW scope. An entry
    /// with `holders = "watched"` is in [`OwnChain::keyed`] instead.
    pub fn watch_set(&self) -> HashSet<Address> {
        self.watchlist.iter().filter(|w| w.holders == Holders::All).map(|w| w.address).collect()
    }

    /// The holders the mirror models, one source: every watch-list address
    /// and every fixture address of `engine`. Their entries of a
    /// `holders = "watched"` contract's mappings are the ones followed. A
    /// lender's pool is not added on its own: a pool the mirror follows is on
    /// the watch-list. The engine section is an argument, never read from
    /// the unit: the run path moves it out (`take_chain`).
    pub fn modelled_holders(&self, engine: &EngineSection) -> BTreeSet<Address> {
        let mut holders: BTreeSet<Address> = self.watchlist.iter().map(|w| w.address).collect();
        holders.extend(engine.fixture_addresses.iter().copied());
        holders
    }

    /// Each `holders = "watched"` entry with the keys it follows besides its
    /// plain words: every modelled holder's entry of each mapping
    /// `[engine.ownership].accounts` declares on it (a nested one: every
    /// pair of modelled holders). Reached through [`OwnChain::keyed`].
    fn watch_keyed(&self, engine: &EngineSection) -> Vec<(Address, BTreeSet<U256>)> {
        let holders = self.modelled_holders(engine);
        let mappings: Vec<&crate::sections::AccountMappingSpec> = engine.ownership.accounts.iter().collect();
        self.watchlist
            .iter()
            .filter(|w| w.holders == Holders::Watched)
            .map(|w| {
                let mut keys = BTreeSet::new();
                for mapping in mappings.iter().filter(|m| m.contract == w.address) {
                    for owner in &holders {
                        if mapping.nested {
                            keys.extend(holders.iter().map(|spender| nested_key(*owner, *spender, mapping.slot)));
                        } else {
                            keys.insert(mapping_key(*owner, mapping.slot));
                        }
                    }
                }
                (w.address, keys)
            })
            .collect()
    }

    /// The watched contracts the devnet owns whole once it writes them
    /// ([`WatchEntry::own_whole`]).
    pub fn owned_whole_on_write(&self) -> BTreeSet<Address> {
        self.watchlist
            .iter()
            .filter(|w| w.own_whole)
            .map(|w| w.address)
            .collect()
    }

    /// The pool policy every lane shares.
    pub fn endpoint_policy(&self) -> diorama_anvil::PoolPolicy {
        self.endpoint_defaults
    }

    /// A chain any unit may reach, by its row's name.
    pub fn chain_row(&self, name: &str) -> Result<&ChainRow, ConfigError> {
        self.chains
            .get(name)
            .ok_or_else(|| mismatch(&format!("no chain `{name}` in [chains]")))
    }

    /// A chain by its real id (`1`, `999`): its name and row.
    pub fn chain_by_id(&self, id: u64) -> Option<(&str, &ChainRow)> {
        self.chains
            .iter()
            .find(|(_, row)| row.id == id)
            .map(|(name, row)| (name.as_str(), row))
    }

    /// The id a chain unit's fork answers on the wire. `None` for every other
    /// kind.
    pub fn evm_chain_id(&self) -> Option<u64> {
        (self.unit.kind == Kind::Chain)
            .then(|| self.chains.get(&self.unit.name).map(|row| row.evm_chain_id))
            .flatten()
    }

    /// The fork sources the chain unit's anvil reads through its `fork-source`
    /// forwarder, in preference order. Empty for every other kind.
    pub fn fork_upstreams(&self) -> Vec<String> {
        self.chain
            .as_ref()
            .map(|chain| chain.fork.as_slice().to_vec())
            .unwrap_or_default()
    }

    /// The state every fork read asks: at the fork's pin, or, before one is
    /// set, at a block named by its hash.
    pub fn fork_read(&self) -> diorama_anvil::StateRead {
        self.chain
            .as_ref()
            .and_then(|chain| chain.fork_pin)
            .map_or(diorama_anvil::StateRead::ByHash, diorama_anvil::StateRead::At)
    }

    /// [`Self::endpoint_specs`] for one of a chain unit's two upstream spenders.
    /// A node both spend (a fork node serving the fork's read, which the
    /// engine's source set names too) carries the spender's part of its rate
    /// rows (`[engine.fork_source] rate_share_percent`, [`rate_part`]). The two
    /// parts sum to at most the row, so the two pools together never exceed
    /// the provider's per-IP limit. Every other node keeps its rows whole.
    pub fn spender_specs(&self, urls: &[String], spender: Spender) -> Vec<diorama_anvil::EndpointSpec> {
        let Some(percent) = self.engine.as_ref().map(|engine| engine.fork_source.rate_share_percent) else {
            return self.endpoint_specs(urls);
        };
        self.endpoint_specs(urls)
            .into_iter()
            .map(|mut spec| {
                if self.spent_by_both(&spec) {
                    spec.rate_per_minute = spec.rate_per_minute.map(|rate| rate_part(rate, percent, spender));
                    spec.rate_per_second = spec.rate_per_second.map(|rate| rate_part(rate, percent, spender));
                }
                spec
            })
            .collect()
    }

    /// Whether the engine and the fork-source both spend this node: a chain
    /// unit with an engine names it in its source set and in its fork set,
    /// and the node serves the fork's read, so the forwarder can admit it.
    pub(crate) fn spent_by_both(&self, spec: &diorama_anvil::EndpointSpec) -> bool {
        let (Some(_), Some(chain)) = (&self.engine, &self.chain) else {
            return false;
        };
        let named = |set: &Endpoints| set.as_slice().iter().any(|url| url.trim_end_matches('/') == spec.url.trim_end_matches('/'));
        named(&chain.fork) && named(&chain.source) && spec.state.serves(self.fork_read())
    }

    /// A chain unit's sections, moved out for the run path.
    pub fn take_chain(&mut self) -> Result<OwnChain, ConfigError> {
        let row = self.chain_row(&self.unit.name)?.clone();
        let chain = required(self.chain.take(), "a chain unit requires [chain]")?;
        let engine = required(self.engine.take(), "a chain unit requires [engine]")?;
        let keyed = self.watch_keyed(&engine);
        Ok(OwnChain { row, chain, engine, keyed })
    }

    /// A chain unit's pre-context reads: its source and its fork's URL.
    pub fn chain_urls(&self) -> Result<(Endpoints, String), ConfigError> {
        let chain = required(self.chain.as_ref(), "a chain unit requires [chain]")?;
        let engine = required(self.engine.as_ref(), "a chain unit requires [engine]")?;
        let target = required(
            engine.anvil.target_url.clone(),
            "a chain unit requires [engine.anvil].target_url",
        )?;
        Ok((chain.source.clone(), target))
    }

    /// A venue unit's section, moved out for the run path.
    pub fn take_venue(&mut self) -> Result<VenueSection, ConfigError> {
        required(self.venue.take(), "a venue unit requires [venue]")
    }

    /// The pool keeper's section, moved out for the run path.
    pub fn take_pools(&mut self) -> Result<PoolsSection, ConfigError> {
        required(self.pools.take(), "a pools unit requires [pools]")
    }

    /// The bridge unit's section, moved out for the run path.
    pub fn take_bridge(&mut self) -> Result<CctpSection, ConfigError> {
        required(self.bridge.take(), "a bridge unit requires [bridge]")
    }

    /// The unit as a TOML value (the shape the loader produced).
    pub fn to_value(&self) -> Result<toml::Value, ConfigError> {
        toml::Value::try_from(self).map_err(|e| ConfigError::Invalid {
            issues: vec![format!("serializing the unit: {e}")],
        })
    }

    /// One value by dotted path (`chain.fork_offset`), for scripts.
    pub fn get(&self, path: &str) -> Result<toml::Value, ConfigError> {
        let value = self.to_value()?;
        let mut cursor = &value;
        for segment in path.split('.') {
            cursor = cursor.get(segment).ok_or_else(|| ConfigError::Invalid {
                issues: vec![format!("no such key `{path}`")],
            })?;
        }
        Ok(cursor.clone())
    }
}

/// Take a required section, naming the need when it is absent.
pub(crate) fn required<T>(section: Option<T>, what: &str) -> Result<T, ConfigError> {
    section.ok_or_else(|| mismatch(what))
}

pub(crate) fn mismatch(what: &str) -> ConfigError {
    ConfigError::Invalid {
        issues: vec![what.to_string()],
    }
}
