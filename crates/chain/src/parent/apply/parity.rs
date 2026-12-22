//! The apply's measurement: the drift lens (sampled storage keys vs reth at
//! the applied block) and, when the profile probes per block, the convergence
//! probe set.
use crate::parent::ctx::Ctx;
use crate::parent::error::Result;
use diorama_anvil::{Key, Write};
use diorama_devnet::metrics::Registry as _;
use diorama_devnet::probes::ProbeRunner;
use diorama_config::bundle::ProbeSchedule;
use std::sync::atomic::Ordering;

/// The apply's parity step: the drift lens (sampled storage keys vs reth at
/// n) and — when the profile probes per block — the convergence probe set.
pub(super) async fn parity_step(
    ctx: &Ctx,
    n: u64,
    writes: &[Write],
    t_latest: u64,
) -> Result<(usize, usize)> {
    let (sampled, sampled_ok) = sample_parity(ctx, n, writes, t_latest).await;
    if ctx.mirror.policies().probes == ProbeSchedule::PerBlock {
        t_convergence_probes(ctx, n).await?;
    }
    Ok((sampled, sampled_ok))
}

/// One sampled storage-parity reading vs reth at n (drift lens). T's *height*
/// drifts ahead of the parent height (devnet prepend blocks), so compare T's
/// latest block against reth at n - reading T by height compared unrelated
/// blocks and produced ~200 false mismatches per 30 min. With
/// `verifier.sweep = "full"` every applied storage key is checked, not just
/// the sample. Returns `(sampled, sampled_ok)`.
async fn sample_parity(ctx: &Ctx, n: u64, filtered: &[Write], t_latest: u64) -> (usize, usize) {
    let full = full_sweep(ctx);
    let mut sample: Vec<Key> = filtered.iter().filter_map(Write::storage_key).collect();
    if !full {
        sample.truncate(ctx.engine.verifier.drift_sample_keys);
    }
    if sample.is_empty() {
        return (0, 0);
    }
    // Both sides' reads ride one batch each (≤20 keys per body — the client
    // chunks transparently), concurrently: different endpoints, one body in
    // flight each. A full sweep's sample is every applied storage key; the
    // per-key form cost two round trips per key, serialized.
    let Some(calls) = sample_calls(n, t_latest, &sample) else {
        return (sample.len(), 0);
    };
    // T's side is the local anvil: its own 500-item contract (one body for
    // a full sweep); the source keeps the conservative public cap (its
    // ceiling is not documented here — 1000 answered live once, not relied
    // on).
    let (t_answers, r_answers) = match tokio::try_join!(
        ctx.target_rpc
            .batch_limited(&calls.t, diorama_anvil::ANVIL_BATCH_MAX_ITEMS, 1 << 20),
        ctx.source_rpc.batch(&calls.source)
    ) {
        Ok(pair) => pair,
        Err(e) => {
            tracing::warn!(block = n, keys = sample.len(), error = %e, "drift sample read failed (the batch body)");
            return (sample.len(), 0);
        }
    };
    let mut sampled_ok = 0usize;
    for ((key, t), r) in sample.iter().zip(t_answers).zip(r_answers) {
        if sample_verdict(ctx, n, key, &t, &r) {
            sampled_ok += 1;
        }
    }
    (sample.len(), sampled_ok)
}

/// Both sides' call plans for the drift sample: T at the parent block, the
/// source at its own latest.
struct SampleCalls {
    t: Vec<diorama_anvil::Call>,
    /// The source side's plan (the chain-1 node at its own latest).
    source: Vec<diorama_anvil::Call>,
}

/// The sample's call plans; `None` when a plan cannot encode (already warned;
/// every sampled key then counts not-ok).
fn sample_calls(n: u64, t_latest: u64, sample: &[Key]) -> Option<SampleCalls> {
    let plan = |at: u64| match diorama_anvil::Rpc::key_calls(sample, at) {
        Ok(calls) => Some(calls),
        Err(e) => {
            tracing::warn!(block = n, keys = sample.len(), error = %e, "drift sample: the call plan failed");
            None
        }
    };
    Some(SampleCalls {
        t: plan(t_latest)?,
        source: plan(n)?,
    })
}

/// Whether the profile verifies every applied key (the full sweep) or the
/// configured sample — the one spelling of the switch.
fn full_sweep(ctx: &Ctx) -> bool {
    ctx.engine.verifier.sweep == diorama_config::Sweep::Full
}

/// One sampled key's verdict: `true` = the two chains' words match; a drift
/// warns (and, under a full sweep, counts); a read failure warns as itself —
/// never as drift.
fn sample_verdict<E: std::fmt::Display>(
    ctx: &Ctx,
    n: u64,
    key: &Key,
    t: &std::result::Result<Box<serde_json::value::RawValue>, E>,
    r: &std::result::Result<Box<serde_json::value::RawValue>, E>,
) -> bool {
    let full = full_sweep(ctx);
    let Key::Storage { address, slot } = key else {
        // The sample is storage-only by construction; keep the old counting
        // shape if that ever changes.
        return true;
    };
    match (word_of(t), word_of(r).map(|b| expected_of(ctx, *address, *slot, b))) {
        (Ok(a), Ok(b)) if a == b => true,
        (Ok(a), Ok(b)) => {
            if full {
                ctx.follow_metrics
                    .inc(&ctx.follow_metrics.full_sweep_mismatches);
            }
            tracing::warn!(
                block = n,
                address = %address,
                slot = %slot,
                "drift sample mismatch: t={a} source={b}"
            );
            false
        }
        (a, b) => {
            // A read failure is counted (never `sampled_ok`), never confused
            // with drift: the old form logged it as a mismatch and sent
            // operators to drift.jsonl for an RPC hiccup.
            let cause = a.err().or_else(|| b.err()).unwrap_or_default();
            tracing::warn!(block = n, address = %address, slot = %slot, error = %cause, "drift sample read failed");
            false
        }
    }
}

/// The word T holds for a sampled key when it follows the source: the
/// source's own, or for a declared total the source's value plus the fork's
/// net change to it ([`expected_word`]). A registry it cannot lock compares
/// the source's word.
fn expected_of(ctx: &Ctx, address: alloy_primitives::Address, slot: alloy_primitives::U256, source: alloy_primitives::B256) -> alloy_primitives::B256 {
    match ctx.plane.shadow.lock() {
        Ok(shadow) => expected_word(&shadow, address, slot, source),
        Err(_) => source,
    }
}

/// The word T should hold for `(address, slot)` given the source's word: the
/// source's own, or, for a declared total, the source's value moved by the
/// fork's own net change (`Shadow::total_value`, within the total's bits),
/// the divergence the fork made itself, never drift. Measured why on
/// 2026-12-10: USDC's `totalSupply` sat 6.864 USDC below the source's (the
/// mirror's own CCTP burns) and the Aave USDC reserve's virtual balance
/// differed by the fork's borrow, a WARN every sample (7 an hour). Pure.
pub(super) fn expected_word(
    shadow: &diorama_devnet::shadow::Shadow,
    address: alloy_primitives::Address,
    slot: alloy_primitives::U256,
    source: alloy_primitives::B256,
) -> alloy_primitives::B256 {
    shadow
        .total_value(address, slot, alloy_primitives::U256::from_be_bytes(source.0))
        .map_or(source, |word| alloy_primitives::B256::from(word.to_be_bytes::<32>()))
}

/// One `eth_getStorageAt` answer, decoded: a null or a non-word answer is a
/// read failure, never a zero word.
fn word_of<E: std::fmt::Display>(
    answer: &std::result::Result<Box<serde_json::value::RawValue>, E>,
) -> std::result::Result<alloy_primitives::B256, String> {
    match answer {
        Ok(raw) => serde_json::from_str(raw.get()).map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// Whether the applier is catching up: block `applied` is more than the
/// follow margin (plus the head's own slot) behind the follow head. Pure.
///
/// Decided 22 Dec 2026 (SIM, ORCH's design review; k8s35's re-epoch: every
/// one of 40 'convergence failures' fell in the 23 s replay, the Aave prices
/// the feed bridge writes on its 5 s net while blocks applied 0.3 s apart): a
/// replay is not judged, so a probe judges only live blocks, where the
/// tolerance is the follow margin's own duration and a divergence past it
/// fails at once. Rejected: a tolerance in seconds fitted to one replay (a
/// heuristic); waking the bridge per replayed block (900k source reads on a
/// 100k-block replay, `wake_feed_if_near_head`).
pub(crate) fn catching_up(applied: u64, follow_head: u64, margin: u64) -> bool {
    applied.saturating_add(margin).saturating_add(1) < follow_head
}

/// Probe parity for T (the plan's invariant: "probe parity on T after context
/// alignment"). Devnet-owned targets are skipped - their state is the
/// devnet's, not mainnet's.
async fn t_convergence_probes(ctx: &Ctx, n: u64) -> Result<()> {
    let follow_head = ctx.follow_metrics.source_follow_head.load(Ordering::Relaxed);
    if catching_up(n, follow_head, ctx.chain.follow_margin_blocks) {
        ctx.probe_lags.forget();
        let probes = ctx.engine.verifier.probes.len() as u64;
        ctx.follow_metrics.add(&ctx.follow_metrics.t_probe_catching_up, probes);
        tracing::debug!(block = n, follow_head, probes, "probes not run: catching up");
        return Ok(());
    }
    let probes = ProbeRunner::devnet(
        &ctx.engine.verifier.probes,
        &ctx.plane.shadow,
        match ctx.plane.time_offset.load(Ordering::Relaxed) {
            0 => diorama_devnet::probes::ClockOffset::Aligned,
            _ => diorama_devnet::probes::ClockOffset::Offset,
        },
    )
    .with_lags(&ctx.probe_lags)
    .parity(&ctx.source_rpc, n, &ctx.target_rpc)
    .await?;
    // The same summary line the venue's at-pin run reports (one shape for
    // both profiles): the per-probe skips stay DEBUG diagnostics.
    diorama_devnet::probes::report(&ctx.plane, ctx.mirror.label(), n, &probes);
    ctx.follow_metrics
        .add(&ctx.follow_metrics.t_convergence_ok, probes.ok as u64);
    ctx.follow_metrics
        .add(&ctx.follow_metrics.t_convergence_lagged, probes.lagged as u64);
    ctx.follow_metrics.add(
        &ctx.follow_metrics.t_convergence_failed,
        probes.failed as u64,
    );
    ctx.follow_metrics.set(
        &ctx.follow_metrics.t_convergence_last_failed,
        probes.failed as u64,
    );
    ctx.follow_metrics
        .add(&ctx.follow_metrics.t_probe_skipped, probes.skipped as u64);
    Ok(())
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{Address, U256};
    use diorama_anvil::{Key, Write};

    /// Law (ORCH's design review; k8s35's re-epoch: 40 'convergence failures',
    /// all in the replay): a block more than the follow margin (and the head's
    /// slot) behind the follow head is a catch-up and its probes are not
    /// judged; the live block the margin schedules, and one a slot behind it,
    /// are judged. Mutation: never catching up (the probes before) judges the
    /// replay.
    #[test]
    fn a_replayed_block_is_catching_up_and_a_live_one_is_judged() {
        use super::catching_up;
        assert!(!catching_up(101, 103, 2), "the live block: head - margin");
        assert!(!catching_up(100, 103, 2), "a slot behind it (the head just moved)");
        assert!(catching_up(99, 103, 2), "past the margin and the slot: catching up");
        assert!(catching_up(26_685_291, 26_685_403, 2), "the re-epoch's replay");
        assert!(!catching_up(5, 0, 2), "no follow head yet: not catching up");
    }

    /// Only storage writes are sampled (the drift lens); account-field writes
    /// carry no storage key (the venue's live parity re-reads the composed
    /// BAL's storage keys the same way).
    /// Law: the drift lens expects a declared total to hold the source's
    /// value plus the fork's own net change, so the fork's own writes are no
    /// drift (2026-12-10: USDC's supply 6,864,000 below the source's, our
    /// CCTP burns, a WARN every sample); only the rest of the word follows
    /// the source as it is (a total in the high 128 bits leaves the low ones
    /// the source's); a key that is no total expects the source's word.
    #[test]
    fn the_drift_lens_expects_a_total_to_carry_the_forks_net_change() {
        use alloy_primitives::B256;
        let usdc = Address::repeat_byte(0xa0);
        let pool = Address::repeat_byte(0x87);
        let mut shadow = diorama_devnet::shadow::Shadow::default();
        shadow.set_ownership(diorama_devnet::ownership::Ownership::from_config(&diorama_config::OwnershipSection {
            totals: vec![
                diorama_config::TotalSpec { name: "usdc_total_supply".into(), contract: usdc, slot: U256::from(11), bits: None },
                diorama_config::TotalSpec { name: "virtual_balance".into(), contract: pool, slot: U256::from(8), bits: Some([128, 256]) },
            ],
            accounts: Vec::new(),
            lenders: Vec::new(),
        }));
        let write = |address, slot: u64, value: U256| Write::Storage { address, slot: U256::from(slot), value };
        shadow.record(&write(usdc, 11, U256::from(46_000_000_000_000u64 - 6_864_000)), Some(U256::from(46_000_000_000_000u64)), &[]);
        shadow.record(&write(pool, 8, U256::from(800u64) << 128), Some(U256::from(1_000u64) << 128), &[]);
        let word = |value: U256| B256::from(value.to_be_bytes::<32>());
        let source_supply = U256::from(46_147_778_890_666_267u64);
        assert_eq!(super::expected_word(&shadow, usdc, U256::from(11), word(source_supply)), word(source_supply - U256::from(6_864_000)));
        let source_reserve = (U256::from(5_000u64) << 128) | U256::from(77);
        assert_eq!(super::expected_word(&shadow, pool, U256::from(8), word(source_reserve)), word((U256::from(4_800u64) << 128) | U256::from(77)));
        assert_eq!(super::expected_word(&shadow, usdc, U256::from(9), word(source_supply)), word(source_supply), "no total: the source's word");
    }

    #[test]
    fn the_parity_lens_samples_only_storage_writes() {
        let address = Address::repeat_byte(0x11);
        let slot = U256::from(7);
        let storage = Write::Storage {
            address,
            slot,
            value: U256::ZERO,
        };
        assert_eq!(storage.storage_key(), Some(Key::Storage { address, slot }));
        let balance = Write::Balance {
            address,
            value: U256::ZERO,
        };
        assert_eq!(balance.storage_key(), None);
    }
}
