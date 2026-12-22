//! The venue protocols: the closed set of wire adapters a venue unit's
//! `[venue]` may name (`protocol = "..."`), and each one's parameters (its
//! `adapter` table). This is the one place the configuration names a
//! concrete venue protocol; every other section is protocol-neutral, and a
//! venue's own code lives in its adapter crate.
//!
//! A further protocol is a variant here, its parameter shape beside the others,
//! and its adapter crate.
use alloy_primitives::{Address, U256};
use serde::{Deserialize, Serialize};

/// The wire protocol a venue speaks: the adapter that serves it.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Hyperliquid,
    Lighter,
}

impl Protocol {
    /// The protocol's own parameters, checked against its shape: an unknown
    /// or missing key is a load error naming the venue.
    pub(crate) fn check(self, row: &crate::VenueSection, name: &str) -> Result<(), String> {
        match self {
            Protocol::Hyperliquid => row.adapter::<HyperliquidParams>(name).map(drop),
            Protocol::Lighter => {
                let params: LighterParams = row.adapter(name)?;
                params.check_aliases().map_err(|why| format!("venue `{name}` adapter (\"lighter\"): {why}"))
            }
        }
    }
}

/// `protocol = "hyperliquid"`: HyperCore's parameters.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HyperliquidParams {
    /// The devnet gas stipend written to the Core<->EVM system address when it
    /// has no native balance (the real chain's system txs pay no gas; the
    /// fork's do), in wei.
    pub system_gas_stipend_wei: U256,
}

/// `protocol = "lighter"`: Lighter's parameters.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LighterParams {
    /// The chain id transactions are signed for (Lighter mainnet: 304).
    pub chain_id: u32,
    /// The levels a side the served book keeps: the top of the venue's
    /// `order_book` stream, and the `limit` of an `orderBookOrders` resync
    /// (at most 250), so a streamed and a resynced book are the same depth.
    pub book_depth: u32,
    /// The `ZkLighter` proxy on the gateway chain.
    pub zklighter: Address,
    /// How long a secure withdrawal waits before it is claimable on L1 while
    /// the real venue's own `withdrawalDelay` has never been read: a value the
    /// venue served (recorded), never a shorter one. Once the venue's value
    /// is read it is the one in force, and it is kept across restarts.
    pub withdrawal_delay_secs: u64,
    /// The LLP's account index (mainnet: 281474976710654, "Lighter Liquidity
    /// Provider (LLP)").
    pub llp_account_index: u64,
    /// The collateral the LLP is seeded with the first time the venue runs,
    /// in USDC: it takes positions over only while it keeps its initial
    /// margin, so an empty LLP would refuse every takeover.
    pub llp_collateral_usd: u64,
    /// Canonical market names to Lighter's native symbols where the two
    /// differ (DALOC's `XYZ100` is Lighter's `US100`, `xyz:GOLD` resolves as
    /// `GOLD` to `XAU`, and so on). Keys are bare names after any builder-dex
    /// `dex:` prefix is stripped; a name Lighter already lists is never
    /// rewritten, so a native symbol keeps precedence. The adapter's own
    /// deployment table rather than a compiled list, so a listing rename is a
    /// row and not a rebuild.
    #[serde(default)]
    pub aliases: std::collections::BTreeMap<String, String>,
    /// The venue's published per-IP limits for an unauthenticated client
    /// (`[venue.adapter.limits]`): the one source for the meter the mirror
    /// spends its upstream reads from and for what it enforces on its own
    /// clients. Required: a unit without them does not boot.
    pub limits: VenueLimits,
}

/// A venue's published per-IP limits (`diorama_market::meter::UpstreamLimits`,
/// field for field), as its unit states them with the source and the date read.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct VenueLimits {
    /// REST requests (or weight) a rolling minute.
    pub rest_per_minute: u64,
    /// Websocket connections open at once.
    pub ws_connections: u32,
    /// New websocket connections a rolling minute (0: none stated; the venue
    /// charges a connection as a REST request instead).
    pub ws_connects_per_minute: u32,
    /// Websocket subscriptions held at once.
    pub ws_subscriptions: u32,
    /// Client messages a rolling minute, across every connection.
    pub ws_messages_per_minute: u32,
}

impl LighterParams {
    /// The alias table is one-step, bare names: a source or target is not
    /// empty, neither carries a dex prefix (resolution strips the prefix
    /// before matching, so a prefixed key would never be consulted), a source
    /// is not its own target, and no target is itself a source (a chain or
    /// cycle would resolve to a name the listing never holds). Pure.
    pub fn check_aliases(&self) -> Result<(), String> {
        for (external, native) in &self.aliases {
            if external.is_empty() || native.is_empty() {
                return Err(format!("alias `{external}` -> `{native}` has an empty name"));
            }
            if external.contains(':') || native.contains(':') {
                return Err(format!(
                    "alias `{external}` -> `{native}` carries a dex prefix; aliases map bare canonical names to Lighter's native symbols"
                ));
            }
            if external == native {
                return Err(format!("alias `{external}` maps to itself"));
            }
            if self.aliases.contains_key(native) {
                return Err(format!(
                    "alias `{external}` -> `{native}` targets another alias; aliases resolve in one step"
                ));
            }
        }
        Ok(())
    }
}
