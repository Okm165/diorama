//! The market plane's metrics: REST faults, the relay's streams by channel,
//! and the per-coin staleness gauges ("per-coin staleness metric"). The
//! websocket's health and the upstream IP's meter are the follower's, one set
//! for both sims (`diorama_follow::metrics`, rendered beside these).
//!
//! The Prometheus conventions are `diorama-devnet`'s (its labeled wrappers:
//! `push_gauge`/`push_counter`), a labeled series per configured market.
use diorama_devnet::metrics::{push_counter, push_gauge};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Default)]
pub(crate) struct FeedMetrics {
    /// REST poller transport/parse faults.
    rest_errors: AtomicU64,
    /// Calls skipped because the rate budget was full.
    budget_skips: AtomicU64,
    /// Upstream streams the relay carries on the live socket, by channel.
    relay_book_streams: AtomicU64,
    relay_ctx_streams: AtomicU64,
    /// Milliseconds since each coin's last live context update.
    stale_ms: BTreeMap<String, AtomicU64>,
    /// Devnet-owned book levels (the order lane's consumption records): live
    /// updates keep the consumed delta — the venue analogue of
    /// `diorama_shadowed_slots`.
    owned_levels: AtomicU64,
    /// Live book updates that met a devnet-owned level (I2's skip
    /// counter).
    owned_skips: AtomicU64,
    /// Owned levels pruned because the live book no longer carries the price
    /// (I6: pruned, never re-owned).
    owned_pruned: AtomicU64,
}

impl FeedMetrics {
    /// The relay's live stream counts, for the readiness probes and tests.
    #[cfg_attr(not(test), allow(dead_code, reason = "read by tests today; a /metrics line is the next consumer"))]
    pub fn relay_streams(&self) -> (u64, u64) {
        (
            self.relay_book_streams.load(Ordering::Relaxed),
            self.relay_ctx_streams.load(Ordering::Relaxed),
        )
    }

    /// The relay's live stream counts (the ws lane sets them each sync).
    pub fn set_relay_streams(&self, books: u64, ctxs: u64) {
        self.relay_book_streams.store(books, Ordering::Relaxed);
        self.relay_ctx_streams.store(ctxs, Ordering::Relaxed);
    }

    pub fn new(markets: &[String]) -> Self {
        Self {
            stale_ms: markets
                .iter()
                .map(|m| (m.clone(), AtomicU64::new(0)))
                .collect(),
            ..Self::default()
        }
    }




    pub fn inc_rest_errors(&self) {
        self.rest_errors.fetch_add(1, Ordering::Relaxed);
    }


    pub fn inc_budget_skips(&self) {
        self.budget_skips.fetch_add(1, Ordering::Relaxed);
    }


    pub fn set_stale(&self, coin: &str, ms: u64) {
        if let Some(slot) = self.stale_ms.get(coin) {
            slot.store(ms, Ordering::Relaxed);
        }
    }

    pub fn set_owned_levels(&self, levels: u64) {
        self.owned_levels.store(levels, Ordering::Relaxed);
    }

    pub fn add_owned_skips(&self, n: u64) {
        self.owned_skips.fetch_add(n, Ordering::Relaxed);
    }

    pub fn add_owned_pruned(&self, n: u64) {
        self.owned_pruned.fetch_add(n, Ordering::Relaxed);
    }

    pub fn render(&self) -> String {
        let mut out = String::with_capacity(512);
        self.render_link(&mut out);
        self.render_owned(&mut out);
        out
    }

    /// The link, budget and owned-level gauges.
    fn render_link(&self, out: &mut String) {
        push_counter(
            out,
            "venue_sim_rest_errors_total",
            "market REST poller faults",
            &[],
            self.rest_errors.load(Ordering::Relaxed),
        );
        push_counter(
            out,
            "venue_sim_budget_skips_total",
            "REST calls skipped at the rate budget",
            &[],
            self.budget_skips.load(Ordering::Relaxed),
        );
        push_gauge(
            out,
            "venue_sim_owned_levels",
            "book levels the devnet has consumed (live updates keep the consumed delta)",
            &[],
            self.owned_levels.load(Ordering::Relaxed),
        );
    }

    /// The COW counters and the per-coin staleness series.
    fn render_owned(&self, out: &mut String) {
        push_counter(
            out,
            "venue_sim_owned_skips_total",
            "live book updates that met a devnet-owned level",
            &[],
            self.owned_skips.load(Ordering::Relaxed),
        );
        push_counter(
            out,
            "venue_sim_owned_pruned_total",
            "owned levels pruned because the live book moved past them",
            &[],
            self.owned_pruned.load(Ordering::Relaxed),
        );
        // One family, one HELP/TYPE, then every series (strict scrapers
        // reject a repeated header — the verifier caught it).
        if !self.stale_ms.is_empty() {
            out.push_str(
                "# HELP venue_sim_stale_ms ms since the coin's last live context update\n",
            );
            out.push_str("# TYPE venue_sim_stale_ms gauge\n");
        }
        for (coin, ms) in &self.stale_ms {
            out.push_str(&format!(
                "venue_sim_stale_ms{{coin=\"{coin}\"}} {}\n",
                ms.load(Ordering::Relaxed)
            ));
        }
    }
}
