//! `config/scenario.toml` — the scenario table: where one asset's price lives
//! on each plane of the harness, and who writes each chain's pools.
//!
//! Two readers, one file: `scripts/price.sh` (the scenario verb) reads the
//! asset rows, and the pool keeper reads the pool rows of every chain the
//! table declares (Ethereum's `1`, HyperEVM's `999`) — the swap router and
//! quoter, the arbitrageur's account and stock, and the pools each asset row
//! names — so a pool's standing writer is declared where the scenario verb
//! that moves the same asset is declared.
//!
//! The typed loader is the gate: an unknown key is an error at every level,
//! and a row naming a pool must say whether the arbitrageur keeps it
//! (`arbitrage`), which venue market it is held to (`venue` and its first
//! `markets` entry), and which of the pool's tokens is the asset
//! (`token_<chain>`). A pool nobody declared a
//! writer for cannot be expressed. A pool whose other token is another row's
//! `token_<chain>` (WBTC/WETH) is held to the ratio of the two rows'
//! references; any other quote token is the reference's unit (USDC).
use crate::ConfigError;
use alloy_primitives::{Address, U256};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// The chains a row may name pools on, each with its own `pool_<id>` and
/// `token_<id>` columns: Ethereum (T) and HyperEVM (V).
pub const SCENARIO_POOL_CHAINS: [&str; 2] = ["1", "999"];

/// The whole table.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ScenarioTable {
    /// `[chain.<id>]`: the swap plumbing and the arbitrageur of one chain.
    #[serde(default)]
    pub chain: BTreeMap<String, ScenarioChain>,
    /// `[asset.<name>]`: one asset's planes.
    #[serde(default)]
    pub asset: BTreeMap<String, ScenarioAsset>,
    /// `[release]`: how `price-reset` walks a held price back to its source.
    /// Absent: at once.
    #[serde(default)]
    pub release: Option<ScenarioRelease>,
}

/// `[release]`: a held price goes back to its source in `ramp_steps` steps
/// over `ramp_secs` (every plane each step, one geometric step of the way),
/// so the return reads as a market drifting back, not as a second gap; the
/// scenario verb's instant mode skips it.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ScenarioRelease {
    pub ramp_secs: u64,
    pub ramp_steps: u32,
}

/// `[chain.<id>]`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ScenarioChain {
    /// The swap router every pool move goes through (`exactInputSingle` with
    /// a `sqrtPriceLimitX96`: the swap stops at the target price).
    pub swap_router: Address,
    /// The same deployment's QuoterV2: it sizes a pool move before anything
    /// is sent (`quoteExactOutputSingle` with the target as the price limit
    /// answers the exact input the move consumes).
    pub swap_quoter: Address,
    /// The account pool moves are sent from, and what the harness gives it.
    pub arbitrageur: ScenarioArbitrageur,
}

/// `[chain.<id>.arbitrageur]`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ScenarioArbitrageur {
    /// The sender of every pool move (anvil signs for any address).
    pub account: Address,
    /// One pass over the kept pools per interval.
    pub interval_ms: u64,
    /// The native balance the account is kept at for gas (set when it holds
    /// less), in wei.
    pub gas_stipend_wei: U256,
    /// The inventory the harness mints for the account, per token.
    #[serde(default)]
    pub stock: Vec<ScenarioStock>,
    /// The farthest one swap moves a pool's price, in basis points of the
    /// price it starts from: a move is made in steps of at most this, each
    /// with its own price limit, so a forked pool's real tick liquidity is
    /// crossed a little at a time (one 22 % swap on mainnet's USDC/WETH
    /// reverted `LS`, a liquidity underflow, on 2026-12-06). A refused step
    /// is retried at half the size.
    #[serde(default = "default_step_bps")]
    pub max_step_bps: u32,
    /// The most swaps one pass sends to one pool; a move still short of the
    /// reference after them continues on the next pass.
    #[serde(default = "default_swaps_per_pass")]
    pub max_swaps_per_pass: u32,
}

fn default_step_bps() -> u32 {
    200
}

fn default_swaps_per_pass() -> u32 {
    16
}

/// `[[chain.<id>.arbitrageur.stock]]`: one token's declared inventory.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ScenarioStock {
    pub token: Address,
    /// Whole tokens. The engine's faucet sets the account's balance to this
    /// when a pool move needs more of the token than the account holds.
    pub amount: u64,
}

/// `[asset.<name>]`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ScenarioAsset {
    /// The venue (a venue unit's name) whose markets `markets` names: the
    /// one a pool of the asset is held to and a basis move moves.
    #[serde(default)]
    pub venue: Option<String>,
    /// The venue's markets for the asset, space-separated; the first is the
    /// reference a pool is held to.
    #[serde(default)]
    pub markets: Option<String>,
    #[serde(default)]
    pub feed_1: Option<String>,
    #[serde(default)]
    pub feed_999: Option<String>,
    /// The v3 pools on chain 1 that price the asset (one, or a list).
    #[serde(default)]
    pub pool_1: Option<PoolList>,
    /// The asset's own token on chain 1.
    #[serde(default)]
    pub token_1: Option<Address>,
    /// The v3 pools on chain 999 that price the asset (one, or a list).
    #[serde(default)]
    pub pool_999: Option<PoolList>,
    /// The asset's own token on chain 999.
    #[serde(default)]
    pub token_999: Option<Address>,
    /// Whether the arbitrageur keeps the row's pools at the reference between
    /// scenarios. Required beside a pool: a pool's writer is stated.
    #[serde(default)]
    pub arbitrage: Option<bool>,
}

/// One pool address or several.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum PoolList {
    One(Address),
    Many(Vec<Address>),
}

impl PoolList {
    #[must_use]
    pub fn addresses(&self) -> Vec<Address> {
        match self {
            PoolList::One(pool) => vec![*pool],
            PoolList::Many(pools) => pools.clone(),
        }
    }
}

/// One declared pool, resolved from its asset row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenarioPool {
    /// The chain it is on (`1`, `999`).
    pub chain: String,
    /// The asset row's name (`WHYPE`).
    pub asset: String,
    pub pool: Address,
    /// The asset's token in the pool (the price is quoted per one of these).
    pub base: Address,
    /// The venue market the pool is held to (the row's venue and its first
    /// market).
    pub reference: VenueMarket,
    /// Whether the arbitrageur keeps it.
    pub arbitrage: bool,
}

/// One market on one venue: where a reference price is read.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VenueMarket {
    /// The venue unit's name.
    pub venue: String,
    /// The market, as the venue names it (`ETH`, `@166`, `xyz:SOXL`).
    pub market: String,
}

impl std::fmt::Display for VenueMarket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} on {}", self.market, self.venue)
    }
}

impl ScenarioTable {
    /// Read and validate the table.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let src = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::parse(&src, &path.display().to_string())
    }

    /// Parse and validate the table's text (`what` names it in an error).
    pub fn parse(src: &str, what: &str) -> Result<Self, ConfigError> {
        let table: Self = toml::from_str(src).map_err(|source| ConfigError::Parse {
            what: what.to_string(),
            source,
        })?;
        let issues = table.issues();
        if issues.is_empty() {
            Ok(table)
        } else {
            Err(ConfigError::Invalid { issues })
        }
    }

    /// The chains that carry at least one declared pool, with their rows.
    #[must_use]
    pub fn pool_chains(&self) -> Vec<(&str, &ScenarioChain)> {
        SCENARIO_POOL_CHAINS
            .iter()
            .filter(|id| !self.pools_on(id).is_empty())
            .filter_map(|id| Some((*id, self.chain.get(*id)?)))
            .collect()
    }

    /// Every declared pool on every chain, by chain then row name. Rows the
    /// validation refused never reach a caller, so each field is present.
    #[must_use]
    pub fn pools(&self) -> Vec<ScenarioPool> {
        SCENARIO_POOL_CHAINS.iter().flat_map(|id| self.pools_on(id)).collect()
    }

    /// The pools declared on `chain`.
    #[must_use]
    pub fn pools_on(&self, chain: &str) -> Vec<ScenarioPool> {
        let mut pools = Vec::new();
        for (name, row) in &self.asset {
            let (Some(list), Some(base), Some(reference), Some(arbitrage)) =
                (row.pools(chain), row.token(chain), row.reference(), row.arbitrage)
            else {
                continue;
            };
            pools.extend(list.addresses().into_iter().map(|pool| ScenarioPool {
                chain: chain.to_string(),
                asset: name.clone(),
                pool,
                base,
                reference: reference.clone(),
                arbitrage,
            }));
        }
        pools
    }

    /// Each row's token on `chain` with the market it is held to: the
    /// reference of a pool's quote token when that token is a row's own.
    #[must_use]
    pub fn references_on(&self, chain: &str) -> BTreeMap<Address, VenueMarket> {
        self.asset
            .values()
            .filter_map(|row| Some((row.token(chain)?, row.reference()?)))
            .collect()
    }

    /// Everything wrong with the table, one line each.
    fn issues(&self) -> Vec<String> {
        let mut issues = Vec::new();
        for chain in SCENARIO_POOL_CHAINS {
            let mut seen = BTreeSet::new();
            for (name, row) in &self.asset {
                row.issues(name, chain, &mut issues);
                for pool in row.pools(chain).map(PoolList::addresses).unwrap_or_default() {
                    if !seen.insert(pool) {
                        issues.push(format!(
                            "[asset.{name}] pool_{chain} {pool} is named twice (one pool, one row)"
                        ));
                    }
                }
            }
            if !seen.is_empty() && !self.chain.contains_key(chain) {
                issues.push(format!(
                    "a row names a pool_{chain} but there is no [chain.{chain}] (the router, the quoter and the arbitrageur a pool move needs)"
                ));
            }
        }
        for (id, chain) in &self.chain {
            chain.arbitrageur.issues(id, &mut issues);
        }
        if let Some(release) = self.release {
            if release.ramp_steps == 0 || release.ramp_secs < u64::from(release.ramp_steps) {
                issues.push(format!(
                    "[release] needs at least one step and a second a step (ramp_steps {}, ramp_secs {})",
                    release.ramp_steps, release.ramp_secs
                ));
            }
        }
        issues
    }
}

impl ScenarioAsset {
    /// The venue market a pool of this asset is held to.
    fn reference(&self) -> Option<VenueMarket> {
        Some(VenueMarket {
            venue: self.venue.clone()?,
            market: self.markets.as_deref()?.split_whitespace().next()?.to_string(),
        })
    }

    /// The row's pools on `chain`.
    fn pools(&self, chain: &str) -> Option<&PoolList> {
        match chain {
            "1" => self.pool_1.as_ref(),
            "999" => self.pool_999.as_ref(),
            _ => None,
        }
    }

    /// The row's token on `chain`.
    fn token(&self, chain: &str) -> Option<Address> {
        match chain {
            "1" => self.token_1,
            "999" => self.token_999,
            _ => None,
        }
    }

    fn issues(&self, name: &str, chain: &str, issues: &mut Vec<String>) {
        if chain == "999" && self.venue.is_some() != self.markets.is_some() {
            issues.push(format!(
                "[asset.{name}] names a venue without its markets or markets without their venue (both, or neither)"
            ));
        }
        let any_pool = SCENARIO_POOL_CHAINS.iter().any(|id| self.pools(id).is_some());
        if self.pools(chain).is_none() {
            if self.arbitrage.is_some() && !any_pool && chain == "999" {
                issues.push(format!("[asset.{name}] carries arbitrage without a pool"));
            }
            return;
        }
        if self.token(chain).is_none() {
            issues.push(format!(
                "[asset.{name}] names a pool_{chain} without token_{chain} (which of the pool's tokens is the asset)"
            ));
        }
        if self.reference().is_none() {
            issues.push(format!(
                "[asset.{name}] names a pool_{chain} without a venue market (the price the pool is held to)"
            ));
        }
        if self.arbitrage.is_none() {
            issues.push(format!(
                "[asset.{name}] names a pool_{chain} without `arbitrage = true|false` (a pool's writer is stated, never implied)"
            ));
        }
    }
}

impl ScenarioArbitrageur {
    fn issues(&self, chain: &str, issues: &mut Vec<String>) {
        if self.interval_ms == 0 {
            issues.push(format!(
                "[chain.{chain}.arbitrageur] interval_ms is 0 (a pass needs a cadence)"
            ));
        }
        if self.max_step_bps == 0 || self.max_step_bps > 10_000 {
            issues.push(format!(
                "[chain.{chain}.arbitrageur] max_step_bps must be in 1..=10000 (a swap moves the price by at most this)"
            ));
        }
        if self.max_swaps_per_pass == 0 {
            issues.push(format!(
                "[chain.{chain}.arbitrageur] max_swaps_per_pass is 0 (a pass could never move a pool)"
            ));
        }
        if self.gas_stipend_wei.is_zero() {
            issues.push(format!(
                "[chain.{chain}.arbitrageur] gas_stipend_wei is 0 (the account pays gas for every pool move)"
            ));
        }
        let mut seen = BTreeSet::new();
        for row in &self.stock {
            if !seen.insert(row.token) {
                issues.push(format!(
                    "[chain.{chain}.arbitrageur] stock names {} twice",
                    row.token
                ));
            }
            if row.amount == 0 {
                issues.push(format!(
                    "[chain.{chain}.arbitrageur] stock of {} is 0 (omit the row instead)",
                    row.token
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHAIN: &str = r#"
[chain.999]
swap_router = "0x6D99e7f6747AF2cDbB5164b6DD50e40D4fDe1e77"
swap_quoter = "0x03A918028f22D9E1473B7959C927AD7425A45C7C"

[chain.999.arbitrageur]
account = "0x00000000000000000000000000000000005ce0a1"
interval_ms = 2000
gas_stipend_wei = "1000000000000000000"

[[chain.999.arbitrageur.stock]]
token = "0xb88339CB7199b77E23DB6E890353E22632Ba630f"
amount = 1000000
"#;

    fn issues_of(src: &str) -> String {
        match ScenarioTable::parse(src, "test") {
            Err(ConfigError::Invalid { issues }) => issues.join("\n"),
            other => panic!("expected an invalid table, got {other:?}"),
        }
    }

    /// The tracked table is the one the simulator mounts: it must load, and
    /// every pool the consumer sells through must be kept, on both chains:
    /// chain 1's USDC/WETH (the measured 1,709-against-1,396 defect),
    /// WBTC/USDC (its WBTC sale) and WBTC/WETH, and chain 999's USDT0/USDC
    /// and WHYPE/USDC. Each chain stocks every token its pools trade.
    #[test]
    fn the_tracked_table_keeps_every_pool_on_both_chains() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/scenario.toml");
        let table = ScenarioTable::load(&path).expect("config/scenario.toml loads");
        let pools = table.pools();
        let kept: Vec<(&str, String, &str, &str, bool)> = pools
            .iter()
            .map(|p| (p.chain.as_str(), p.pool.to_string(), p.asset.as_str(), p.reference.market.as_str(), p.arbitrage))
            .collect();
        let row = |chain, pool: &str, asset, reference| (chain, pool.to_string(), asset, reference, true);
        assert_eq!(
            kept,
            vec![
                row("1", "0xCBCdF9626bC03E24f779434178A73a0B4bad62eD", "WBTC", "BTC"),
                row("1", "0x99ac8cA7087fA4A2A1FB6357269965A2014ABc35", "WBTC", "BTC"),
                row("1", "0x88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640", "WETH", "ETH"),
                row("999", "0x55443b2A8Ee28dc35172d9e7D8982b4282415356", "USDT", "@166"),
                row("999", "0xe712D505572b3f84C1B4deB99E1BeAb9dd0E23c9", "WHYPE", "HYPE"),
            ]
        );
        for (id, stock) in [("1", 3), ("999", 3)] {
            let stocked: BTreeSet<Address> = table.chain[id].arbitrageur.stock.iter().map(|s| s.token).collect();
            for pool in table.pools_on(id) {
                assert!(stocked.contains(&pool.base), "{} has no stock row on chain {id}", pool.asset);
            }
            assert_eq!(stocked.len(), stock, "chain {id}: each asset and its quote token");
        }
        let references = table.references_on("1");
        let markets: Vec<&str> = references.values().map(|r| r.market.as_str()).collect();
        assert_eq!(markets, vec!["BTC", "ETH"], "WETH quotes WBTC/WETH at ETH");
        assert!(pools.iter().all(|p| p.reference.venue == "hyperliquid"), "every tracked pool names its venue");
    }

    /// The 25 cross-margin HIP-3 perps Lighter mirrors have a scenario row
    /// each, so `make price` and `make price-reset` hold them on every venue
    /// that lists them: the 16 xyz prints with their chain-999 feed, the six
    /// xyz oracle-priced markets without one, and io's OAI, NBIS and EWY. The
    /// row names the canonical underlying; its reference market is
    /// Hyperliquid's `dex:COIN` spelling. The seven underlyings io lists on
    /// xyz's canonical instruments name both dex markets, so one asset-wide
    /// move holds every venue market on that one underlying together.
    #[test]
    #[allow(clippy::too_many_lines)] // the table of 25 mirrored rows is the law's data
    fn the_tracked_table_names_every_hip3_mirror_asset() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/scenario.toml");
        let table = ScenarioTable::load(&path).expect("config/scenario.toml loads");
        let mirrored = [
            ("XYZ100", "xyz:XYZ100", true),
            ("TSLA", "xyz:TSLA", true),
            ("NVDA", "xyz:NVDA", true),
            ("GOLD", "xyz:GOLD", true),
            ("INTC", "xyz:INTC", true),
            ("META", "xyz:META", true),
            ("AAPL", "xyz:AAPL", true),
            ("MSFT", "xyz:MSFT", true),
            ("GOOGL", "xyz:GOOGL", true),
            ("AMZN", "xyz:AMZN", true),
            ("MU", "xyz:MU", true),
            ("SNDK", "xyz:SNDK", false),
            ("CRCL", "xyz:CRCL", false),
            ("SKHX", "xyz:SKHX", false),
            ("SILVER", "xyz:SILVER", true),
            ("CL", "xyz:CL", true),
            ("BRENTOIL", "xyz:BRENTOIL", true),
            ("SP500", "xyz:SP500", true),
            ("DRAM", "xyz:DRAM", false),
            ("SPCX", "xyz:SPCX", false),
            ("SKHY", "xyz:SKHY", false),
            ("ANT", "xyz:ANT", true),
            ("OAI", "io:OAI", false),
            ("NBIS", "io:NBIS", false),
            ("EWY", "io:EWY", false),
        ];
        for (name, market, printed) in mirrored {
            let row = table.asset.get(name).unwrap_or_else(|| panic!("[asset.{name}] is missing"));
            assert_eq!(
                row.reference(),
                Some(VenueMarket { venue: "hyperliquid".into(), market: market.into() }),
                "{name}"
            );
            assert_eq!(row.feed_999.as_deref(), printed.then_some(market), "{name}");
            assert!(row.pool_1.is_none() && row.pool_999.is_none(), "{name} carries no pool");
        }
        for (name, second) in [
            ("NVDA", "io:NVDA"),
            ("SNDK", "io:SNDK"),
            ("SKHX", "io:SKHX"),
            ("DRAM", "io:DRAM"),
            ("AAPL", "io:AAPL"),
            ("GOOGL", "io:GOOGL"),
            ("MU", "io:MU"),
        ] {
            let row = table.asset.get(name).expect("the shared underlying's row");
            let markets: Vec<&str> = row.markets.as_deref().expect("its markets").split_whitespace().collect();
            let xyz = format!("xyz:{name}");
            assert_eq!(markets, [xyz.as_str(), second], "{name} moves both Hyperliquid dex markets on it");
        }
        let engine: toml::Value = toml::from_str(
            &std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/units/hyperevm/unit.toml"))
                .expect("the HyperEVM unit"),
        )
        .expect("the HyperEVM unit parses");
        let prints: BTreeSet<&str> = engine["engine"]["prints"]
            .as_array()
            .expect("the unit's prints")
            .iter()
            .map(|row| row["name"].as_str().expect("a print name"))
            .collect();
        let print_rows: BTreeSet<&str> =
            mirrored.iter().filter(|(_, _, printed)| *printed).map(|(_, market, _)| *market).collect();
        assert_eq!(print_rows, prints, "every chain-999 print has a scenario row and every printed row a feed");
    }

    /// A pool's writer is stated: a row that names a pool and says nothing
    /// about `arbitrage` is refused, so "ambient" cannot be written down.
    #[test]
    fn a_pool_row_must_state_its_writer_its_reference_and_its_token() {
        let src = format!(
            "{CHAIN}\n[asset.WHYPE]\npool_999 = \"0xe712D505572b3f84C1B4deB99E1BeAb9dd0E23c9\"\n"
        );
        let issues = issues_of(&src);
        assert!(issues.contains("without token_999"), "{issues}");
        assert!(issues.contains("without a venue market"), "{issues}");
        assert!(issues.contains("without `arbitrage = true|false`"), "{issues}");
    }

    #[test]
    fn a_pool_without_its_chain_rows_is_refused() {
        let src = r#"
[asset.WHYPE]
venue = "alpha"
markets = "HYPE @107"
pool_999 = "0xe712D505572b3f84C1B4deB99E1BeAb9dd0E23c9"
token_999 = "0x5555555555555555555555555555555555555555"
arbitrage = true
"#;
        assert!(issues_of(src).contains("there is no [chain.999]"));
    }

    #[test]
    fn one_pool_has_one_row_and_one_token_one_stock() {
        let row = |name: &str| {
            format!(
                "[asset.{name}]\nvenue = \"alpha\"\nmarkets = \"HYPE\"\npool_999 = \"0xe712D505572b3f84C1B4deB99E1BeAb9dd0E23c9\"\ntoken_999 = \"0x5555555555555555555555555555555555555555\"\narbitrage = false\n"
            )
        };
        let twice = format!(
            "{CHAIN}\n[[chain.999.arbitrageur.stock]]\ntoken = \"0xb88339CB7199b77E23DB6E890353E22632Ba630f\"\namount = 5\n\n{}\n{}",
            row("A"),
            row("B")
        );
        let issues = issues_of(&twice);
        assert!(issues.contains("is named twice"), "{issues}");
        assert!(issues.contains("twice"), "{issues}");
    }

    /// An asset with no pool (a feed-only row) carries no pool keys, and an
    /// unknown key is an error rather than a silently ignored typo.
    #[test]
    fn feed_only_rows_load_and_unknown_keys_do_not() {
        let ok = format!("{CHAIN}\n[asset.USDC]\nfeed_1 = \"USDC/USD (guard)\"\nfeed_999 = \"USDC/USD\"\n");
        let table = ScenarioTable::parse(&ok, "test").expect("a feed-only row loads");
        assert!(table.pools().is_empty());
        let typo = format!("{CHAIN}\n[asset.USDC]\nfeed_999 = \"USDC/USD\"\narbitrate = true\n");
        assert!(matches!(
            ScenarioTable::parse(&typo, "test"),
            Err(ConfigError::Parse { .. })
        ));
        let stray = format!("{CHAIN}\n[asset.USDC]\nfeed_999 = \"USDC/USD\"\narbitrage = true\n");
        assert!(issues_of(&stray).contains("arbitrage without a pool"));
    }

    /// The reference is the row's venue and its first market (the same rule
    /// the scenario verb and the attestation use); a venue without markets,
    /// or markets without their venue, is refused.
    #[test]
    fn the_reference_is_the_rows_venue_and_its_first_market() {
        let src = format!(
            "{CHAIN}\n[asset.WHYPE]\nvenue = \"alpha\"\nmarkets = \"HYPE @107\"\npool_999 = \"0xe712D505572b3f84C1B4deB99E1BeAb9dd0E23c9\"\ntoken_999 = \"0x5555555555555555555555555555555555555555\"\narbitrage = false\n"
        );
        let table = ScenarioTable::parse(&src, "test").expect("loads");
        let pools = table.pools();
        assert_eq!(pools.len(), 1);
        assert_eq!(pools[0].reference, VenueMarket { venue: "alpha".into(), market: "HYPE".into() });
        assert!(!pools[0].arbitrage);
        let orphan = format!("{CHAIN}\n[asset.GOLD]\nmarkets = \"xyz:GOLD\"\n");
        assert!(issues_of(&orphan).contains("both, or neither"));
    }
}
