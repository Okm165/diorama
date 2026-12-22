//! `ProbeRunner` — configured state probes, compared source-vs-target.
//!
//! One shape, both mirrors: the devnet probe parity (source = the parent
//! source at the applied block / at the pin, target = anvil T or V). Targets
//! the devnet owns are skipped, counted, never alarmed on — copy-on-write
//! means that state is the devnet's, not the source's.
use crate::error::Result;
use crate::shadow::Shadow;
use crate::shared::Shared;
use alloy_primitives::{Address, Bytes};
use alloy_rpc_types_eth::BlockNumberOrTag;
use diorama_anvil::Rpc;
use diorama_config::Probe;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};

/// Each probe's run of consecutive mismatched blocks, kept across one
/// engine's per-block runs: a mismatch up to `tolerated` blocks long is a lag
/// (info, its length in blocks), a longer one a lasting divergence (warn).
#[derive(Debug, Default)]
pub struct Lags {
    streaks: Mutex<HashMap<String, u64>>,
    tolerated: u64,
}

/// How loud one mismatch is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mismatch {
    /// Within the tolerated lag: an info line.
    Lag,
    /// Past it: a warn line.
    Lasting,
}

impl Lags {
    /// A lag of at most `tolerated` blocks (the chain's follow margin).
    #[must_use]
    pub fn new(tolerated: u64) -> Self {
        Self {
            streaks: Mutex::default(),
            tolerated,
        }
    }

    /// `probe` disagreed at one more block: its run's length now, and how
    /// loud that is.
    pub fn mismatch(&self, probe: &str) -> (u64, Mismatch) {
        let mut streaks = self.streaks.lock().unwrap_or_else(PoisonError::into_inner);
        let streak = streaks.entry(probe.to_string()).or_insert(0);
        *streak += 1;
        let kind = if *streak <= self.tolerated { Mismatch::Lag } else { Mismatch::Lasting };
        (*streak, kind)
    }

    /// Every run ends unjudged: the probes were not run (a catch-up), so a
    /// run on either side of it is not one run.
    pub fn forget(&self) {
        self.streaks.lock().unwrap_or_else(PoisonError::into_inner).clear();
    }

    /// `probe` agrees: the run it ends (0: none).
    pub fn agree(&self, probe: &str) -> u64 {
        self.streaks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(probe)
            .unwrap_or(0)
    }
}

/// One probe run's tally. This is also the `/admin/probes` wire shape on both
/// engines (the shared route's response): the handlers serve it directly, so
/// there is no per-crate report struct to drift.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct ProbeOutcome {
    pub ok: usize,
    /// Mismatches within the tolerated lag (the follow margin): the mirror
    /// catching up, not a divergence.
    pub lagged: usize,
    pub failed: usize,
    pub skipped: usize,
}

impl ProbeOutcome {
    /// Everything skipped, nothing read — the one spelling for "this run had
    /// nothing to check" (no cursor, no pin, a source that moved off the pin).
    pub fn skipped(n: usize) -> Self {
        Self {
            skipped: n,
            ..Default::default()
        }
    }
}

/// Report one run: the fact on the bus and the log line, one place for both
/// engines' on-demand paths (`at` names the compared block — the mainnet's
/// cursor, the venue's pin). The applier's per-block probe path counts its
/// own convergence counters and does not report here.
/// Run the probe set against `source` at `at`, on the mirror's target: the
/// runner tail both engines share. The *schedule* (per block, at pin) and the
/// skip decisions stay the mirror's; the clock offset is the plane's (the
/// venue never sets it, so the same read is exact there).
pub async fn run_at<E: crate::engine::Engine>(ctx: &E, at: u64) -> crate::Result<ProbeOutcome> {
    ProbeRunner::devnet(
        &ctx.engine().verifier.probes,
        &ctx.plane().shadow,
        match ctx
            .plane()
            .time_offset
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            0 => ClockOffset::Aligned,
            _ => ClockOffset::Offset,
        },
    )
    .parity(ctx.source_rpc(), at, ctx.target())
    .await
}

pub fn report(plane: &crate::plane::Plane, chain: &'static str, at: u64, out: &ProbeOutcome) {
    if out.failed > 0 {
        // each failed probe has its own line (name, block, both values)
        tracing::warn!(block = at, ok = out.ok, lagged = out.lagged, failed = out.failed,
            skipped = out.skipped, "probes complete");
    } else {
        tracing::info!(block = at, ok = out.ok, lagged = out.lagged, failed = out.failed,
            skipped = out.skipped, "probes complete");
    }
    plane.facts.publish(crate::facts::Fact::ProbesRun {
        chain,
        at,
        ok: out.ok,
        failed: out.failed,
        skipped: out.skipped,
    });
}

pub struct ProbeRunner<'a> {
    probes: &'a [Probe],
    /// Targets the devnet owns (COW): their probes are skipped, never alarmed.
    shadow: &'a Shared<Shadow>,
    /// The devnet clock is offset: every time-dependent view diverges from the
    /// parent by design (that is what the offset is for), so skip instead of
    /// alarming.
    clock: ClockOffset,
    /// The per-block runs' lags (`None`: every mismatch is a warn).
    lags: Option<&'a Lags>,
}

/// Whether the devnet's clock is offset from the parent chain's: the probes'
/// skip decision, named (a bare `true` said nothing).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockOffset {
    /// The clocks agree; time-dependent views are comparable.
    Aligned,
    /// The devnet clock is offset; time-dependent views diverge by design.
    Offset,
}

impl<'a> ProbeRunner<'a> {
    /// A devnet chain (T/V): skip devnet-owned targets, and everything when the
    /// clock is offset.
    pub fn devnet(probes: &'a [Probe], shadow: &'a Shared<Shadow>, clock: ClockOffset) -> Self {
        Self {
            probes,
            shadow,
            clock,
            lags: None,
        }
    }

    /// The same runner, its mismatches judged as lags across runs.
    #[must_use]
    pub fn with_lags(mut self, lags: &'a Lags) -> Self {
        self.lags = Some(lags);
        self
    }

    /// Run every probe against `source` at `at` and `target` at its latest
    /// state. A probe read that fails counts as failed (the alarm is the
    /// mismatch counter; the fault is logged with its cause).
    pub async fn parity(&self, source: &Rpc, at: u64, target: &Rpc) -> Result<ProbeOutcome> {
        let mut out = ProbeOutcome::default();
        if matches!(self.clock, ClockOffset::Offset) {
            // The offset hides every probe; count them so the blind spot is
            // visible instead of reading as "no probes configured".
            out.skipped = self.probes.len();
            tracing::debug!(
                block = at,
                skipped = out.skipped,
                "probes skipped: the devnet clock is offset"
            );
            return Ok(out);
        }
        // The reads ride one batch per side — the two sides run concurrently
        // (different endpoints; each keeps the client's one-body-at-a-time
        // discipline), and a batch carries per-item errors, so one probe's
        // read failure still counts only itself. The per-probe form cost two
        // round trips each, serialized.
        let (runnable, skipped) = self.runnable(at)?;
        out.skipped = skipped;
        if runnable.is_empty() {
            return Ok(out);
        }
        let reads: Vec<(Address, Bytes)> = runnable
            .iter()
            .map(|probe| (probe.to, probe.data.clone()))
            .collect();
        let source_calls = Rpc::call_calls(&reads, BlockNumberOrTag::Number(at))?;
        let target_calls = Rpc::call_calls(&reads, BlockNumberOrTag::Latest)?;
        let (source_answers, target_answers) = match tokio::try_join!(
            source.batch(&source_calls),
            target.batch(&target_calls)
        ) {
            Ok(pair) => pair,
            Err(e) => {
                // A transport-level failure (after the client's own retries):
                // every runnable probe counts failed — the per-probe form's
                // own outcome, one line instead of one per probe.
                out.failed += runnable.len();
                tracing::warn!(block = at, probes = runnable.len(), error = %e, "probe batch read failed");
                return Ok(out);
            }
        };
        for ((probe, source_answer), target_answer) in
            runnable.iter().zip(source_answers).zip(target_answers)
        {
            match count_probe((probe, self.lags), at, source_answer, target_answer) {
                Counted::Agrees => out.ok += 1,
                Counted::Lags => out.lagged += 1,
                Counted::Fails => out.failed += 1,
            }
        }
        Ok(out)
    }

    /// The devnet-owned targets, as a set (the probe loop's skip test).
    fn owned_addresses(&self) -> Result<HashSet<Address>> {
        Ok(self.shadow.lock()?.owned_addresses().into_iter().collect())
    }

    /// The runnable probes and the skipped count: a devnet write anywhere in
    /// a target hides *all* of its probes (measured: a crashed oracle source
    /// stayed marked and the five oracle probes were skipped silently) —
    /// counted so the blind spot is visible; hand the key back to check
    /// again.
    fn runnable(&self, at: u64) -> Result<(Vec<&Probe>, usize)> {
        let shadowed = self.owned_addresses()?;
        let mut runnable: Vec<&Probe> = Vec::with_capacity(self.probes.len());
        let mut skipped = 0usize;
        for probe in self.probes {
            if shadowed.contains(&probe.to) {
                skipped += 1;
                tracing::debug!(block = at, probe = %probe.name, target = ?probe.to,
                    "probe skipped: target is devnet-owned");
            } else {
                runnable.push(probe);
            }
        }
        Ok((runnable, skipped))
    }
}

/// How one probe counts.
///
/// Decided 22 Dec 2026 (SIM, from ORCH's audit of k8s35's epoch: the engine's
/// convergence failures read 7 while every mismatch was a 1-2 block lag of
/// the mirrored Aave prices, the feed bridge writing a round after its block
/// lands, k8s-7's lag): a mismatch within the tolerated lag counts as lagged,
/// not failed, so a failure is a divergence. Rejected: a WARN for every
/// mismatch (one per Chainlink round, several an hour, hiding a real one).
/// Wrong if a lag within the tolerance can hurt a consumer: then the
/// tolerance is lowered, not the count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Counted {
    Agrees,
    Lags,
    Fails,
}

/// Compare one probe: the source at `at` vs the target's latest. A read fault
/// counts as a mismatch (the fault is logged here with its cause). One
/// function per probe — the loop above is the tally.
/// One probe's pair of batch answers, counted: a decoded match is ok, a
/// decoded mismatch logs the drift, a failed side (or an undecodable answer)
/// counts failed — never a silent skip.
fn count_probe<E: std::fmt::Display>(
    (probe, lags): (&Probe, Option<&Lags>),
    at: u64,
    source_answer: std::result::Result<Box<serde_json::value::RawValue>, E>,
    target_answer: std::result::Result<Box<serde_json::value::RawValue>, E>,
) -> Counted {
    match (source_answer, target_answer) {
        (Ok(a), Ok(b)) => match (decode_call(&a), decode_call(&b)) {
            (Some(a), Some(b)) if a == b => {
                let ended = lags.map_or(0, |lags| lags.agree(&probe.name));
                if ended > 0 {
                    tracing::info!(block = at, probe = %probe.name, lag_blocks = ended, "probe agrees with its source again");
                }
                Counted::Agrees
            }
            (Some(a), Some(b)) => {
                let judged = lags.map(|lags| lags.mismatch(&probe.name));
                log_mismatch(probe, (at, judged), &a, &b);
                match judged {
                    Some((_, Mismatch::Lag)) => Counted::Lags,
                    Some((_, Mismatch::Lasting)) | None => Counted::Fails,
                }
            }
            _ => {
                tracing::debug!(block = at, probe = %probe.name,
                    "probe read failed: an answer did not decode");
                Counted::Fails
            }
        },
        (Err(e), _) | (_, Err(e)) => {
            tracing::debug!(block = at, probe = %probe.name, error = %e, "probe read failed");
            Counted::Fails
        }
    }
}

/// One `eth_call` answer, decoded: a value that is not a hex byte string (or
/// a null) is a read failure, never a mismatch.
fn decode_call(raw: &serde_json::value::RawValue) -> Option<Bytes> {
    serde_json::from_str(raw.get()).ok()
}

/// A probe mismatch: both sides hex-encoded and truncated (the log's shape),
/// an info line while it is a lag within the tolerated blocks, else a warn.
fn log_mismatch(probe: &Probe, (at, judged): (u64, Option<(u64, Mismatch)>), source: &[u8], target: &[u8]) {
    let source = diorama_anvil::truncate(&alloy_primitives::hex::encode(source), 80).to_string();
    let target = diorama_anvil::truncate(&alloy_primitives::hex::encode(target), 80).to_string();
    match judged {
        Some((blocks, Mismatch::Lag)) => tracing::info!(
            block = at, probe = %probe.name, lag_blocks = blocks, %source, %target,
            "probe lags its source"
        ),
        Some((blocks, Mismatch::Lasting)) => tracing::warn!(
            block = at, probe = %probe.name, lag_blocks = blocks, %source, %target,
            "probe mismatch outlives the tolerated lag"
        ),
        None => tracing::warn!(block = at, probe = %probe.name, %source, %target, "probe mismatch"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::Shared;
    use std::sync::Arc;

    /// Law: a probe's mismatch is a lag (info) for up to the tolerated
    /// blocks in a row, a lasting divergence (warn) past them, and an
    /// agreeing block ends the run: k8s-7's one-block lags of Aave's prices
    /// are info lines at the default of 2.
    #[test]
    fn a_mismatch_is_a_lag_until_it_outlives_the_tolerated_blocks() {
        let lags = Lags::new(2);
        assert_eq!(lags.mismatch("aave_weth_price"), (1, Mismatch::Lag));
        assert_eq!(lags.agree("aave_weth_price"), 1, "the next block agrees: a one-block lag");
        assert_eq!(lags.mismatch("aave_weth_price"), (1, Mismatch::Lag));
        assert_eq!(lags.mismatch("aave_weth_price"), (2, Mismatch::Lag));
        assert_eq!(lags.mismatch("aave_weth_price"), (3, Mismatch::Lasting));
        assert_eq!(lags.mismatch("aave_wbtc_price"), (1, Mismatch::Lag), "each probe its own run");
        assert_eq!(lags.agree("usdc_total_supply"), 0);
    }

    /// Law (ORCH's k8s35 audit: 7 'convergence failures', each a 1-2 block
    /// lag of a mirrored Aave price): a mismatch within the tolerated lag
    /// counts lagged, one past it failed, and an agreeing block resets the
    /// run. Mutation: every mismatch counted failed (the count before).
    #[test]
    fn a_tolerated_lag_counts_lagged_and_only_a_lasting_mismatch_fails() {
        let probe = Probe {
            name: "aave_weth_price".into(),
            to: Address::ZERO,
            data: Bytes::new(),
        };
        let lags = Lags::new(2);
        let answer = |word: &str| -> std::result::Result<Box<serde_json::value::RawValue>, String> {
            Ok(serde_json::value::RawValue::from_string(format!("\"{word}\"")).unwrap())
        };
        let count = |source: &str, target: &str| count_probe((&probe, Some(&lags)), 7, answer(source), answer(target));
        assert_eq!(count("0x01", "0x00"), Counted::Lags, "one block behind: a lag");
        assert_eq!(count("0x01", "0x01"), Counted::Agrees, "caught up");
        assert_eq!(count("0x02", "0x01"), Counted::Lags, "a new run");
        assert_eq!(count("0x02", "0x01"), Counted::Lags, "two blocks: still the tolerance");
        assert_eq!(count("0x02", "0x01"), Counted::Fails, "three: a divergence");
        assert_eq!(count_probe((&probe, None), 7, answer("0x02"), answer("0x01")), Counted::Fails, "no tolerance: fails");
        assert_eq!(count_probe((&probe, Some(&lags)), 7, answer("0x02"), Err("down".into())), Counted::Fails, "a read fault fails");
    }

    /// The offset clock skips every probe, counted, before any read: the
    /// blind spot is visible instead of reading as "no probes configured".
    /// The endpoints are unreachable, so a read would fail loudly.
    #[tokio::test]
    async fn an_offset_clock_skips_every_probe() {
        let rpc = Arc::new(
            diorama_anvil::Rpc::new("http://127.0.0.1:1", std::time::Duration::from_secs(1))
                .unwrap(),
        );
        let probes = vec![Probe {
            name: "p".into(),
            to: alloy_primitives::Address::ZERO,
            data: alloy_primitives::Bytes::new(),
        }];
        let shadow = Shared::new("shadow", crate::shadow::Shadow::default());
        let out = ProbeRunner::devnet(&probes, &shadow, ClockOffset::Offset)
            .parity(&rpc, 1, &rpc)
            .await
            .unwrap();
        assert_eq!((out.ok, out.failed, out.skipped), (0, 0, 1));
        assert_eq!(ProbeOutcome::skipped(3).skipped, 3);
    }
}
