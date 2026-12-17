//! The kinds' sections: `[engine]` (a chain unit's follower), `[venue]` (a
//! venue unit), `[pools]` (the pool keeper's rows) and `[bridge]` (attest and
//! relay). Each process reads its own kind's.
//!
//! Values live here only as *shapes*; the numbers live in
//! `config/defaults.toml` (a kind's shared values) or the unit's file. Fields
//! carry no serde defaults: a key missing from every layer is a load error
//! naming it.
use crate::endpoints::{Endpoints, WsEndpoints};
use alloy_primitives::{Address, Bytes, U256};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Who drives relays: the relayer's own tick (`auto`) or only the control
/// trigger (`manual`) — the deterministic mode for expiry/reattest tests.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RelayerMode {
    Auto,
    Manual,
}

/// `[bridge]`: attest and relay (CCTP V2): the Iris-compatible API (8095) and
/// the control API (8096), one watcher per lane and one relayer.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CctpSection {
    /// Bridge state root (`cctp.json`: watched messages + lifecycle).
    pub state_dir: PathBuf,
    /// One entry per chain the bridge speaks to, each a row of `[chains]`.
    pub chains: Vec<CctpChain>,
    /// The directed lanes, always stated (no direction is inferred). One
    /// watcher per lane; the relayer serves all of them.
    pub lanes: Vec<CctpLane>,
    /// The client-facing Iris API (8095) and the fast-burn allowance it serves.
    #[serde(flatten)]
    pub iris: CctpIris,
    /// The bridge's control API (8096).
    pub control: HttpSection,
    /// The relay wallet's key and the devnet attester's seed.
    #[serde(flatten)]
    pub signer: CctpSigner,
    /// One watcher pass per interval.
    pub poll_interval_ms: u64,
    /// The JSON-RPC request budget for the bridge's chain clients.
    pub rpc_timeout_secs: u64,
    /// How long boot waits for each chain to answer (a coordinated restart is
    /// the normal cause of a slow boot).
    pub boot_timeout_secs: u64,
    /// The emulated PENDING window (0 = attest immediately).
    pub finality_delay_secs: u64,
    /// The served `expirationBlock` window in destination blocks (0 = no
    /// expiry). Anchored at the destination's head at signing/reattest time;
    /// the contract rejects at `block.number == expirationBlock` and the
    /// relay's estimate runs at the pending block (head + 1), so a relayable
    /// window needs `>= 2` (measured, ADR 0007).
    pub expiration_blocks: u64,
    /// `eth_getLogs` range per scan call.
    pub scan_chunk_blocks: u64,
    /// How long the attester's boot install waits for its setter after
    /// mining one block on a chain whose head never moved (every other
    /// write waits by the mirror's one write path, `diorama_anvil::WRITE_WAIT`).
    pub receipt_timeout_secs: u64,
    /// Receipt poll cadence of that wait.
    pub receipt_poll_ms: u64,
    /// Node-side send refusals before a message is parked.
    pub max_send_attempts: u32,
    /// Bridge status log cadence (the store's counts).
    pub status_log_interval_ms: u64,
    /// Who drives relays: the relayer's own tick (`auto`) or only
    /// `POST /control/relay` (`manual`) — the deterministic mode for
    /// expiry/reattest tests.
    pub relayer: RelayerMode,
    /// Gas alerts (the deployment defaults: 0.1 ETH low / 0.01 ETH critical, wei).
    #[serde(flatten)]
    pub gas: CctpGas,
}

/// The Iris plane: its HTTP section and the fast-burn allowance.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct CctpIris {
    /// The client-facing Iris API (8095).
    pub iris: HttpSection,
    /// The Fast Transfer allowance (USDC) the bridge starts from: Circle's is
    /// one global pool that each fast attestation debits and the burn's hard
    /// finality credits back. A deployment pins its starting figure (Circle's
    /// live one rolls); `POST /control/fast-allowance` sets what remains.
    pub fast_burn_allowance: f64,
}

/// The bridge's signing facts: the relay wallet's key and the devnet
/// attester's seed.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct CctpSigner {
    /// The relay wallet's 32-byte hex key: signs `receiveMessage` and the
    /// control transfers, and pays gas on both chains. A `${VAR}` reference
    /// keeps the secret out of the file; never a path.
    pub relay_key: String,
    /// The devnet attester's deterministic seed (a 32-byte hex key is used
    /// verbatim; any other string is hashed, §15.3).
    pub attester_seed: String,
}

/// The relay key's gas-alert thresholds (wei).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct CctpGas {
    pub balance_low_wei: U256,
    pub balance_critical_wei: U256,
}

/// One chain the bridge serves: a row of `[chains]` by name (its wire id and
/// its fork's address are that row's), and the CCTP domain and contract
/// addresses there. A further chain is a row and an entry, not a fork of the
/// bridge; the protocol constants that are genuinely invariant (message
/// version, finality thresholds) stay in the crate.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CctpChain {
    /// The chain's row in `[chains]`; the lanes name it too.
    pub chain: String,
    /// The Circle CCTP domain this chain serves.
    pub domain: u32,
    /// The burn/mint token on this domain (USDC for the Circle provider).
    pub usdc: Address,
    pub token_messenger: Address,
    pub message_transmitter: Address,
    #[serde(default)]
    pub token_minter: Option<Address>,
    /// First block the watcher scans on this chain (absent = 0).
    #[serde(default)]
    pub start_block: Option<u64>,
    /// The block confirmations of this chain's finality, which Circle waits
    /// for before signing a Standard transfer from it (its
    /// required-block-confirmations table): counted in the fork's own blocks,
    /// so the wait follows the fork's block time as the real one follows the
    /// chain's. Absent: `finality_delay_secs`.
    #[serde(default)]
    pub finality_confirmations: Option<u64>,
    /// The same wait in seconds, only for a chain that states no
    /// `finality_confirmations`. Absent too: the bridge's `finality_delay_secs`.
    #[serde(default)]
    pub finality_delay_secs: Option<u64>,
    /// Circle's Fast Transfer from this chain: the block confirmations after
    /// which a burn with `minFinalityThreshold` <= 1000 is attested at the
    /// confirmed level (Circle's required-block-confirmations table). Absent:
    /// the chain is no Fast source, as Circle disables Fast Transfer for
    /// sources whose standard attestation is already fast, and every burn
    /// from it is attested at finality. A Fast source states its
    /// `finality_confirmations` too: they return its allowance debits.
    #[serde(default)]
    pub fast_confirmations: Option<u64>,
}

/// One directed CCTP lane: a burn on `source` is attested and minted on
/// `destination`. The pair is data; the relayer and watcher iterate lanes, so
/// N chains compose without a second code path.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CctpLane {
    pub source: String,
    pub destination: String,
    /// The Iris fee table this lane serves. Empty = no fee data is served
    /// for the lane (the route 404s) unless the lane's domains match a
    /// measured pair. A fabricated zero table is never served.
    #[serde(default)]
    pub fees: Vec<LaneFee>,
}

/// One `(finalityThreshold, minimumFee)` row of a lane's Iris fee table.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LaneFee {
    #[serde(rename = "finalityThreshold")]
    pub finality_threshold: u32,
    #[serde(rename = "minimumFee")]
    pub minimum_fee: u64,
}

/// `[venue]`: one order-book venue, the unit's own (the unit's name is the
/// venue's). Every venue has this shape: the `protocol` names the adapter
/// that speaks its wire and reads its `adapter` table ([`crate::adapters`]),
/// the `gateway` names the chain (a row of `[chains]`) its cash enters and
/// leaves through. The process's values every venue shares (the state root,
/// the engine's tick, memory bound and timeouts, the two listeners) are the
/// defaults'.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct VenueSection {
    pub protocol: crate::adapters::Protocol,
    /// The gateway chain's row in `[chains]`.
    pub gateway: String,
    /// The mirror moment's chains (rows of `[chains]`): the venue shows its
    /// real venue's live values as of the oldest source-block time these
    /// chains' engines have applied (`GET <admin>/applied`), never newer, so
    /// every plane of the mirror shows one moment (`diorama_market::moment`).
    /// Empty: no hold, the values land as the source serves them, as a real
    /// venue's would.
    #[serde(default)]
    pub clock: Vec<String>,
    /// The gateway's scan cadence (one pass per interval).
    pub gateway_poll_interval_ms: u64,
    /// Whether the venue verifies what it verifies on the real one (each
    /// action's or transaction's signature, the private reads' token). On
    /// unless a keyless harness turns it off: off, the mirror accepts what
    /// the venue refuses.
    pub verify_signatures: bool,
    /// The upstream the venue's markets follow.
    pub source: VenueSource,
    /// The protocol's own parameters, read by its adapter.
    pub adapter: toml::Table,
    /// The state root: the venue's engine, plane and boundary files.
    pub state_dir: PathBuf,
    /// The engine's self-advance tick (funding, liquidations, persist).
    pub tick_interval_ms: u64,
    /// The `orderStatus` history's bound: how many terminal orders the engine
    /// keeps. A declared deployment policy: no venue publishes its window.
    pub terminal_orders: usize,
    /// The market-plane heartbeat log cadence.
    pub heartbeat_interval_secs: u64,
    /// HTTP timeout for the gateway's chain reads.
    pub rpc_timeout_secs: u64,
    /// HTTP timeout for a call to the gateway chain's engine admin
    /// (`/admin/epoch`).
    pub admin_timeout_secs: u64,
    /// The client-facing API (the venue's own paths and shapes).
    pub api: HttpSection,
    /// The venue's control API: the venue-neutral routes (price controls,
    /// deal, reset, probes, metrics) and the venue's own.
    pub control: HttpSection,
}

impl VenueSection {
    /// The protocol's parameters, typed as its adapter reads them (an unknown
    /// or missing key is a load error naming the venue).
    pub fn adapter<T: serde::de::DeserializeOwned>(&self, name: &str) -> Result<T, String> {
        toml::Value::Table(self.adapter.clone())
            .try_into()
            .map_err(|e| format!("venue `{name}` adapter ({:?}): {e}", self.protocol))
    }
}

/// One venue's upstream, the same shape for every venue
/// (`[venue.source]`). A provider whose key rides in its URL keeps the
/// URL in the host's file; no upstream takes an authorization
/// header.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct VenueSource {
    /// The REST base(s), in failover order: URLs, or `@<group>` naming an
    /// `[endpoints.<group>]` row.
    pub rest: Endpoints,
    /// The websocket stream(s) the follow subscribes to; empty when it polls.
    pub ws: WsEndpoints,
    /// The REST pass's cadence, and with it the age past which a datum the
    /// stream has not renewed is read again over REST. An **environment
    /// budget**, not a fact of the venue's protocol: no venue fixes it, and
    /// each pass spends the follower's share of the venue's request limit,
    /// so it is this deployment's trade of freshness of a quiet market
    /// against that share. Milliseconds, greater than zero (the unit check).
    pub poll_interval_ms: u64,
    /// How long one REST read of the venue may take before it is abandoned.
    /// An **environment budget**: this deployment's patience with its own
    /// network path to the venue, no rule of the venue's. Seconds, greater
    /// than zero (the unit check).
    pub timeout_secs: u64,
    /// The follower's reserved share of the upstream IP's REST minute
    /// (`diorama_market::meter`): what relays and pass-through reads are
    /// never admitted into. An **environment budget** and an operating
    /// ceiling of this deployment's, inside a **protocol fact** it may not
    /// pass: the venue's own per-IP limit, which is its adapter's constant
    /// and the venue's entitlement, never this key. A reserve past that
    /// limit is refused when the venue starts, by name. Units of the venue's
    /// REST weight a rolling minute (a request each on a venue that does not
    /// weigh them).
    pub reserve_per_minute: u64,
    /// The perp markets followed (their books cached, their contexts
    /// tracked; the account plane prices positions from these).
    pub markets: Vec<String>,
    /// The spot pairs followed (books kept warm, marks gating readiness);
    /// empty for a venue that lists none. Not the list of what can be traded:
    /// every pair the venue lists is, its book read on demand.
    pub spot_markets: Vec<String>,
}

/// `[pools]`: the pool keeper — the scenario table (`config/scenario.toml`,
/// mounted) naming every chain's pools, the venue market each is held to and
/// the account that trades them, and the chain feeds kept at a venue's
/// oracle. Each chain is reached through its `[chains]` row; the reference
/// prices through each venue's control API.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PoolsSection {
    /// The mounted scenario table.
    pub scenario: PathBuf,
    /// Each venue the scenario table's rows name, by its unit's name: its
    /// control API, whose `GET /control/references` serves the reference
    /// prices (in-cluster).
    pub venues: std::collections::BTreeMap<String, String>,
    /// HTTP timeout for a chain's reads and the keeper's swaps.
    pub rpc_timeout_secs: u64,
    /// HTTP timeout for an engine admin call (`/admin/deal`, `/admin/feed`)
    /// and the references read.
    pub admin_timeout_secs: u64,
    /// The keeper's control API (the pool routes: status, step, pass, hold,
    /// release).
    pub control: HttpSection,
    /// The chain feeds kept at a venue's oracle.
    pub print_sync: PrintSyncSection,
}

/// `[pools.print_sync]`: chain feeds kept at a venue's oracle.
///
/// A venue-sim mirror seeds each `MirrorPriceFeed` once at deploy; only a
/// scenario moves it. A long-running sim walks its own oracle, so the seeded
/// print drifts out of the consumer's ingestion bound and the asset becomes
/// unpricable (measured: xSOXL at 29 % divergence, refused every round).
/// This loop reads the sim's `oracle_px`, reads the feed's current answer, and
/// steps the print toward the oracle — clamped, with a deadband, through the
/// same journaled control the admin route uses.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PrintSyncSection {
    /// The chain the feeds are on (a row of `[chains]`); its prints are the
    /// feeds kept.
    pub chain: String,
    /// The venue (a key of `[pools.venues]`) whose market of a print's name
    /// the print follows.
    pub venue: String,
    /// One pass per interval.
    pub interval_ms: u64,
    /// Do not write while the drift is at or below this (keeps a quiet feed quiet).
    pub deadband_bps: u16,
    /// The largest single write, as bps of the current answer. Must stay under
    /// the consumer's 2000 bps single-round bound with margin.
    pub max_step_bps: u16,
    /// Restate an unmoved print once its round is this old, while the sim's
    /// oracle for the coin is live: the deadband is the feed's deviation
    /// threshold, this is its heartbeat, and with both the loop is the feed's
    /// only writer. Absent = no heartbeat (a quiet print ages).
    #[serde(default)]
    pub heartbeat_secs: Option<u64>,
}

/// One print the chain names: a `MirrorPriceFeed` aggregator kept at the
/// venue market of the same name (`xyz:SOXL`) by the pool keeper, written
/// through the engine's `/admin/feed`, listed and held by name.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PrintFeed {
    pub name: String,
    pub feed: Address,
}

/// `[engine]`: a chain unit's fork follower. Every chain unit carries every
/// key; the chains differ in values (an empty feed list, an empty closure
/// set), never in keys.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EngineSection {
    /// Devnet state root: cursors, shadow registry, journal.
    pub state_dir: PathBuf,
    /// How long boot waits for the devnet chain to answer before failing
    /// (a coordinated restart is the normal cause of a slow boot).
    pub boot_timeout_secs: u64,
    /// The forensic drift log's rotation threshold: one retained generation
    /// beside the live file. A declared deployment policy, not a protocol
    /// constant.
    pub drift_rotate_bytes: u64,
    /// The follower's choices as row values (the spine's bundle).
    pub bundle: crate::bundle::BundleSection,
    pub anvil: EngineAnvil,
    pub source: EngineSource,
    pub loops: LoopsSection,
    pub verifier: VerifierSection,
    pub source_sync: SourceSyncSection,
    pub journal: JournalSection,
    pub beacon: BeaconSection,
    pub http: HttpSection,
    /// The source chain's aggregators bridged onto the fork (an empty list:
    /// none).
    pub feed_bridge: FeedBridgeSection,
    /// How often an engine restates a feed's scripted answer while a scenario
    /// holds it (`/admin/feed/override`): the scripted round's own heartbeat,
    /// one number for both engines, inside every consumer's staleness bound.
    pub scripted_feed_heartbeat_secs: u64,
    /// The mirrored oracle words, named: feeds `/admin/feed` lists and holds
    /// by name. Empty = none.
    pub oracle_words: Vec<OracleWord>,
    /// The prints the chain names: aggregators the pool keeper keeps at a
    /// venue's oracle. Empty = none.
    pub prints: Vec<PrintFeed>,
    /// The `fork-source` forwarder the unit's anvil forks through.
    pub fork_source: ForkSourceSection,
    /// Canonical addresses the devnet's fixture deploy replaces via
    /// `anvil_setCode` (the consumer's mock tokens and seeded aTokens): whole-account
    /// owned, so the parent diffs never clobber them. The list is
    /// exactly what the deploy mutates — only watched addresses can be
    /// clobbered, and these are the watched ones it replaces.
    pub fixture_addresses: Vec<Address>,
    /// The declared watch closures (the synthesizing composer's key
    /// derivation). Empty = watchlist account fields only.
    pub closures: ClosuresSection,
    /// What the fork owns once it has written a key, and what keeps following
    /// its source (`[engine.ownership]`).
    pub ownership: OwnershipSection,
}

/// What the fork owns once it has written a key, and what keeps following
/// its source. A key a local transaction writes is the fork's own (the
/// copy-on-write rule), except a declared total, which keeps following the
/// source plus the fork's own net change to it. A per-account key of a
/// declared mapping, for an address the writing transaction names, is the
/// fork's by declaration; a key of a contract owned whole (`own_whole`) or
/// created by the fork is counted as such; any other key the fork writes is
/// counted as shadowed undeclared (`/status`), so a gap shows instead of
/// freezing silently.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct OwnershipSection {
    /// Keys that sum over accounts (`[[engine.ownership.totals]]`).
    pub totals: Vec<TotalSpec>,
    /// Mappings keyed by account (`[[engine.ownership.accounts]]`).
    pub accounts: Vec<AccountMappingSpec>,
    /// Lender reserves whose rate the fork's own positions could move: a
    /// warning when they move it more than 1 bp a year
    /// (`[[engine.ownership.lenders]]`).
    pub lenders: Vec<LenderSpec>,
}

/// One lender reserve (Aave v3's layout): `pool`'s reserve of `asset`, its
/// data at `keccak(asset . reserves_slot)` (the aToken at +4, the debt
/// token at +6, the rate strategy at +7, read from the chain).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LenderSpec {
    pub name: String,
    pub pool: Address,
    pub asset: Address,
    pub reserves_slot: U256,
}

/// One total: `contract`'s storage key `slot`, or the bit range `bits`
/// (`[low, high)`) of it when the slot packs other fields beside it. Its
/// value on the fork is the source's plus the fork's own net change.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TotalSpec {
    /// What it is, for the count and the log.
    pub name: String,
    pub contract: Address,
    pub slot: U256,
    #[serde(default)]
    pub bits: Option<[u16; 2]>,
}

/// One mapping keyed by account: `contract`'s mapping at `slot`
/// (`keccak(account . slot)`), or, `nested`, keyed by two accounts
/// (`keccak(b . keccak(a . slot))`, an allowance).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AccountMappingSpec {
    pub contract: Address,
    pub slot: U256,
    #[serde(default)]
    pub nested: bool,
}

/// `[engine.fork_source]`: the forwarder between an anvil and its
/// fork source (the engine binary's `fork-source` subcommand, its own
/// Deployment). anvil waits `--timeout` for a fork request and never retries
/// a timeout, so one request the source does not answer becomes an internal
/// error in whoever touched a cold address — and the node serves nothing
/// while it waits. The forwarder gives each request several bounded attempts
/// and fails over between the instance's fork sources.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ForkSourceSection {
    pub addr: String,
    pub port: u16,
    /// The attempts one point read gets (a balance, a nonce, code, a storage
    /// word, a proof, a block or receipt by id), as per-attempt budgets in
    /// milliseconds. Each attempt after the first goes to the next source.
    pub point_read_timeouts_ms: Vec<u64>,
    /// The same for every other request (a log range, a trace, a batch):
    /// they can be slow and right, so their attempts are fewer and longer.
    pub other_timeouts_ms: Vec<u64>,
    /// A fetch slower than this is a WARN line naming its method and its
    /// duration (every fetch is a DEBUG line): anvil serves nothing while a
    /// fork read is outstanding, so a stall names its cause here.
    pub slow_fetch_ms: u64,
    /// The fork-source's part, in percent, of each rate row of a node it and
    /// the engine both read (`Unit::spender_specs`); the engine takes the rest.
    /// Each process paces its own pool, so without the split both spend a
    /// provider's whole per-IP row and the provider refuses the excess.
    pub rate_share_percent: u32,
}

/// `[chain.endpoint_guard]`: the chain's endpoint as its clients reach it.
/// It stands in front of the unit's anvil (its own rolling Deployment; the
/// chain's Service points at it) and answers as the real chain's
/// endpoint does where anvil would not: an `eth_getLogs` wider than the
/// chain's `max_block_range` (its `[chains]` row) is refused with reth's
/// error, never reaching anvil. Everything else is forwarded verbatim.
///
/// Why: the real endpoint refuses such a range at once (rpc.hyperliquid.xyz/
/// evm above `to - from` 1,000, measured 2026-12-10), and anvil answers
/// any; a client that never meets the refusal here would first meet it on
/// the chain.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EndpointGuardSection {
    pub addr: String,
    pub port: u16,
    /// The anvil it fronts (the chain's node Service, `anvil-<label>-node`).
    pub upstream: String,
}

/// One named oracle word of a RedStone multi-feed adapter: the packed
/// `(value, blockTimestamp, dataTimestamp)` word the follow mirrors from the
/// source through a fixed closure, and the `/admin/feed` routes script by
/// name. `feed` is the aggregator address a consumer reads the word through.
/// `data_feed_id` is the RedStone data-feed id the adapter's `ValueUpdate`
/// names for this word (ASCII, at most 32 bytes): what a scripted round
/// emits, and which of the source's events the follow holds back while a
/// scenario holds the word.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OracleWord {
    pub name: String,
    pub adapter: Address,
    pub slot: U256,
    pub feed: Address,
    pub data_feed_id: String,
}

/// `[engine.feed_bridge]`: the parent chain's feed rounds → the
/// devnet's mirror aggregators. The bridge installs its targets and writes
/// them silently, so the section names no writer account and no confirmation
/// window: there is no transaction to sign or to wait for.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FeedBridgeSection {
    /// The reconciliation cadence (the primary cadence is the applied block).
    pub poll_interval_ms: u64,
    /// The feeds to bridge (one row per mirror aggregator).
    pub feeds: Vec<FeedSection>,
}

/// One bridged feed: the source is the parent chain's proxy (what consumers
/// read); the target is the aggregator behind it, where the bridge installs
/// the mirror aggregator and emits the source aggregator's events (listed in
/// `fixture_addresses` so the parent's diffs never write into it). The proxy
/// itself is the source's, followed like any contract.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FeedSection {
    pub name: String,
    pub target: Address,
    pub source: Address,
}

/// `[engine.anvil]`: the fork the engine drives.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EngineAnvil {
    pub target_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
/// `[engine.source]`: the follow source's request budget.
pub struct EngineSource {
    pub request_timeout_secs: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LoopsSection {
    pub poll_interval_ms: u64,
    pub max_gap_blocks: u64,
    /// Max JSON-RPC batch size for raw-tx submissions and cheatcode writes.
    pub chunk_size: usize,
    /// Prepend rounds: devnet txs mined in their own block before the
    /// parent's diffs land. `0` disables prepending.
    pub prepend_rounds: u8,
    /// Follow-status log cadence (the mirror's heartbeat).
    pub status_log_interval_ms: u64,
    /// How old the mirrored state may be (now minus the applied source
    /// block's own timestamp) before the engine says it is not ready
    /// (`/readyz`, `diorama_devnet::engine::FollowView`): a stalled or
    /// far-behind follow fails the unit's readiness instead of hiding behind
    /// a fresh head.
    pub ready_max_age_secs: u64,
}

impl LoopsSection {
    /// The configured poll cadence. A zero interval is a config error
    /// (`check_engine` refuses it), so the driver uses the deployment's
    /// number rather than a second, code-side floor.
    pub fn poll(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.poll_interval_ms)
    }
}

/// The parity sweep's reach: a sample of the applied keys, or every one.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Sweep {
    /// The steady-state sample (`drift_sample_keys`).
    #[default]
    Sampled,
    /// Every applied key, re-read from the source (expensive; audits and
    /// re-pin validation).
    Full,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct VerifierSection {
    pub drift_sample_keys: usize,
    /// The parity sweep's reach: the conformance-grade check. The BAL's
    /// correctness is upstream (reth rejects a mismatched BAL); this checks
    /// our application of it.
    #[serde(default)]
    pub sweep: Sweep,
    /// State probes: re-run after every apply, or at the pin against the fork
    /// source — devnet-owned targets are skipped and counted (COW means that
    /// state is the devnet's, not the fork base's). Empty is a unit without
    /// probes.
    #[serde(default)]
    pub probes: Vec<Probe>,
    /// How many consecutive applied blocks a probe may disagree with its
    /// source and still be a lag (an info line naming it in blocks); one that
    /// lasts longer is a warn.
    pub probe_lag_blocks: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Probe {
    pub name: String,
    pub to: Address,
    pub data: Bytes,
}

/// Top-up sync: feed reth the execution payloads it is missing, straight from
/// the local consensus client over the Engine API (EIP-8379 choreography).
/// This is what keeps the mirror self-contained: no EL P2P peers are required
/// to close a gap after a checkpoint sync or an EL restart.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SourceSyncSection {
    pub interval_ms: u64,
    /// Payloads delivered per pass (each is a full block execution).
    pub max_per_pass: u64,
    /// Backoff after a top-up fault.
    pub error_backoff_ms: u64,
    /// The periodic report (gap gauge + log line) cadence.
    pub report_interval_ms: u64,
    /// The Engine API request budget (one `newPayload` executes a block).
    pub request_timeout_secs: u64,
    /// reth's authenticated engine API endpoint.
    pub engine_url: Option<String>,
    /// JWT secret shared with the consensus client (a path, never the value).
    pub jwt_path: Option<PathBuf>,
}

/// `[engine.closures]`: the declared watch closures —
/// what turns a poll window's touched set into concrete keys. Absent/empty
/// means the watchlist's account fields only: the poll still follows, and the
/// composer's audit counts the emitters no closure covers (never silent).
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ClosuresSection {
    /// Whole-contract slot sets: `[[engine.closures.fixed]]` with
    /// `contract` and `slots`.
    pub fixed: Vec<FixedSlotsSpec>,
    /// Mapping slots derived from one indexed log topic
    /// (`[[engine.closures.mappings]]`).
    pub mappings: Vec<MappingSpec>,
}

/// A fixed slot set: whenever `contract` is touched, these slots are read.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FixedSlotsSpec {
    pub contract: Address,
    pub slots: Vec<U256>,
}

/// A mapping closure: for every log emitted by `contract`, the topic at
/// `topic_index` is the mapping key and `base_slot` its slot (ERC20 balances:
/// `topic_index = 2` on `Transfer`, `base_slot` the token's balance mapping).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MappingSpec {
    pub contract: Address,
    pub base_slot: U256,
    pub topic_index: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct JournalSection {
    pub dir: PathBuf,
    pub blocks: u64,
}

/// `[engine.beacon]`: the consensus client's REST base URLs, tried
/// in order (local Lighthouse first). The top-up loop is the only reader
/// (EIP-8379 choreography); empty = no beacon sources.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BeaconSection {
    #[serde(default)]
    pub urls: Vec<String>,
    /// The beacon REST request budget.
    pub request_timeout_secs: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HttpSection {
    pub addr: String,
    pub port: u16,
}
