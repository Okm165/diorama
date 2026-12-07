//! The venue protocols: the closed set of wire adapters a `[venue.<name>]`
//! row may name (`protocol = "..."`), and each one's parameters (the row's
//! `adapter` table). This is the one place the configuration names a
//! concrete venue protocol; every other section is protocol-neutral, and a
//! venue's own code lives in its adapter crate.
//!
//! A further protocol is a variant here, its parameter shape beside the others,
//! and its adapter crate.
use alloy_primitives::{Address, U256};
use serde::{Deserialize, Serialize};

/// The wire protocol a venue row speaks: the adapter that serves it.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Hyperliquid,
    Lighter,
}

impl Protocol {
    /// The protocol's own parameters, checked against its shape: an unknown
    /// or missing key is a load error naming the row.
    pub(crate) fn check(self, row: &crate::VenueRow, name: &str) -> Result<(), String> {
        match self {
            Protocol::Hyperliquid => row.adapter::<HyperliquidParams>(name).map(drop),
            Protocol::Lighter => row.adapter::<LighterParams>(name).map(drop),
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
    /// Resting orders asked per book side (`orderBookOrders` `limit`, at
    /// most 250).
    pub book_depth: u32,
    /// The notional the funding premium's impact prices are taken at, in
    /// USD (Lighter's docs do not give theirs: a deployment value).
    pub impact_notional_usd: u64,
    /// The `ZkLighter` proxy on the gateway chain.
    pub zklighter: Address,
    /// How long a secure withdrawal waits for its L1 batch before it is
    /// claimable (minutes on the mirror; hours on mainnet).
    pub batch_interval_secs: u64,
    /// The LLP's account index (mainnet: 281474976710654, "Lighter Liquidity
    /// Provider (LLP)").
    pub llp_account_index: u64,
    /// The collateral the LLP is seeded with the first time the venue runs,
    /// in USDC: it takes positions over only while it keeps its initial
    /// margin, so an empty LLP would refuse every takeover.
    pub llp_collateral_usd: u64,
    /// How an empty book side is seeded around each followed market's mark.
    pub book_seed: BookSeed,
}

/// The two-sided book a venue serves when its source sends one side (or none).
/// The best level sits `best_bps` from the mark, each next one `step_bps`
/// further, `levels` a side, each `size_usd / px`. Every followed market uses
/// its own mark, so one rule covers them all.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BookSeed {
    /// The best seeded level's distance from the mark, in basis points.
    pub best_bps: u32,
    /// The distance between consecutive seeded levels, in basis points.
    pub step_bps: u32,
    /// The seeded levels per side.
    pub levels: u32,
    /// Each seeded level's notional, in USD.
    pub size_usd: u64,
}
