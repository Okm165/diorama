//! `account_all/{ACCOUNT_ID}`: one account's whole state on the sim's own
//! `/stream`, as Lighter serves it (<https://docs.lighter.xyz/api/websocket>,
//! "Account All", read 2026-12-22; public: no auth token). The venue's own
//! words: "Each new subscribe message returns a fresh snapshot ... Updates
//! contain changed data: `assets` may be `null` when nothing changed, and
//! daily/weekly/monthly/total trade statistics are snapshot-only fields."
//!
//! Measured on the venue (SIM, 2026-12-22 20:22Z, read-only, the LLP's
//! account 281474976710654 for 150 s: 1 snapshot, 53,106 updates): the
//! snapshot carries every key below, `positions` keyed by market id and
//! `trades` keyed by market id holding recent trades; every update carries
//! `account`, `assets` (`null` unless changed), `bo_positions`, `channel`,
//! `funding_histories`, `positions` (only the markets whose entry changed,
//! a mark move included), `shares`, `trades` (only the new ones) and
//! `type`, empty maps where nothing is new. An update is of ONE kind, never
//! mixed: a state update (positions and/or assets; 52,803 of them) carries
//! `transaction_time`, a trades update (300) does not; 294 of the 300 follow
//! a state update of the same market, so a tick sends the state first. Two
//! idle accounts holding positions (751568, 172913; 20:58Z) sent their
//! snapshot and then nothing for 30 s: no periodic frame, only changes.
//! Their 23:00Z funding (captured 22:58-23:04Z) was one funding-only update
//! each, without `transaction_time` (`funding_histories` by market id, each
//! a `PositionFunding` of the docs' shape, field for field), and no state
//! update with it. It arrived at 23:02:07Z, 127 s after the payment's own
//! `timestamp` (one hour, both accounts within 10 ms): stated, not yet
//! mirrored (one sample).
//!
//! Served from the same sources as the REST reads: the positions and assets
//! of `GET /api/v1/account`, the account's trades of `GET /api/v1/trades`
//! (`crate::trades::account_trades`) and its funding payments of
//! `GET /api/v1/positionFunding` (`render::position_funding`). Every change
//! is pushed, at the session's tick: an update is due whenever a position
//! entry, the assets, a new trade or a new funding payment differs from
//! what the subscription last sent, so a consumer that holds the pushed
//! state holds the account's.
//!
//! Stated differences (not measured): the snapshot's `trades` are the
//! account's last [`SNAPSHOT_TRADES`] (the venue's own count rule is not
//! documented); the trade statistics are rolling windows (a day, a week,
//! 30 days) of the account's fills; the snapshot's `funding_histories` is
//! empty (the venue's LLP snapshot and the docs' example both are).
use crate::venue::Venue;
use crate::wire::Trade;
use rust_decimal::prelude::ToPrimitive;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// The trades a snapshot carries (the account's newest).
pub const SNAPSHOT_TRADES: usize = 50;

const DAY_MS: u64 = 86_400_000;

/// What a subscription last sent: each market's position entry, the
/// assets, the newest trade id and the newest funding payment's time.
#[derive(Debug, Default)]
pub struct Sent {
    positions: BTreeMap<u16, Value>,
    assets: Value,
    trade_id: u64,
    funding_ms: u64,
}

/// The channel as a push names it.
#[must_use]
pub fn channel(account: u64) -> String {
    format!("account_all:{account}")
}

/// Whether the venue knows `account` (an account it holds, or the LLP).
#[must_use]
pub fn known(venue: &Venue, account: u64) -> bool {
    account == venue.settings.llp || venue.account_row(account).is_ok()
}

/// The account's positions keyed by market id and its assets keyed by asset
/// id, as `GET /api/v1/account` serves them.
fn holdings(venue: &Venue, account: u64) -> Option<(BTreeMap<u16, Value>, Value)> {
    // The LLP has no deposit row: its identity is the venue's own.
    let row = venue
        .account_row(account)
        .unwrap_or(crate::state::AccountRow { l1_address: alloy_primitives::Address::ZERO, created_at: 0 });
    let detailed = venue.detailed_account(account, row).ok()?;
    let positions = detailed
        .positions
        .iter()
        .filter_map(|p| Some((p.market_id, serde_json::to_value(p).ok()?)))
        .collect();
    let assets: Map<String, Value> = detailed
        .assets
        .iter()
        .filter_map(|a| Some((a.asset_id.to_string(), serde_json::to_value(a).ok()?)))
        .collect();
    Some((positions, Value::Object(assets)))
}

/// Trades grouped by market id, as the channel carries them.
fn by_market(trades: &[Trade]) -> Value {
    let mut grouped: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for t in trades {
        grouped.entry(t.market_id.to_string()).or_default().push(serde_json::to_value(t).unwrap_or(Value::Null));
    }
    json!(grouped)
}

/// The account's funding payments after `after_ms`, grouped by market id, and
/// the newest one's time.
fn fundings(venue: &Venue, account: u64, after_ms: u64) -> (Value, u64) {
    let listing = venue.market.listing().unwrap_or_default();
    let rows = venue
        .sim
        .user_fundings(diorama_market::id::AccountId::Index(account), after_ms.saturating_add(1))
        .unwrap_or_default();
    let mut grouped: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut newest = after_ms;
    for f in rows.iter().filter(|f| f.time > after_ms) {
        newest = newest.max(f.time);
        if let Some(listed) = listing.by_symbol(&f.coin) {
            let row = crate::render::position_funding(f, &listed.detail);
            grouped.entry(listed.detail.market_id.to_string()).or_default().push(serde_json::to_value(row).unwrap_or(Value::Null));
        }
    }
    (json!(grouped), newest)
}

/// The snapshot-only statistics: trade counts and USD volumes over a day,
/// a week, 30 days and all time, from the account's fills.
fn statistics(venue: &Venue, account: u64, now_ms: u64) -> Map<String, Value> {
    let fills = venue.sim.user_fills(diorama_market::id::AccountId::Index(account)).unwrap_or_default();
    let mut out = Map::new();
    for (name, window) in [("daily", DAY_MS), ("weekly", 7 * DAY_MS), ("monthly", 30 * DAY_MS), ("total", u64::MAX)] {
        let inside: Vec<_> = fills.iter().filter(|f| now_ms.saturating_sub(f.time) < window).collect();
        let volume: f64 = inside.iter().filter_map(|f| (f.sz * f.px).to_f64()).sum();
        out.insert(format!("{name}_trades_count"), json!(inside.len()));
        out.insert(format!("{name}_volume"), json!(volume));
    }
    out
}

/// The frames the subscription pushes at `now_ms`: the snapshot first, then
/// the updates of whatever changed (one per kind), else nothing.
#[must_use]
pub fn frames(venue: &Venue, account: u64, sent: &mut Option<Sent>, now_ms: u64) -> Vec<String> {
    if venue.market.listing().is_none() {
        return Vec::new();
    }
    let Some((positions, assets)) = holdings(venue, account) else {
        return Vec::new();
    };
    match sent {
        None => {
            let (frame, first) = snapshot(venue, account, (positions, assets), now_ms);
            *sent = Some(first);
            vec![frame]
        }
        Some(last) => update(venue, account, (positions, assets), last, now_ms),
    }
}

/// The `subscribed/account_all` frame and what it sent.
fn snapshot(venue: &Venue, account: u64, (positions, assets): (BTreeMap<u16, Value>, Value), now_ms: u64) -> (String, Sent) {
    let trades = crate::trades::account_trades(venue, account, 0);
    let recent = &trades[trades.len().saturating_sub(SNAPSHOT_TRADES)..];
    let (_, funding_ms) = fundings(venue, account, 0);
    let mut frame = statistics(venue, account, now_ms);
    frame.extend([
        ("account".into(), json!(account)),
        ("assets".into(), assets.clone()),
        ("bo_positions".into(), json!({})),
        ("channel".into(), json!(channel(account))),
        ("funding_histories".into(), json!({})),
        ("positions".into(), keyed(&positions)),
        ("shares".into(), json!([])),
        ("trades".into(), by_market(recent)),
        ("transaction_time".into(), json!(now_ms.saturating_mul(1000))),
        ("type".into(), json!("subscribed/account_all")),
    ]);
    let trade_id = trades.last().map_or(0, |t| t.trade_id);
    (Value::Object(frame).to_string(), Sent { positions, assets, trade_id, funding_ms })
}

/// The `update/account_all` frame of what changed since `last` (`None`:
/// nothing did), and `last` moved to it.
fn update(venue: &Venue, account: u64, (positions, assets): (BTreeMap<u16, Value>, Value), last: &mut Sent, now_ms: u64) -> Vec<String> {
    let mut changed: BTreeMap<u16, Value> = positions.iter().filter(|(id, p)| last.positions.get(id) != Some(p)).map(|(id, p)| (*id, p.clone())).collect();
    // A position the account no longer holds is sent once more, closed.
    for (id, was) in last.positions.iter().filter(|(id, _)| !positions.contains_key(id)) {
        changed.insert(*id, closed(was));
    }
    let trades = crate::trades::account_trades(venue, account, last.trade_id);
    let (funding, funding_ms) = fundings(venue, account, last.funding_ms);
    let assets_changed = assets != last.assets;
    let empty = json!({
        "account": account,
        "assets": Value::Null,
        "bo_positions": {},
        "channel": channel(account),
        "funding_histories": {},
        "positions": {},
        "shares": [],
        "trades": {},
        "type": "update/account_all",
    });
    // One update per kind, never mixed, the state first (see the module doc).
    let mut out = Vec::new();
    if !changed.is_empty() || assets_changed {
        let mut state = empty.clone();
        state["assets"] = if assets_changed { assets.clone() } else { Value::Null };
        state["positions"] = keyed(&changed);
        state["transaction_time"] = json!(now_ms.saturating_mul(1000));
        out.push(state.to_string());
    }
    if !trades.is_empty() {
        let mut new_trades = empty.clone();
        new_trades["trades"] = by_market(&trades);
        out.push(new_trades.to_string());
    }
    if funding_ms != last.funding_ms {
        let mut paid = empty;
        paid["funding_histories"] = funding;
        out.push(paid.to_string());
    }
    last.positions = positions;
    last.assets = assets;
    last.trade_id = trades.last().map_or(last.trade_id, |t| t.trade_id);
    last.funding_ms = funding_ms;
    out
}

/// Positions keyed by market id text, as the channel carries them.
fn keyed(positions: &BTreeMap<u16, Value>) -> Value {
    Value::Object(positions.iter().map(|(id, p)| (id.to_string(), p.clone())).collect())
}

/// A position's entry once the account holds none in its market: the same
/// entry with its size and every figure of the size at zero.
fn closed(was: &Value) -> Value {
    let mut entry = was.clone();
    for key in ["position", "position_value", "unrealized_pnl", "allocated_margin"] {
        if entry.get(key).is_some() {
            entry[key] = json!("0");
        }
    }
    entry["open_order_count"] = json!(0);
    entry
}
