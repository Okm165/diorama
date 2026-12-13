//! The upstream request series every process exports for each endpoint pool
//! it reads through, in one family so requests per minute per upstream are
//! read the same way everywhere:
//!
//! - `diorama_upstream_requests_total`: the bodies sent (one HTTP request
//!   each, the unit a provider's rate limit counts);
//! - `diorama_upstream_calls_total`: the calls those bodies carried (a
//!   JSON-RPC batch array's items; one for a single call);
//! - `diorama_upstream_faults_total`: the attempts the endpoint failed.
//!
//! Labelled by `upstream` (the process's lane: `source`, `beacon`,
//! `cctp_ethereum`, …), `endpoint` (scheme, host and port only: a keyed URL's
//! path and query never leave the process, [`crate::endpoint_label`]) and
//! `index` (its place in the pool, so two keys on one host stay apart).
use crate::pool::EndpointPool;
use std::fmt::Write as _;

/// The family's names, in the order they are rendered.
pub const UPSTREAM_SERIES: [(&str, &str); 3] = [
    ("diorama_upstream_requests_total", "HTTP bodies sent to the upstream endpoint"),
    ("diorama_upstream_calls_total", "JSON-RPC calls those bodies carried"),
    ("diorama_upstream_faults_total", "attempts the upstream endpoint failed"),
];

/// Append `upstream`'s series for every endpoint of `pool` (the `# HELP` and
/// `# TYPE` lines once per family, by [`render_upstream_headers`]).
pub fn render_upstream(out: &mut String, upstream: &str, pool: &EndpointPool) {
    for row in pool.snapshot() {
        render_upstream_row(out, upstream, (&row.url, row.index), [row.attempts, row.items, row.faults]);
    }
}

/// Append one endpoint's series: `[requests, calls, faults]` of the endpoint
/// at `url`, `index` in its upstream (a lane with no [`EndpointPool`] of its
/// own, a forwarder, counts its own).
pub fn render_upstream_row(out: &mut String, upstream: &str, (url, index): (&str, usize), values: [u64; 3]) {
    let labels = format!("upstream=\"{upstream}\",endpoint=\"{}\",index=\"{index}\"", crate::endpoint_label(url));
    for ((name, _), value) in UPSTREAM_SERIES.iter().zip(values) {
        let _ = writeln!(out, "{name}{{{labels}}} {value}");
    }
}

/// The `# HELP` and `# TYPE` lines of the family, once per exposition.
pub fn render_upstream_headers(out: &mut String) {
    for (name, help) in UPSTREAM_SERIES {
        let _ = writeln!(out, "# HELP {name} {help}");
        let _ = writeln!(out, "# TYPE {name} counter");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::{PoolPolicy, Scheme};

    /// Law: an endpoint's series carry its bodies and the calls they held,
    /// labelled by its scheme, host and port: a keyed URL's path never
    /// leaves the process.
    #[test]
    fn the_upstream_series_count_bodies_and_calls_and_hide_the_key() {
        let urls = ["https://rpc.example/v2/0123secretkey".to_string(), "http://anvil:8545".to_string()];
        let pool = EndpointPool::new(&urls, Scheme::Http, PoolPolicy::default()).unwrap();
        pool.record_attempt(0);
        pool.record_items(&urls[0], 20);
        pool.record_attempt(0);
        pool.record_items(&urls[0], 1);
        let mut out = String::new();
        render_upstream_headers(&mut out);
        render_upstream(&mut out, "source", &pool);
        let row = r#"{upstream="source",endpoint="https://rpc.example",index="0"}"#;
        assert!(out.contains(&format!("diorama_upstream_requests_total{row} 2")), "{out}");
        assert!(out.contains(&format!("diorama_upstream_calls_total{row} 21")), "{out}");
        assert!(out.contains(r#"diorama_upstream_requests_total{upstream="source",endpoint="http://anvil:8545",index="1"} 0"#));
        assert!(!out.contains("secretkey"), "{out}");
    }
}
