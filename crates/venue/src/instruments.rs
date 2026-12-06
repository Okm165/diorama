//! Hyperliquid's listing read as the market core's instruments: a dex's
//! `meta` (its universe, its margin tables, its collateral token) becomes a
//! [`Registry`]. The flags keep the venue's documented meaning: `marginMode`
//! `strictIsolated` / `noCross`, and the deprecated `onlyIsolated` (docs: it
//! "means either strictIsolated or noCross"; read as strict only when the
//! live field is absent); `growthMode: "enabled"`; `deployerFeeScale` as
//! decimal text.
use crate::wire::{AssetInfo, MarginMode, Meta};
use diorama_market::instrument::{Instrument, Isolation, Registry};

/// One dex's meta as a registry.
pub(crate) fn registry(meta: &Meta) -> Registry {
    Registry {
        instruments: meta
            .universe
            .iter()
            .map(|asset| instrument(meta, asset))
            .collect(),
        collateral_token: meta.collateral_token,
    }
}

fn instrument(meta: &Meta, asset: &AssetInfo) -> Instrument {
    let margin_table = asset.margin_table_id.and_then(|id| {
        meta.margin_tables
            .iter()
            .find(|(tid, _)| *tid == id)
            .map(|(_, table)| {
                table
                    .margin_tiers
                    .iter()
                    .map(|tier| (tier.lower_bound, tier.max_leverage))
                    .collect()
            })
    });
    Instrument {
        name: asset.name.clone(),
        sz_decimals: asset.sz_decimals,
        // The venue's price rule is its significant-figure one.
        price_decimals: None,
        max_leverage: asset.max_leverage,
        margin_table,
        // Hyperliquid margins by leverage table, never by fractions.
        fractions: None,
        isolation: isolation(asset),
        delisted: asset.is_delisted.unwrap_or(false),
        deployer_scale: asset
            .deployer_fee_scale
            .as_deref()
            .and_then(|scale| scale.parse().ok()),
        growth_mode: asset.growth_mode.as_deref() == Some("enabled"),
        // The fee schedule and the deployer scale decide the rates.
        fee_rates: None,
        liquidation_fee: None,
        minimums: None,
    }
}

fn isolation(asset: &AssetInfo) -> Isolation {
    let strict = match asset.margin_mode {
        Some(MarginMode::StrictIsolated) => true,
        None => asset.only_isolated.unwrap_or(false),
        Some(_) => false,
    };
    let only = asset.only_isolated.unwrap_or(false)
        || matches!(
            asset.margin_mode,
            Some(MarginMode::StrictIsolated | MarginMode::NoCross)
        );
    if strict {
        Isolation::Strict
    } else if only {
        Isolation::IsolatedOnly
    } else {
        Isolation::Any
    }
}
