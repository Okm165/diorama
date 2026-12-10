//! The order lane's shared rules: size, tick/lot, the freshness window, the
//! trigger side, and the venue's own minimum, oracle band and max order value
//! (its [`OrderRules`]) — the refusals every door answers with (the walk, the
//! resting paths, `/exchange`, the CoreWriter). Exercised through the lane's
//! tests (order.rs).
use crate::instrument::Registry;
use crate::rules::{MaxValue, OrderRules};
use super::order::{bbo, Order, Tif, Tpsl, Trigger};
use crate::error::Refusal;
use crate::{Error, Result};
use crate::book::BookAge;
use crate::market::Market;
use rust_decimal::Decimal;

/// The shared order validations — size, tick/lot, the venue's order rules,
/// and the freshness window — used by the walk and every resting path.
/// `position_szi` is the account's current signed position on the order's
/// coin (`None` when the account is unknown or flat). Only the minimum-value
/// exception reads it: a reduce-only order that closes the position is exempt.
pub fn validate_order(
    feed: &dyn Market,
    meta: Option<&Registry>,
    orders: &OrderRules,
    req: &Order,
    position_szi: Option<Decimal>,
) -> Result<()> {
    // An unknown coin is a permanent refusal, not a warming one: the meta is
    // the venue's served universe, so a name it does not carry can never warm
    // up. Without this the order fell through to the book lookup and read as
    // `503 warming up` (measured) — a transient shape that invites infinite
    // retries. A *configured* market with no served data keeps the warming
    // shape: the two faults stay distinct, like the l2Book read's 200-null.
    if let Some(meta) = meta {
        if meta.instrument(&req.coin).is_none() {
            return Err(Error::NotFound {
                what: format!("coin `{}` is not in the venue's meta", req.coin),
            });
        }
    }
    if req.size <= Decimal::ZERO {
        return Err(Error::bad_request("order size must be > 0"));
    }
    // A resting or post-only order needs its own price: the venue never walks
    // a Gtc/Alo as a market order (it would fill instead of rest).
    if req.limit_px.is_none() && req.trigger.is_none() && req.tif != Tif::Ioc {
        return Err(Error::bad_request("Order has invalid price."));
    }
    // The docs (delisting): "When an asset is delisted, all positions are
    // settled and open orders are cancelled ... After settlement, no new
    // orders will be accepted." (The settlement itself is the sim's
    // `settle_delisted` pass.)
    if meta
        .and_then(|m| m.instrument(&req.coin))
        .is_some_and(|a| a.delisted)
    {
        return Err(Error::bad_request(
            "After settlement, no new orders will be accepted.",
        ));
    }
    validate_tick_lot(meta, req)?;
    validate_min_notional(feed, orders.minimum, req, position_szi)?;
    validate_price_band(feed, orders.oracle_band, req)?;
    validate_order_value(feed, meta, orders.max_value, req)?;
    // The freshness discipline (stale ≠ absent): a live-sourced book older
    // than the shared window is not tradable — the fill would price off a
    // snapshot the venue has already left. A scripted book is the scenario's
    // present and never stale.
    if let BookAge::Stale(age) = feed.book_age(&req.coin, feed.now_ms(), crate::plane::PricePlane::MAX_STALE_MS)
    {
        tracing::warn!(coin = %req.coin, age_ms = age, "order refused: stale book");
        return Err(Error::bad_request(format!(
            "the {} book is stale ({age} ms since the last live update); trading on stale data is refused",
            req.coin
        )));
    }
    Ok(())
}

/// The venue's price band: a limit farther than `band` of the oracle from it
/// is rejected (a pre-validation class error upstream; here it rides the
/// order's own status with the same string). No band, no check.
pub fn validate_price_band(feed: &dyn Market, band: Option<Decimal>, req: &Order) -> Result<()> {
    let (Some(px), Some(share)) = (req.limit_px, band) else {
        return Ok(());
    };
    let Some(oracle) = feed.oracle(&req.coin) else {
        return Ok(());
    };
    if oracle <= Decimal::ZERO {
        return Ok(());
    }
    let distance = (px - oracle).abs();
    let band = super::account::mul(oracle, share, "oracle band")?;
    if distance > band {
        return Err(Error::refused(Refusal::OracleBand, "Order price too far from oracle"));
    }
    Ok(())
}

/// The venue's max order value by the asset's max leverage (`max`: the
/// venue's tiers; no tiers, no cap). The venue's exact string is not pinned —
/// this names our rule until a live probe pins theirs (docs/INTEGRATION.md).
pub fn validate_order_value(
    feed: &dyn Market,
    meta: Option<&Registry>,
    max: Option<MaxValue>,
    req: &Order,
) -> Result<()> {
    let (Some(asset), Some(max)) = (meta.and_then(|m| m.instrument(&req.coin)), max) else {
        return Ok(());
    };
    let Some(cap) = max.cap(asset.max_leverage, req.limit_px.is_some())? else {
        return Ok(());
    };
    let Some(px) = req
        .limit_px
        .or_else(|| req.trigger.map(|t| t.trigger_px))
        .or_else(|| feed.mark(&req.coin))
    else {
        return Ok(()); // no reference price yet: the feed is warming
    };
    let value = super::account::mul(req.size, px, "order value")?;
    if value > cap {
        return Err(Error::bad_request(format!(
            "Order value {value} exceeds the maximum {cap} for this asset's leverage"
        )));
    }
    Ok(())
}

/// The venue's `MAX_DECIMALS` for a perp price (the venue's docs, "Tick and
/// lot size"): at most `MAX_DECIMALS − szDecimals` decimals.
pub const PERP_MAX_DECIMALS: u32 = 6;
/// The same bound for a spot price.
pub const SPOT_MAX_DECIMALS: u32 = 8;

/// The venue's tick/lot rules (the venue's docs): a size carries at most
/// the asset's `szDecimals` decimals; a price at most 5 significant figures
/// and at most `6 − szDecimals` decimals (an integer price is always valid).
/// A market that lists its own price decimals holds a price to those alone.
pub fn validate_tick_lot(meta: Option<&Registry>, req: &Order) -> Result<()> {
    let Some(asset) = meta.and_then(|m| m.instrument(&req.coin)) else {
        return Ok(());
    };
    let sz_dec = u32::from(asset.sz_decimals);
    // The value's decimals, not its representation's: 46992.70 and 46992.7
    // are one price (a division can leave trailing zeros in the scale).
    if req.size.normalize().scale() > sz_dec {
        return Err(Error::bad_request(format!(
            "size {} has more than {sz_dec} decimals ({}'s szDecimals)",
            req.size, req.coin
        )));
    }
    let Some(px) = req.limit_px else {
        return Ok(());
    };
    match asset.price_decimals {
        Some(decimals) if px.normalize().scale() > u32::from(decimals) => {
            tracing::warn!(coin = %req.coin, price = %px, decimals, "order refused: tick size");
            Err(Error::refused(Refusal::Tick, "Price must be divisible by tick size."))
        }
        Some(_) => Ok(()),
        None => validate_price(&req.coin, px, sz_dec, PERP_MAX_DECIMALS),
    }
}

/// The valid perp limit nearest `px` on the side that only improves the
/// order for its sender: up for a sell (`up`), down for a buy. The ladder's
/// zero-price close is sent at it, so a fill is never worse than the zero
/// price. A coin the registry does not list keeps `px`.
pub fn round_to_tick(meta: Option<&Registry>, coin: &str, px: Decimal, up: bool) -> Decimal {
    let Some(asset) = meta.and_then(|m| m.instrument(coin)) else {
        return px;
    };
    let decimals = asset.price_decimals.map_or_else(
        || {
            let by_tick = PERP_MAX_DECIMALS.saturating_sub(u32::from(asset.sz_decimals));
            let integer = px.trunc();
            let digits = if integer.is_zero() { 0 } else { significant_digits(integer) };
            by_tick.min(5u32.saturating_sub(digits))
        },
        u32::from,
    );
    let strategy = if up {
        rust_decimal::RoundingStrategy::AwayFromZero
    } else {
        rust_decimal::RoundingStrategy::ToZero
    };
    px.round_dp_with_strategy(decimals, strategy)
}

/// The venue's price rule, one body for both lanes: at most 5 significant
/// figures and at most `max_decimals − szDecimals` decimals (`max_decimals`
/// is 6 for a perp, 8 for a spot pair); an integer price is always valid. An
/// order that breaks it is refused by the venue, and one sent through
/// CoreWriter is dropped without a revert — so a lane that skips this rule
/// fills an order the real venue never sees.
pub fn validate_price(
    coin: &str,
    px: Decimal,
    sz_decimals: u32,
    max_decimals: u32,
) -> Result<()> {
    if px.fract().is_zero() {
        return Ok(()); // an integer price is always valid
    }
    let max_dec = max_decimals.saturating_sub(sz_decimals);
    if px.normalize().scale() > max_dec {
        // The venue's tick-size refusal (its tick is 10^(MAX_DECIMALS − szDecimals)).
        tracing::warn!(coin = %coin, price = %px, max_dec, "order refused: tick size");
        return Err(Error::refused(Refusal::Tick, "Price must be divisible by tick size."));
    }
    if significant_digits(px) > 5 {
        tracing::warn!(coin = %coin, price = %px, "order refused: significant figures");
        return Err(Error::refused(
            Refusal::Tick,
            "Order price has more than 5 significant figures.",
        ));
    }
    Ok(())
}

/// The venue's trigger direction rule (docs, stated for the stop/take
/// market orders): for a buy, a *stop*'s trigger sits above the mid and a
/// *take*'s below; for a sell, the reverse — a mis-sided trigger would fire
/// immediately. The mid is the served book's `(best bid + best ask) / 2`; a
/// missing or one-sided book skips the check (the feed is warming).
pub fn validate_trigger_side(
    feed: &dyn Market,
    req: &Order,
    trigger: &Trigger,
) -> Result<()> {
    let (Some(bid), Some(ask)) = (
        bbo(feed, &req.coin, crate::engine::order::Side::Buy),
        bbo(feed, &req.coin, crate::engine::order::Side::Sell),
    ) else {
        return Ok(());
    };
    let mid = super::account::div(
        super::account::add(bid, ask, "mid price")?,
        Decimal::from(2),
        "mid price",
    )?;
    use crate::engine::order::Side;
    let ok = match (req.side(), trigger.tpsl) {
        (Side::Buy, Tpsl::Sl) | (Side::Sell, Tpsl::Tp) => trigger.trigger_px > mid,
        (Side::Buy, Tpsl::Tp) | (Side::Sell, Tpsl::Sl) => trigger.trigger_px < mid,
    };
    if !ok {
        return Err(Error::refused(
            Refusal::TriggerPrice,
            "Trigger price is on the wrong side of the mid price.",
        ));
    }
    Ok(())
}

/// Whether a reduce-only order **fully closes** the account's position on the
/// coin: a sell against a long, a buy against a short, with size at least the
/// position's. The venue's own exception to the minimum (exchange docs: "an
/// order that exactly closes a position with reduce-only bypasses this
/// minimum"); without it a position worth under $10 could never be closed and
/// a dust liquidation would be refused by the book and escalate to the vault.
fn closes_position(req: &Order, position_szi: Option<Decimal>) -> bool {
    if !req.reduce_only {
        return false;
    }
    let Some(szi) = position_szi.filter(|s| !s.is_zero()) else {
        return false;
    };
    match (req.is_buy, szi.is_sign_negative()) {
        (false, false) => req.size >= szi,
        (true, true) => req.size >= -szi,
        _ => false,
    }
}

/// The venue's minimum order value: a perp order's notional (size × the
/// limit, else the mark) is at least `minimum`. The refusal is the venue's
/// own string from the exchange docs' error sample ("Order must have minimum
/// value of $10."), so a client matching on it sees the real message. A
/// reduce-only order that fully closes the position is exempt (see
/// [`closes_position`]). No minimum, no check.
pub fn validate_min_notional(
    feed: &dyn Market,
    minimum: Option<Decimal>,
    req: &Order,
    position_szi: Option<Decimal>,
) -> Result<()> {
    let Some(minimum) = minimum else {
        return Ok(());
    };
    if closes_position(req, position_szi) {
        return Ok(());
    }
    let notional = if let Some(px) = req.limit_px {
        super::account::mul(req.size, px, "order notional")?
    } else {
        let mark = feed.mark(&req.coin).ok_or(Error::Warming)?;
        super::account::mul(req.size, mark, "order notional")?
    };
    if notional < minimum {
        return Err(Error::refused(Refusal::BelowMinimum, format!(
            "Order must have minimum value of ${minimum}."
        )));
    }
    Ok(())
}

/// A price's significant digits (trailing zeros are not significant —
/// `normalize` strips them).
fn significant_digits(px: Decimal) -> u32 {
    let mut m = px.normalize().mantissa().unsigned_abs();
    let mut n = 0;
    while m > 0 {
        n += 1;
        m /= 10;
    }
    n
}
