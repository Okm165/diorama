//! The loader's laws: three layers with one home per key, one shape per kind,
//! the shared chains table, venue rows chosen by protocol, and the exports
//! derived from rows.
use super::*;

fn vars(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// The loader's pipeline over in-memory files: layers, merge, endpoint
/// resolution (the check is the caller's).
fn load_with(unit: &str, host: Option<&str>, env: &[(String, String)]) -> Result<(Unit, Vec<String>), ConfigError> {
    let unit_value: toml::Value = toml::from_str(unit).unwrap();
    let host = host.map(|h| ("host.toml".to_string(), toml::from_str(h).unwrap()));
    let (mut loaded, unresolved) = Layers::new(unit_value, "unit.toml".into(), host)?.merge(env)?;
    loaded.resolve_endpoints()?;
    Ok((loaded, unresolved))
}

fn load(unit: &str, host: Option<&str>) -> Result<Unit, ConfigError> {
    load_with(unit, host, &[]).map(|(unit, _)| unit)
}

/// The tracked unit at `config/units/<name>`.
fn tracked(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../config/units/{name}/unit.toml"))
}

/// A tracked unit with its tracked host template (never a live host file).
fn tracked_with_template(name: &str) -> Unit {
    let dir = tracked(name).parent().unwrap().to_path_buf();
    let unit = std::fs::read_to_string(dir.join("unit.toml")).unwrap();
    let host = std::fs::read_to_string(dir.join("host.example.toml")).unwrap();
    let loaded = load(&unit, Some(&host)).unwrap_or_else(|e| panic!("{name}: {e}"));
    loaded.check().unwrap_or_else(|e| panic!("{name}: {e}"));
    loaded
}

const CHAIN: &str = r#"
[unit]
name = "ethereum"
kind = "chain"
namespace = "t"

[endpoints.reth]
http = ["http://reth:8545"]
roles = ["historical"]
state = "archive"
batch_max = 500
[endpoints.reth.sources]
state = "the test's own node"
batch_max = "the test's own node"
rate_per_minute = "the test's own node: no limit"

[chain]
source = "@reth"
fork = "@reth"
follow = "latest"
follow_margin_blocks = 2
fork_offset = 128

[chain.memory_watch]
stop_at_percent = 85
check_secs = 15

[chain.endpoint_guard]
addr = "0.0.0.0"
port = 8546
upstream = "http://anvil-t-node:8545"

[engine]
boot_timeout_secs = 900
fixture_addresses = []
oracle_words = []

[engine.feed_bridge]
poll_interval_ms = 5000
feeds = []

[engine.bundle]
label = "t"
driver = "parent"
clock = "align_to_source"
mine = "per_applied_block"
probes = "per_block"
journal = "parent_before_values"

[engine.loops]
poll_interval_ms = 1000
max_gap_blocks = 300
ready_max_age_secs = 120
prepend_rounds = 3

[engine.closures]
fixed = []
mappings = []

[engine.verifier]
probes = []

[engine.ownership]
totals = []
accounts = []
lenders = []

[endpoints.anvil]
http = ["http://anvil-t-node:8545"]
roles = ["anvil"]
"#;

/// A venue unit of each protocol: the same keys, each its own `adapter`.
const ALPHA: &str = r#"
[unit]
name = "alpha"
kind = "venue"
namespace = "v"

[venue]
protocol = "hyperliquid"
gateway = "hyperevm"
gateway_poll_interval_ms = 1000
verify_signatures = true
[venue.source]
rest = "https://alpha.example"
ws = "wss://alpha.example/ws"
poll_interval_ms = 8000
timeout_secs = 10
reserve_per_minute = 600
markets = ["BTC"]
spot_markets = []
[venue.adapter]
system_gas_stipend_wei = "1"
"#;

const BETA: &str = r#"
[unit]
name = "beta"
kind = "venue"
namespace = "v"

[venue]
protocol = "lighter"
gateway = "ethereum"
gateway_poll_interval_ms = 2000
verify_signatures = true
[venue.source]
rest = "https://beta.example"
ws = []
poll_interval_ms = 2000
timeout_secs = 10
reserve_per_minute = 50
markets = ["ETH"]
spot_markets = []
[venue.adapter]
chain_id = 304
book_depth = 250
zklighter = "0x3B4D794a66304F130a4Db8F2551B0070dfCf5ca7"
withdrawal_delay_secs = 1537
llp_account_index = 1
llp_collateral_usd = 1
[venue.adapter.limits]
rest_per_minute = 60
ws_connections = 50
ws_connects_per_minute = 0
ws_subscriptions = 1000
ws_messages_per_minute = 200
"#;

/// Law (ORCH's ARCH REVIEW 19:45Z, ENV; POLICY-REAL FINDING 3): the Ethereum
/// fork replays mainnet within the lateness DALOC's oracle margin leaves the
/// environment, and never applies a block before it has a child.
/// - Budget 24 s: Aave's margin of 150 s allows 120 s of feed lateness (DALOC
///   config/policy ethereum.toml:123-129), and mainnet's worst measured
///   lateness is 96 s (ORACLE, 22 Dec 2026). DALOC's margin is derived from
///   mainnet and is never raised to absorb the mirror.
/// - The replay is `follow_margin_blocks` slots of waiting for the chain, plus
///   the pipeline after the releasing block: p99 7.9 s, max 9.3 s (SIM, a test deployment,
///   19:15-20:02Z 22 Dec 2026, 235 blocks: the engine's 'parent diffs applied'
///   time minus the source's own block timestamp).
/// - At least 1: with 0 a depth-1 reorg applies an orphaned block, and its
///   orphan-only writes (an oracle round) stay on the fork until mainnet
///   writes the key again (`driver.rs` reorg_continuity's stated tradeoff).
///
/// Mutation: the old 2 (24 s + 7.9 s past 24 s) and 0 both fail.
#[test]
fn the_ethereum_replay_fits_the_lateness_budget_and_waits_for_a_child() {
    const BUDGET_MS: u64 = 120_000 - 96_000;
    const PIPELINE_P99_MS: u64 = 7_900;
    let mut unit = tracked_with_template("ethereum");
    let chain = unit.take_chain().unwrap().chain;
    let slot = chain.block_time_ms.expect("Ethereum states its slot");
    let replay = chain.follow_margin_blocks * slot + PIPELINE_P99_MS;
    assert!(replay <= BUDGET_MS, "margin {} replays at p99 {replay} ms, past the {BUDGET_MS} ms budget", chain.follow_margin_blocks);
    assert!(chain.follow_margin_blocks >= 1, "margin 0 applies a block before it has a child (a depth-1 reorg leaves its writes)");
}

/// Every tracked unit loads over its host template, checks, and moves its
/// own kind's sections out for its run path.
#[test]
fn every_tracked_unit_loads_checks_and_takes_its_sections() {
    for name in ["ethereum", "hyperevm"] {
        let mut unit = tracked_with_template(name);
        let own = unit.take_chain().unwrap();
        assert_eq!(own.row.evm_chain_id, MIRROR_CHAIN_ID_OFFSET + own.row.id, "{name}");
        assert!(!own.chain.fork.is_empty(), "{name}");
    }
    for (name, protocol) in [("hyperliquid", Protocol::Hyperliquid), ("lighter", Protocol::Lighter)] {
        let mut unit = tracked_with_template(name);
        assert_eq!(unit.take_venue().unwrap().protocol, protocol, "{name}");
    }
    let mut pools = tracked_with_template("pools");
    let keeper = pools.take_pools().unwrap();
    assert!(keeper.venues.contains_key("hyperliquid"));
    let mut bridge = tracked_with_template("cctp");
    let chains: Vec<String> = bridge.take_bridge().unwrap().chains.into_iter().map(|c| c.chain).collect();
    assert_eq!(chains, ["ethereum", "hyperevm"]);
}

/// The tracked units of each kind have one shape: the two chains carry the
/// same keys (their differences are values), and a unit that adds a key the
/// other lacks is refused by name.
#[test]
fn the_tracked_chain_units_have_one_shape_and_a_missing_key_is_named() {
    let units = ["ethereum", "hyperevm", "hyperliquid", "lighter", "pools", "cctp"].map(tracked);
    shape::check_units(&units).expect("one shape per kind");

    let dir = std::env::temp_dir().join(format!("diorama-shape-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("a")).unwrap();
    std::fs::create_dir_all(dir.join("b")).unwrap();
    std::fs::write(dir.join("a/unit.toml"), CHAIN).unwrap();
    let without = CHAIN.replace("prepend_rounds = 3\n", "");
    std::fs::write(dir.join("b/unit.toml"), without.replace("name = \"ethereum\"", "name = \"hyperevm\"")).unwrap();
    let err = shape::check_units(&[dir.join("a/unit.toml"), dir.join("b/unit.toml")]).unwrap_err().to_string();
    std::fs::remove_dir_all(&dir).ok();
    assert!(err.contains("engine.loops.prepend_rounds"), "{err}");
}

/// Every venue unit has one shape: each key is required of every venue, so
/// one missing a key (here Lighter's empty `spot_markets`) does not load;
/// only the `adapter` table is the protocol's own.
#[test]
fn every_venue_unit_has_one_shape_but_its_adapter_table() {
    let dir = std::env::temp_dir().join(format!("diorama-venue-shape-{}", std::process::id()));
    for (name, src) in [("alpha", ALPHA), ("beta", BETA)] {
        std::fs::create_dir_all(dir.join(name)).unwrap();
        std::fs::write(dir.join(name).join("unit.toml"), src).unwrap();
    }
    let checked = shape::check_units(&[dir.join("alpha/unit.toml"), dir.join("beta/unit.toml")]);
    std::fs::remove_dir_all(&dir).ok();
    checked.expect("two protocols, one shape");
    let short = BETA.replacen("spot_markets = []\n", "", 1);
    assert_ne!(short, BETA);
    let err = load(&short, None).unwrap_err();
    assert!(format!("{err:?}").contains("spot_markets"), "{err:?}");
}

/// A key has one home: the same key in the unit's file and the defaults, or
/// in the host's file and the unit's, is refused naming both files.
#[test]
fn a_key_set_in_two_layers_is_refused() {
    let doubled = CHAIN.replace("[engine.loops]\n", "[engine.loops]\nchunk_size = 500\n");
    let err = load(&doubled, None).unwrap_err().to_string();
    assert!(err.contains("engine.loops.chunk_size") && err.contains("config/defaults.toml"), "{err}");

    let host = "[chain]\nfork_offset = 64\n";
    let err = load(CHAIN, Some(host)).unwrap_err().to_string();
    assert!(err.contains("chain.fork_offset") && err.contains("host.toml"), "{err}");

    let pinned = load(CHAIN, Some("[chain]\nfork_pin = 26491516\n")).unwrap();
    assert_eq!(pinned.chain.unwrap().fork_pin, Some(26_491_516), "a host key beside the unit's");
}

/// A unit carries exactly its kind's sections; the defaults' other kinds are
/// dropped for it, never inherited.
#[test]
fn a_unit_carries_exactly_its_kinds_sections() {
    let unit = load(CHAIN, None).unwrap();
    unit.check().unwrap();
    assert!(unit.venue.is_none() && unit.bridge.is_none(), "the defaults' other kinds are pruned");

    let foreign = format!("{ALPHA}\n[[watchlist]]\naddress = \"0x00000000000000000000000000000000000000aa\"\n");
    let err = load(&foreign, None).unwrap().check().unwrap_err().to_string();
    assert!(err.contains("a venue unit must not carry [watchlist]"), "{err}");

    let empty = "[unit]\nname = \"alpha\"\nkind = \"venue\"\nnamespace = \"v\"\n";
    let err = format!("{:?}", load(empty, None).unwrap_err());
    assert!(err.contains("protocol"), "the defaults' process keys are not a venue: {err}");
}

/// The anvil's memory watch is a share of its limit and a positive cadence:
/// a share of 0 or 100 (a watcher that always or never fires) and a zero
/// cadence are refused by name.
#[test]
fn the_memory_watch_is_a_share_and_a_cadence() {
    for (percent, secs, refused) in [(0, 15, "stop_at_percent 0"), (100, 15, "stop_at_percent 100"), (85, 0, "check_secs")] {
        let mut unit = load(CHAIN, None).unwrap();
        unit.chain.as_mut().unwrap().memory_watch = crate::unit::MemoryWatch { stop_at_percent: percent, check_secs: secs };
        let err = unit.check().unwrap_err().to_string();
        assert!(err.contains(refused), "{err}");
    }
}

/// The chains table is checked for every unit: a wire id off the mirror rule
/// is refused by row name, and a chain unit must be a row.
#[test]
fn the_chains_table_holds_the_mirror_rule() {
    let off = format!("{CHAIN}\n[chains.ethereum]\nid = 1\nevm_chain_id = 1\nrpc = \"http://a:1\"\nadmin = \"http://a:2\"\n");
    // The row is the defaults': a unit restating it is a key in two homes.
    assert!(load(&off, None).is_err());

    let mut unit = load(CHAIN, None).unwrap();
    unit.chains.get_mut("ethereum").unwrap().evm_chain_id = 1;
    let err = unit.check().unwrap_err().to_string();
    assert!(err.contains("chains.ethereum.evm_chain_id 1") && err.contains("900000001"), "{err}");

    let stray = CHAIN.replace("name = \"ethereum\"", "name = \"arbitrum\"");
    let err = load(&stray, None).unwrap().check().unwrap_err().to_string();
    assert!(err.contains("`arbitrum`") && err.contains("not a row of [chains]"), "{err}");
}

/// Law (PAGE-RPC-OPEN-RELAY, 26 Dec): diorama's services drive the chain's
/// node, never the endpoint a consumer is given. A row whose `node` is its
/// `rpc`'s Service, an engine target and a guard upstream naming the guard
/// are each refused by key; the tracked units hold.
#[test]
fn the_services_drive_the_node_never_the_consumers_endpoint() {
    let mut unit = load(CHAIN, None).unwrap();
    unit.check().unwrap();
    unit.chains.get_mut("ethereum").unwrap().node =
        "http://anvil-t.diorama-mainnet.svc.cluster.local:8545".into();
    let err = unit.check().unwrap_err().to_string();
    assert!(
        err.contains("chains.ethereum.node names `anvil-t`, the Service of chains.ethereum.rpc"),
        "{err}"
    );

    let mut unit = load(CHAIN, None).unwrap();
    unit.engine.as_mut().unwrap().anvil.target_url = Some("http://anvil-t:8545".into());
    let err = unit.check().unwrap_err().to_string();
    assert!(
        err.contains("engine.anvil.target_url") && err.contains("anvil-t-node"),
        "{err}"
    );

    let mut unit = load(CHAIN, None).unwrap();
    unit.chain.as_mut().unwrap().endpoint_guard.upstream = "http://anvil-t:8545".into();
    let err = unit.check().unwrap_err().to_string();
    assert!(
        err.contains("chain.endpoint_guard.upstream") && err.contains("anvil-t-node"),
        "{err}"
    );

    for name in ["ethereum", "hyperevm"] {
        tracked_with_template(name).check().unwrap();
    }
}

/// A venue's protocol reads its adapter table: an unknown key, a gateway
/// that is not a chain, and two listeners on one port are refused by name.
#[test]
fn a_venue_is_checked_by_its_protocol_and_its_gateway() {
    let unit = load(BETA, None).unwrap();
    unit.check().unwrap();
    let params: adapters::LighterParams = unit.venue.as_ref().unwrap().adapter("beta").unwrap();
    assert_eq!(params.chain_id, 304);
    let tracked_unit: adapters::LighterParams =
        tracked_with_template("lighter").venue.as_ref().unwrap().adapter("lighter").unwrap();
    assert_eq!(tracked_unit.aliases.get("GOLD").map(String::as_str), Some("XAU"));
    tracked_unit.check_aliases().expect("the tracked Lighter aliases");

    let unknown = ALPHA.replace("system_gas_stipend_wei = \"1\"", "system_gas_stipend_wei = \"1\"\nbook_depth = 5");
    let err = load(&unknown, None).unwrap().check().unwrap_err().to_string();
    assert!(err.contains("venue `alpha` adapter") && err.contains("book_depth"), "{err}");
    for (alias, why) in [
        ("GOLD = \"XAU\", XAU = \"GOLD\"", "targets another alias"),
        ("GOLD = \"GOLD\"", "maps to itself"),
        ("\"xyz:GOLD\" = \"XAU\"", "dex prefix"),
        ("GOLD = \"\"", "empty name"),
    ] {
        let bad = BETA.replace("llp_collateral_usd = 1", &format!("llp_collateral_usd = 1\naliases = {{ {alias} }}"));
        let err = load(&bad, None).unwrap().check().unwrap_err().to_string();
        assert!(err.contains("venue `beta` adapter") && err.contains(why), "{alias}: {err}");
    }

    let gateway = BETA.replace("gateway = \"ethereum\"", "gateway = \"solana\"");
    let err = load(&gateway, None).unwrap().check().unwrap_err().to_string();
    assert!(err.contains("venue.gateway `solana`"), "{err}");

    assert!(load(BETA, None).unwrap().venue.unwrap().clock.is_empty(), "no clock named: no hold");
    let clock = BETA.replace("gateway = \"ethereum\"", "gateway = \"ethereum\"\nclock = [\"ethereum\", \"solana\"]");
    let err = load(&clock, None).unwrap().check().unwrap_err().to_string();
    assert!(err.contains("venue.clock `solana`") && !err.contains("venue.clock `ethereum`"), "{err}");

    let mut clash = load(ALPHA, None).unwrap();
    let venue = clash.venue.as_mut().unwrap();
    venue.control.port = venue.api.port;
    let err = clash.check().unwrap_err().to_string();
    assert!(err.contains("is also venue.control's"), "{err}");
}

/// The fork's endpoint group takes its chain id from the chain's row; a group
/// that states another id is refused, never silently overridden.
#[test]
fn the_forks_endpoint_group_takes_its_chain_id_from_the_row() {
    let unit = load(CHAIN, None).unwrap();
    assert_eq!(unit.endpoints["anvil"].chain_id, Some(900_000_001));
    let specs = unit.endpoint_specs(&["http://anvil-t-node:8545".to_string()]);
    assert_eq!(specs[0].chain_id, Some(900_000_001));

    let err = load(&format!("{CHAIN}chain_id = 1\n"), None).unwrap_err().to_string();
    assert!(err.contains("endpoints.anvil.chain_id 1"), "{err}");
}

/// Law: a node the engine and the fork-source both read is split between their
/// pools, and the two parts never exceed the provider's row. Uses the deployed
/// HyperEVM rows: the dRPC archive's 1,500 a minute and 25 a second go 600 + 900
/// and 10 + 15, and paced as slot gaps (rounded up) they stay within 25 a second.
/// The official node serves only the latest state, which the fork never reads,
/// so the engine keeps its 100 a minute whole.
#[test]
fn a_node_both_the_engine_and_the_fork_read_is_split_between_them_within_its_row() {
    let unit = tracked_with_template("hyperevm");
    let urls = unit.fork_upstreams();
    let row = |spender| {
        unit.spender_specs(&urls, spender)
            .into_iter()
            .map(|spec| (diorama_anvil::endpoint_host(&spec.url).to_owned(), (spec.rate_per_minute, spec.rate_per_second)))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let (engine, fork) = (row(Spender::Engine), row(Spender::ForkSource));
    assert_eq!(fork["hyperliquid.drpc.org"], (Some(600), Some(10)));
    assert_eq!(engine["hyperliquid.drpc.org"], (Some(900), Some(15)));
    assert_eq!(engine["rpc.hyperliquid.xyz"], (Some(100), None), "a latest-only node stays the engine's whole");
    let whole = unit.endpoint_specs(&urls);
    for spec in &whole {
        let host = diorama_anvil::endpoint_host(&spec.url);
        if let (Some(rate), (Some(a), _), (Some(b), _)) = (spec.rate_per_minute, engine[host], fork[host]) {
            if unit.spent_by_both(spec) {
                assert_eq!(a + b, rate, "{host}: the minute parts sum to the row");
            }
        }
    }
    // Paced: each pool spaces its calls 1,000 / rate ms apart, rounded up.
    let per_second = |rate: u32| 1_000.0 / f64::from(1_000u32.div_ceil(rate));
    assert!(per_second(10) + per_second(15) <= 25.0, "{} + {}", per_second(10), per_second(15));
}

/// The parts of a row: the fork-source's is its percent rounded down, never
/// zero, never the whole; the engine's is the rest. A share outside 1-99, or a
/// row of 1 on a node both spend, is refused at check time.
#[test]
fn a_rate_row_splits_into_two_nonzero_parts_that_sum_to_it() {
    for (rate, percent, fork, engine) in [(25, 40, 10, 15), (1500, 40, 600, 900), (2, 40, 1, 1), (3, 99, 2, 1), (100, 1, 1, 99), (7, 50, 3, 4)] {
        assert_eq!(rate_part(rate, percent, Spender::ForkSource), fork, "{rate} at {percent} %");
        assert_eq!(rate_part(rate, percent, Spender::Engine), engine, "{rate} at {percent} %");
    }
    let mut zero = tracked_with_template("hyperevm");
    zero.engine.as_mut().unwrap().fork_source.rate_share_percent = 100;
    let err = zero.check().unwrap_err().to_string();
    assert!(err.contains("rate_share_percent must be 1-99"), "{err}");

    let mut one = tracked_with_template("hyperevm");
    let group = one.endpoints.get_mut("evm").unwrap();
    let archive = group.entries.iter_mut().find(|e| e.url.contains("drpc")).unwrap();
    archive.rate_per_second = Some(1);
    let err = one.check().unwrap_err().to_string();
    assert!(err.contains("hyperliquid.drpc.org") && err.contains("cannot split"), "{err}");
}

/// Every endpoint states what it serves: a URL list with no capability, or
/// an unknown name in a flat `roles` list, is refused at check time.
#[test]
fn every_endpoint_declares_what_it_serves() {
    let unit = tracked_with_template("hyperevm");
    let mut silent = unit.clone();
    silent.endpoints.get_mut("anvil").unwrap().roles.clear();
    let err = silent.check().unwrap_err().to_string();
    assert!(err.contains("endpoints.anvil.roles must declare"), "{err}");

    let mut typo = unit;
    typo.endpoints.get_mut("anvil").unwrap().roles = vec!["anvill".into()];
    let err = typo.check().unwrap_err().to_string();
    assert!(err.contains("unknown capability \"anvill\""), "{err}");
}

/// The exports are derived from rows: a chain's keys from its real id, a
/// venue's API and control API from its unit's name, and the anvil pod's
/// start values.
#[test]
fn the_exports_are_derived_from_rows() {
    let chain = load(CHAIN, Some("[chain]\nfork_pin = 7\n")).unwrap();
    let row = &chain.chains["ethereum"];
    assert_eq!(
        chain.export_env("client").unwrap(),
        vec![
            "CHAIN_1_CHAIN_ID=1".to_string(),
            "CHAIN_1_EVM_CHAIN_ID=900000001".into(),
            format!("CHAIN_1_RPC_URL={}", row.rpc),
            format!("CHAIN_1_WS_URL={}", row.rpc.replacen("http", "ws", 1)),
            format!("CHAIN_1_ADMIN_URL={}", row.admin),
        ]
    );
    assert_eq!(
        chain.export_env("anvil").unwrap(),
        ["EVM_CHAIN_ID=900000001", "FORK_OFFSET=128", "MEMORY_STOP_AT_PERCENT=85", "MEMORY_CHECK_SECS=15", "FORK_PIN=7"]
    );

    let venue = load(ALPHA, None).unwrap();
    assert_eq!(
        venue.export_env("client").unwrap(),
        [
            "VENUE_ALPHA_API_URL=http://alpha.v.svc.cluster.local:8090",
            "VENUE_ALPHA_CONTROL_URL=http://alpha.v.svc.cluster.local:8091",
        ]
    );
    assert!(venue.export_env("anvil").is_err(), "only a chain has a fork");

    let extra = format!("{ALPHA}\n[client.env]\nVENUE_ALPHA_CONTROL_URL = \"http://elsewhere\"\n");
    let err = load(&extra, None).unwrap().export_env("client").unwrap_err().to_string();
    assert!(err.contains("duplicates"), "{err}");
}

/// Tables merge and arrays replace; a `DIORAMA__*` override sets a path and an
/// unknown one fails; an unresolved `${VAR}` is reported, not substituted.
#[test]
fn the_merge_rules_and_the_override_layer_hold() {
    let unit = load(CHAIN, None).unwrap();
    let engine = unit.engine.as_ref().unwrap();
    assert_eq!(engine.loops.chunk_size, 500, "from the defaults");
    assert_eq!(engine.loops.poll_interval_ms, 1000, "from the unit");
    assert_eq!(engine.loops.poll(), std::time::Duration::from_millis(1000));
    assert_eq!(engine.fork_source.point_read_timeouts_ms, [4000, 5000, 6000]);

    let replaced = load(CHAIN, Some("[engine.fork_source]\nother_timeouts_ms = [1]\n"));
    assert!(replaced.is_err(), "a defaults key restated by the host has two homes");

    let env = vars(&[("DIORAMA__ENGINE__LOOPS__MAX_GAP_BLOCKS", "77")]);
    let (unit, _) = load_with(CHAIN, None, &env).unwrap();
    assert_eq!(unit.engine.unwrap().loops.max_gap_blocks, 77);
    let bad = vars(&[("DIORAMA__ENGINE__NOPE__X", "1")]);
    assert!(load_with(CHAIN, None, &bad).is_err());

    let wired = CHAIN.replace("source = \"@reth\"", "source = \"${SOURCE_URL}\"");
    let (_, unresolved) = load_with(&wired, None, &[]).unwrap();
    assert_eq!(unresolved, ["SOURCE_URL"]);
}

/// The bridge names its chains by their rows: a chain that is not one, and a
/// one-chain bridge, are refused.
#[test]
fn the_bridges_chains_are_rows() {
    let unit = tracked_with_template("cctp");
    let mut bridge = unit.clone();
    bridge.bridge.as_mut().unwrap().chains[1].chain = "solana".into();
    let err = bridge.check().unwrap_err().to_string();
    assert!(err.contains("bridge.chains[1].chain `solana`"), "{err}");

    let mut no_lanes = unit.clone();
    no_lanes.bridge.as_mut().unwrap().lanes.clear();
    let err = no_lanes.check().unwrap_err().to_string();
    assert!(err.contains("bridge.lanes must state the directed lanes"), "two chains with no lanes: {err}");

    let mut single = unit;
    single.bridge.as_mut().unwrap().chains.truncate(1);
    single.bridge.as_mut().unwrap().lanes.clear();
    let err = single.check().unwrap_err().to_string();
    assert!(err.contains("at least two chains"), "{err}");
}

#[cfg(test)]
mod design_assertions {
    fn is_normal<T: Send + Sync + Sized + Unpin>() {}

    #[test]
    fn public_types_are_normal() {
        is_normal::<crate::Unit>();
        is_normal::<crate::ConfigError>();
    }
}

/// Law: no deployed unit serves its operator controls (the routes that write a
/// price, a book, a funding rate, a stall, an account or a clock): every
/// tracked unit leaves `[unit] controls` unset, and unset reads as off (the
/// owner's order, 2026-12-11: the mirror's prices follow reality 1:1).
#[test]
fn no_deployed_unit_serves_its_operator_controls() {
    let units = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/units");
    let mut seen = 0;
    for entry in std::fs::read_dir(units).unwrap() {
        let path = entry.unwrap().path().join("unit.toml");
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let doc: toml::Value = toml::from_str(&text).unwrap();
        assert!(doc["unit"].get("controls").is_none(), "{} turns its controls on", path.display());
        seen += 1;
    }
    assert!(seen >= 6, "the tracked units: {seen}");
    let meta: UnitMeta = toml::from_str("name = \"x\"\nkind = \"venue\"\nnamespace = \"n\"").unwrap();
    assert!(!meta.controls, "unset reads as off");
}

/// Law: the Ethereum mirror follows USDC and USDT by key, not whole. Each
/// mainnet transfer's balance slots otherwise joined the fork's state for good
/// (938k of 1.02M local slots in one epoch, times anvil's kept blocks). The
/// keys followed are derived from what the unit already models, one source:
/// the aTokens' (watch-list) and the Aave pool's (lender) balances, USDC's at
/// slot 9 and USDT's at slot 2, and the allowances between modelled holders
/// (USDC 0xa, USDT 5, nested), never a stranger's.
#[test]
fn the_mainnet_follows_usdc_and_usdt_only_for_its_modelled_holders() {
    use alloy_primitives::{address, Address, U256};
    let mut unit = tracked_with_template("ethereum");
    let (circle, tether) = (address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"), address!("dAC17F958D2ee523a2206206994597C13D831ec7"));
    let (circle_atoken, tether_atoken, pool) = (
        address!("98C23E9d8f34FEFb1B7BD6a91B7FF122F4e16F5c"),
        address!("23878914EFE38d27C4D67Ab83ed1b93A74D4086a"),
        address!("87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2"),
    );
    let stranger = Address::repeat_byte(0xee);
    let watch = unit.watch_set();
    assert!(!watch.contains(&circle) && !watch.contains(&tether), "USDC and USDT are not watched whole");
    let own = unit.take_chain().unwrap();
    let holders = unit.modelled_holders(&own.engine);
    assert!(holders.contains(&circle_atoken) && holders.contains(&tether_atoken) && holders.contains(&pool), "the aTokens and the pool are modelled");
    for fixture in &own.engine.fixture_addresses {
        assert!(holders.contains(fixture), "fixture {fixture} is a modelled holder");
    }
    let keyed: std::collections::BTreeMap<Address, std::collections::BTreeSet<U256>> = own.keyed.into_iter().collect();
    let (circle_keys, tether_keys) = (&keyed[&circle], &keyed[&tether]);
    assert_eq!(keyed.len(), 2, "only USDC and USDT are keyed");
    assert!(circle_keys.contains(&mapping_key(circle_atoken, U256::from(9))), "aEthUSDC's USDC balance");
    assert!(tether_keys.contains(&mapping_key(tether_atoken, U256::from(2))), "aEthUSDT's USDT balance");
    assert!(circle_keys.contains(&nested_key(circle_atoken, pool, U256::from(0xa))), "a modelled allowance of USDC");
    assert!(tether_keys.contains(&nested_key(tether_atoken, pool, U256::from(5))), "a modelled allowance of USDT");
    for keys in [circle_keys, tether_keys] {
        for slot in [2u8, 5, 9, 0xa] {
            assert!(!keys.contains(&mapping_key(stranger, U256::from(slot))), "a stranger's balance at {slot}");
            assert!(!keys.contains(&nested_key(stranger, pool, U256::from(slot))), "a stranger's allowance at {slot}");
        }
    }
    let n = holders.len();
    assert_eq!(circle_keys.len(), n + n * n, "one balance per holder, one allowance per pair");
    assert_eq!(tether_keys.len(), n + n * n, "one balance per holder, one allowance per pair");
}
