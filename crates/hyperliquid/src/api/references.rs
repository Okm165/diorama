//! `GET /control/references?markets=ETH,@166`: each market's reference price,
//! the price whoever keeps pools and prints in step with this venue reads
//! (`diorama_market::reference::Reference`). A market the venue does not hear
//! answers with no reference rather than a guess.
use super::ApiState;
use axum::extract::{Query, State};
use axum::Json;
use diorama_market::reference::Reference;
use std::sync::Arc;

/// The query: the markets, comma-separated.
#[derive(Debug, serde::Deserialize)]
pub(crate) struct Markets {
    markets: String,
}

pub(crate) async fn references(State(state): State<Arc<ApiState>>, Query(query): Query<Markets>) -> Json<Vec<Reference>> {
    let now = crate::now_ms();
    Json(
        query
            .markets
            .split(',')
            .map(str::trim)
            .filter(|market| !market.is_empty())
            .map(|market| state.feed.reference_row(market, now))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;

    /// One row per market asked, in the order asked: a market the venue hears
    /// carries its reference and live oracle; one it does not carry is
    /// answered with no reference, never a guess (the keeper's silent venue).
    #[tokio::test]
    async fn every_market_asked_is_answered_and_an_unheard_one_has_no_reference() {
        let feed = crate::feed::MarketFeed::memory(vec!["HYPE".into()]);
        feed.put_ctx("HYPE".into(), crate::wire::test_ctx("61.90", "61.93"), crate::now_ms());
        let api = crate::feed::rest::RestClient::new(&["http://127.0.0.1:1".to_string()]).unwrap();
        let state = Arc::new(
            ApiState::new(
                Arc::new(feed),
                Arc::new(crate::sim::memory()),
                api,
                None,
                None,
                std::time::Duration::from_secs(1),
                std::time::Duration::from_secs(1),
            )
            .unwrap(),
        );
        let query = Markets { markets: "HYPE, BTC,".into() };
        let Json(rows) = references(State(state), Query(query)).await;
        let markets: Vec<&str> = rows.iter().map(|row| row.market.as_str()).collect();
        assert_eq!(markets, ["HYPE", "BTC"]);
        let oracle: Decimal = "61.93".parse().unwrap();
        assert_eq!((rows[0].reference, rows[0].oracle, rows[0].oracle_live), (Some(oracle), Some(oracle), true));
        assert_eq!((rows[1].reference, rows[1].oracle, rows[1].oracle_live), (None, None, false));
    }
}
