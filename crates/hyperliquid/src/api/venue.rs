//! Hyperliquid as its process's control API drives it
//! (`diorama_market::control::VenueControl`): the price holds on the feed,
//! the probes over the engine and the market plane, the metrics of the
//! engine, the feed, its endpoint pools and the gateway bridge, a deal in the
//! venue's own shape (`control::DealRequest`), and the reset.
use super::control::{DealRequest, DealResponse};
use super::ApiState;
use crate::sim::HyperliquidSim as _;
use crate::sim::RenderMetrics as _;
use diorama_market::control::VenueControl;
use diorama_market::hold::Hold;
use diorama_market::market::Market as _;
use diorama_market::plane::PricePlane;
use rust_decimal::Decimal;

impl VenueControl for ApiState {
    fn plane(&self) -> &PricePlane {
        self.feed.plane()
    }

    /// Hyperliquid names an asset's perp by the asset's own name (a builder
    /// dex's `dex:COIN` included); a name it does not track has no mark.
    fn instrument_of(&self, asset: &str) -> Option<String> {
        Some(asset.to_string())
    }

    fn hold_at(&self, instrument: &str, price: Decimal, hold: Hold) -> diorama_market::Result<()> {
        self.feed.hold_moved(instrument, price, hold).map_err(core)
    }

    fn hand_back(&self, instrument: &str) -> diorama_market::Result<()> {
        self.feed.hand_back(instrument).map_err(core)
    }

    fn live(&self) -> diorama_market::Result<()> {
        super::sim_gate(self).map_err(|_| diorama_market::Error::Poisoned {
            what: "the simulated accounts",
        })
    }

    /// The market plane is serving (`ApiState::readiness`); a flip speaks
    /// once with its reason (the epoch of 2026-11-25 had 23 readiness 503s
    /// and not one line saying which gate refused).
    fn ready(&self) -> diorama_market::Result<()> {
        self.live()?;
        let verdict = self.readiness(crate::feed::MarketFeed::MAX_STALE_MS);
        let was = self
            .last_ready
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(verdict.is_ok());
        match (&verdict, was) {
            (Ok(()), Some(false) | None) => tracing::info!("hyperliquid ready: the market plane is serving"),
            (Err(reason), Some(true)) => tracing::warn!(reason = %reason, "hyperliquid not ready"),
            (Err(reason), None) => tracing::info!(reason = %reason, "hyperliquid not ready yet (warming)"),
            _ => {}
        }
        verdict.map_err(|reason| diorama_market::Error::Venue {
            reason: format!("market plane warming up: {reason}"),
        })
    }

    fn metrics(&self) -> String {
        let mut out = self.sim.metrics.render();
        out.push_str(&self.feed.metrics.render());
        out.push_str(&self.feed.follow.render("hyperliquid", &self.feed.meter, crate::now_ms()));
        // The endpoint pools' own health, one series per configured endpoint.
        // Without this a pool can be cooling every endpoint while the
        // aggregate feed counters still look plausible; the label names the
        // URL that failed.
        render_pool(&mut out, "venue_rest", self.api.pool());
        if let Some(pool) = &self.ws_pool {
            render_pool(&mut out, "venue_ws", pool);
        }
        diorama_anvil::render_upstream_headers(&mut out);
        diorama_anvil::render_upstream(&mut out, "venue_rest", self.api.pool());
        // Computed at scrape time from the overrides themselves: an
        // owned-count gauge maintained by hand would drift the first time a
        // mutation site forgot it (`venue_feed_overrides`).
        diorama_devnet::metrics::push_metric(
            &mut out,
            diorama_devnet::metrics::GAUGE,
            "venue_feed_overrides",
            "scenario-owned feed values (crash prices + funding + books)",
            self.feed.owned_count(),
        );
        if let Some(bridge) = &self.bridge {
            out.push_str(&bridge.render());
        }
        out
    }

    fn deal(&self, request: serde_json::Value) -> diorama_market::Result<serde_json::Value> {
        let req: DealRequest = serde_json::from_value(request).map_err(|e| refused(format!("deal: {e}")))?;
        let after = self.sim.deal(self.feed.as_ref(), &req.clone().into())?;
        tracing::info!(address = %req.address, class = ?req.class, amount = %req.amount, after = %after, "sim deal");
        serde_json::to_value(DealResponse {
            address: req.address,
            class: req.class,
            balance_after: after,
        })
        .map_err(|e| diorama_market::Error::Venue { reason: e.to_string() })
    }

    fn reset(&self, dry_run: bool) -> diorama_market::Result<u64> {
        if dry_run {
            return self.sim.epoch();
        }
        let epoch = self.sim.reset()?;
        self.feed.clear_overrides().map_err(core)?;
        // The reset blanks every simulated account while the chains keep
        // their history: a CCTP deposit already relayed into the sim is now
        // missing here (the bridge's cursor sits past it), and any account
        // the engine's shadow plane mirrors is gone. The pairing is restored
        // by restarting the bridge and re-pinning the gateway chain (the
        // process's `epoch_new`) - say so loudly, because nothing downstream
        // can detect the divergence by itself.
        tracing::warn!(
            epoch,
            "hyperliquid reset: every simulated account is blank; the chains keep their history. \
             Re-pin the gateway chain (POST /control/epoch_new) to restore the pairing \
             (docs/OPERATIONS.md, the reset runbook)"
        );
        Ok(epoch)
    }
}

/// A venue fault as the core's: a refusal keeps its kind (the control API
/// answers it 4xx), anything else is the venue's fault.
fn core(fault: crate::Error) -> diorama_market::Error {
    match fault {
        crate::Error::BadRequest { reason } => refused(reason),
        crate::Error::NotFound { what } => diorama_market::Error::NotFound { what },
        crate::Error::NoMarket { coin } => diorama_market::Error::NoMarket { coin },
        crate::Error::NotConfigured { what } => diorama_market::Error::NotConfigured { what },
        crate::Error::Warming => diorama_market::Error::Warming,
        other => diorama_market::Error::Venue {
            reason: other.to_string(),
        },
    }
}

fn refused(reason: String) -> diorama_market::Error {
    diorama_market::Error::BadRequest {
        reason,
        refusal: diorama_market::Refusal::Request,
    }
}

/// One pool's per-endpoint health. `healthy` is the pool's own admission
/// decision at scrape time; `failures` is the current exponential-backoff
/// level; `last_ok_ms` is the last success (0 = never). The endpoint is
/// labelled by scheme, host and port with its place in the pool: a keyed
/// URL's path (measured 2026-12-13: a provider's key in the label) never leaves
/// the process.
fn render_pool(out: &mut String, prefix: &str, pool: &diorama_anvil::EndpointPool) {
    let now = diorama_anvil::now_ms();
    for (index, endpoint) in pool.snapshot().iter().enumerate() {
        let (label, place) = (diorama_anvil::endpoint_label(pool.url(index)), index.to_string());
        let labels = &[("endpoint", label.as_str()), ("index", place.as_str())][..];
        let healthy = u64::from(endpoint.down_until_ms <= now);
        let healthy_name = format!("{prefix}_endpoint_healthy");
        let failures_name = format!("{prefix}_endpoint_failures");
        let last_ok_name = format!("{prefix}_endpoint_last_ok_ms");
        diorama_devnet::metrics::push_gauge(
            out,
            &healthy_name,
            "endpoint is currently admitted by the pool",
            labels,
            healthy,
        );
        diorama_devnet::metrics::push_gauge(
            out,
            &failures_name,
            "current consecutive failure level (exponential backoff)",
            labels,
            u64::from(endpoint.failures),
        );
        diorama_devnet::metrics::push_gauge(
            out,
            &last_ok_name,
            "unix milliseconds of the last successful answer (0 = never)",
            labels,
            endpoint.last_ok_ms,
        );
    }
}

#[cfg(test)]
mod tests {
    //! The laws the venue-neutral control routes rely on from this venue.
    use super::*;
    use crate::feed::MarketFeed;
    use crate::wire::{L2Book, Level};

    fn hype_with_a_book() -> ApiState {
        let feed = MarketFeed::memory(vec!["HYPE".to_string()]);
        let meta: crate::wire::Meta =
            serde_json::from_str(r#"{"universe":[{"name":"HYPE","szDecimals":2,"maxLeverage":10}]}"#).unwrap();
        feed.put_meta(meta, 1_000);
        feed.put_ctx("HYPE".into(), crate::wire::test_ctx("60", "60"), 1_000);
        let level = |px: i64| Level {
            px: Decimal::from(px),
            sz: Decimal::from(10),
            n: 1,
        };
        feed.put_book(
            L2Book {
                coin: "HYPE".to_string(),
                time: 1_000,
                levels: [vec![level(59)], vec![level(61)]],
                spread: None,
            },
            1_000,
        );
        let api = crate::feed::rest::RestClient::new(&["http://127.0.0.1:1".to_string()]).unwrap();
        ApiState::new(
            std::sync::Arc::new(feed),
            std::sync::Arc::new(crate::sim::memory()),
            api,
            None,
            std::time::Duration::from_secs(1),
        )
    }

    /// Law: the venue's metrics name a keyed endpoint by scheme and host
    /// only (measured 2026-12-13: a provider's key was a label value), and count
    /// its requests in the upstream series.
    #[test]
    fn the_metrics_never_carry_an_endpoints_key() {
        use diorama_market::control::VenueControl;
        let keyed = "https://rpc.example/node/v1/hyperliquid/mainnet/0123secretkey";
        let mut state = hype_with_a_book();
        state.api = crate::feed::rest::RestClient::new(&[keyed.to_string()]).unwrap();
        let out = state.metrics();
        assert!(!out.contains("secretkey"), "{out}");
        assert!(out.contains(r#"venue_rest_endpoint_healthy{endpoint="https://rpc.example",index="0"}"#), "{out}");
        assert!(out.contains(r#"diorama_upstream_requests_total{upstream="venue_rest",endpoint="https://rpc.example",index="0"} 0"#), "{out}");
    }

    /// A price move owns the whole perp market - mark, oracle and the book
    /// moved by the same ratio (the 2026-10-29 rally lesson: a book left at
    /// the old price liquidated a short at the pre-shock price) - and the
    /// hand-back releases all of it (the 2026-11-20 lesson: a book left
    /// scripted refused every quote for the coin).
    #[test]
    fn a_hold_moves_the_whole_market_and_the_hand_back_releases_it() {
        let venue = hype_with_a_book();
        venue.hold_at("HYPE", Decimal::from(54), Hold::owned("price", crate::now_ms())).expect("held");
        assert_eq!(venue.feed.mark("HYPE"), Some(Decimal::from(54)));
        assert_eq!(venue.feed.oracle("HYPE"), Some(Decimal::from(54)));
        let book = venue.feed.book("HYPE", crate::now_ms()).expect("the book");
        assert_eq!(book.levels[0][0].px, "53.1".parse::<Decimal>().unwrap(), "the book moved with the price");
        assert!(venue.plane().market_is_owned("HYPE", crate::now_ms()));
        venue.hand_back("HYPE").expect("handed back");
        assert!(!venue.plane().market_is_owned("HYPE", crate::now_ms()), "the price AND the book are released");
        assert!(!venue.feed.scripted_book("HYPE"));
    }

    /// The deal is the venue's own shape: a deal it cannot decode is
    /// refused by name (4xx), never executed with a field dropped.
    #[test]
    fn a_deal_the_venue_cannot_read_is_refused() {
        let venue = hype_with_a_book();
        let typo = serde_json::json!({"address": format!("{:#x}", alloy_primitives::Address::repeat_byte(1)), "class": "perp", "amout": "5"});
        assert!(matches!(venue.deal(typo), Err(diorama_market::Error::BadRequest { .. })));
    }
}
