//! The source aggregator's events, emitted at the mirror aggregator.
//!
//! Consumers subscribe to the aggregator's own events (`NewTransmission`,
//! `NewRound`, `AnswerUpdated`, and the SVR aggregator's two more, measured
//! 2026-12-13; DALOC's `hears` names the aggregator behind a proxy), which the
//! bridge's storage writes never emit. While the bridge follows the source,
//! every log the source aggregator emitted in the blocks T mirrored since
//! the last pass is emitted at the target through the echo front
//! (`diorama_devnet::echo`), byte for byte, in source order. A held feed
//! (paused, scripted) emits nothing: those rounds are not T's; the hand-back
//! starts again at first contact.
use crate::parent::ctx::Ctx;
use crate::parent::error::Result;
use crate::parent::feed::chainlink::AnswerUpdated;
use alloy_primitives::{Address, B256, U256};
use alloy_rpc_types_eth::{Filter, Log};
use alloy_sol_types::SolEvent;
use diorama_devnet::echo::{emit, Echo, SENDER};

/// How far back first contact (a start, an install, a hand-back) looks for
/// the round it publishes: a day of 12-second blocks, the longest heartbeat
/// of the bridged feeds (the stables', 86,400 s).
const FIRST_CONTACT_LOOKBACK_BLOCKS: u64 = 7_200;

/// What one pass echoes: the source blocks `from..=to`, and whether only the
/// published round's own transaction is wanted (first contact: the blocks
/// before were not T's). `None`: nothing to echo. Pure.
#[derive(Debug, PartialEq, Eq)]
struct Span {
    from: u64,
    to: u64,
    only_round: bool,
}

fn span(echoed_through: Option<u64>, at: u64, published: bool) -> Option<Span> {
    match echoed_through {
        Some(done) if done >= at => None,
        Some(done) => Some(Span {
            from: done + 1,
            to: at,
            only_round: false,
        }),
        None if published => Some(Span {
            from: at.saturating_sub(FIRST_CONTACT_LOOKBACK_BLOCKS),
            to: at,
            only_round: true,
        }),
        None => None,
    }
}

/// The logs of the transaction whose `AnswerUpdated` names aggregator round
/// `round_id`, in source order (empty: no such transaction in `logs`). Pure.
fn round_transaction(logs: &[Log], round_id: u128) -> Vec<&Log> {
    let id = B256::from(U256::from(round_id));
    let tx = logs
        .iter()
        .find(|log| {
            log.topics().first() == Some(&AnswerUpdated::SIGNATURE_HASH)
                && log.topics().get(2) == Some(&id)
        })
        .and_then(|log| log.transaction_hash);
    tx.map_or_else(Vec::new, |tx| {
        logs.iter()
            .filter(|log| log.transaction_hash == Some(tx))
            .collect()
    })
}

/// Echo at `target` what the source aggregator emitted since
/// `echoed_through` up to the applied block `at`; `published` is the
/// aggregator round id this pass published, if any. Returns the block the
/// feed is echoed through now. IO: one `eth_getLogs` on the source (split by
/// the multiplexer at the node's range), one transaction per log on T.
pub(crate) async fn echo_since(
    ctx: &Ctx,
    target: Address,
    echoed_through: Option<u64>,
    at: u64,
    published: Option<u128>,
) -> Result<u64> {
    let Some(span) = span(echoed_through, at, published.is_some()) else {
        return Ok(echoed_through.map_or(at, |done| done.max(at)));
    };
    let logs = ctx
        .source_rpc
        .logs_range(&Filter::new().address(target), span.from, span.to)
        .await?;
    let chosen: Vec<&Log> = match published.filter(|_| span.only_round) {
        Some(round_id) => round_transaction(&logs, round_id),
        None => logs.iter().collect(),
    };
    let echoes: Vec<Echo> = chosen.iter().map(|log| Echo::from(log.data())).collect();
    emit(&ctx.target_rpc, target, SENDER, &echoes).await?;
    if !echoes.is_empty() {
        tracing::debug!(%target, echoed = echoes.len(), from = span.from, to = span.to, "feed bridge echoed the source aggregator's logs");
    }
    Ok(span.to)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Following, every block since the last pass is echoed once; a pass at
    /// a block already echoed (or behind it) echoes nothing.
    #[test]
    fn each_mirrored_block_is_echoed_once() {
        assert_eq!(
            span(Some(100), 103, false),
            Some(Span { from: 101, to: 103, only_round: false })
        );
        assert_eq!(span(Some(103), 103, true), None);
        assert_eq!(span(Some(110), 103, false), None);
    }

    /// First contact echoes only the round it publishes (looked up a day
    /// back); one that adopts the target's round echoes nothing and starts
    /// following from there.
    #[test]
    fn first_contact_echoes_only_its_published_round() {
        assert_eq!(
            span(None, 10_000, true),
            Some(Span { from: 2_800, to: 10_000, only_round: true })
        );
        assert_eq!(span(None, 10_000, false), None);
    }

    /// The recorded ETH/USD update (2026-12-13): its `AnswerUpdated` names
    /// aggregator round 0x9283; the transaction's three logs are chosen, an
    /// unrelated log is not, and a round with no transaction chooses none.
    #[test]
    fn the_published_round_is_found_by_its_answer_updated() {
        let file: serde_json::Value =
            serde_json::from_str(include_str!("../../../../devnet/fixtures/recorded-logs.json"))
                .unwrap();
        let mut logs: Vec<Log> = file["chainlink"]
            .as_array()
            .unwrap()
            .iter()
            .take(3)
            .map(|log| {
                // The fixture keeps what the laws read; the node's index
                // within the block is not one of them.
                let mut log = log.clone();
                log["transactionIndex"] = "0x0".into();
                serde_json::from_value(log).unwrap()
            })
            .collect();
        let mut other = logs[0].clone();
        other.transaction_hash = Some(B256::repeat_byte(0x01));
        logs.insert(0, other);
        let chosen = round_transaction(&logs, 0x9283);
        assert_eq!(chosen.len(), 3);
        assert!(chosen.iter().all(|log| log.transaction_hash == logs[1].transaction_hash));
        assert!(round_transaction(&logs, 0x9284).is_empty());
    }
}
