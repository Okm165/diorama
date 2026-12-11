//! The funding a sim missed while it was down, charged at the rate its venue
//! paid, not the current one. Both venues fund hourly and publish what they
//! paid each hour (Hyperliquid's `fundingHistory`, Lighter's `fundings`).
//! At a start, before its tick charges anything, a sim reads its venue's
//! paid rates back for every market held, from the oldest time an account
//! holding a position was funded to (`diorama_market::engine::Sim::
//! funding_gap`), and keeps them for the boundaries crossed
//! (`diorama_market::plane::PricePlane::put_paid_rates`); the engine's
//! funding lane then charges each boundary its paid rate. A market whose
//! history cannot be read is charged as before (the current rate, logged
//! `current_fallback`), and named here. One orchestration; each venue
//! supplies only its read.
use diorama_market::plane::PricePlane;
use rust_decimal::Decimal;
use std::future::Future;

/// Both venues' funding interval.
pub const HOUR_MS: u64 = 3_600_000;

/// The boundaries strictly after `from_ms` up to and including `now_ms`.
/// Pure.
#[must_use]
pub fn boundaries(from_ms: u64, now_ms: u64) -> Vec<u64> {
    let first = from_ms / HOUR_MS + 1;
    let last = now_ms / HOUR_MS;
    (first..=last).map(|n| n * HOUR_MS).collect()
}

/// Read back and keep the paid rates of `coins` for the boundaries between
/// `from_ms` and `now_ms` (see the module docs); the boundaries kept. IO:
/// `fetch`, the venue's history read, once per coin; it yields
/// `(boundary_ms, rate)` pairs (a fraction an hour, signed: positive when
/// longs pay), `None` when the venue did not answer.
pub async fn backfill_paid_rates<F, Fut>(plane: &PricePlane, coins: &[String], (from_ms, now_ms): (u64, u64), fetch: F) -> usize
where
    F: Fn(String, u64) -> Fut,
    Fut: Future<Output = Option<Vec<(u64, Decimal)>>>,
{
    let wanted = boundaries(from_ms, now_ms);
    if wanted.is_empty() {
        return 0;
    }
    let mut kept = 0;
    for coin in coins {
        let Some(rates) = fetch(coin.clone(), from_ms).await else {
            tracing::warn!(coin = %coin, boundaries = wanted.len(), "funding backfill: the venue's history did not answer; the missed boundaries charge the current rate");
            continue;
        };
        let found: Vec<(u64, Decimal)> = rates.into_iter().filter(|(at, _)| wanted.contains(at)).collect();
        if found.len() < wanted.len() {
            tracing::warn!(coin = %coin, missing = wanted.len() - found.len(), "funding backfill: the venue's history lacks boundaries; those charge the current rate");
        }
        kept += found.len();
        plane.put_paid_rates(coin, found);
    }
    tracing::info!(coins = coins.len(), boundaries = wanted.len(), kept, from_ms, "funding backfill: the venue's paid rates read back for the hours missed");
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Law: the paid rates are kept for exactly the boundaries crossed since
    /// the gap began (not one before it), each charged at the venue's rate;
    /// a coin whose history does not answer keeps none.
    #[tokio::test]
    async fn the_paid_rates_are_kept_for_the_boundaries_crossed() {
        let plane = PricePlane::default();
        let from = 10 * HOUR_MS + 5;
        let now = 13 * HOUR_MS + 7;
        assert_eq!(boundaries(from, now), [11 * HOUR_MS, 12 * HOUR_MS, 13 * HOUR_MS]);
        let fetch = |coin: String, _from: u64| async move {
            (coin == "ETH").then(|| (9..=13).map(|h| (h * HOUR_MS, Decimal::new(i64::try_from(h).unwrap(), 6))).collect())
        };
        let coins = ["ETH".to_string(), "BTC".to_string()];
        assert_eq!(backfill_paid_rates(&plane, &coins, (from, now), fetch).await, 3);
        assert_eq!(plane.funding_at("ETH", 12 * HOUR_MS), Some(Decimal::new(12, 6)), "the venue's paid rate");
        assert_eq!(plane.funding_at("ETH", 10 * HOUR_MS), None, "not a boundary of the gap");
        assert_eq!(plane.funding_at("BTC", 12 * HOUR_MS), None, "no history: none kept");
        assert_eq!(backfill_paid_rates(&plane, &coins, (now, now + 1), |_, _| async { Some(Vec::new()) }).await, 0, "no boundary crossed");
    }
}
