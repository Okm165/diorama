//! The source aggregator's events, emitted at the mirror aggregator.
//!
//! Consumers subscribe to the aggregator's own events (`NewTransmission`,
//! `NewRound`, `AnswerUpdated`, and the SVR aggregator's two more, measured
//! 2026-12-13; DALOC's `hears` names the aggregator behind a proxy), which the
//! bridge's storage writes never emit. While the bridge follows the source,
//! every update event the source aggregators emitted in the blocks T
//! mirrored since the last pass is emitted at its aggregator on T through
//! the echo front (`diorama_devnet::echo`), byte for byte, in source order:
//! one `eth_getLogs` a pass for every following feed together (every target
//! address, the event set [`EVENTS`], the window the applier advanced over;
//! measured 2026-12-13: one read a feed a block was 50 a minute at T's head).
//! A held feed (paused, scripted) emits nothing: those rounds are not T's;
//! the hand-back starts again at first contact, where only the round the
//! feed publishes is emitted (one lookback read for every feed at first
//! contact in the pass).
//!
//! A scripted round (a test run's, `diorama_devnet::runs`) emits the same
//! events as a production update: the source aggregator's latest update
//! (`NewTransmission`, `NewRound`, `AnswerUpdated`), each with the scripted
//! answer, round id and stamp in place of the source's
//! ([`scripted_round`]); its other fields (transmitter, observers, config
//! digest) are the source's. Events the source emits beyond those three
//! (the SVR aggregator's two) are not shaped: their meaning is not ours.
use crate::parent::ctx::Ctx;
use crate::parent::error::Result;
use crate::parent::feed::chainlink::AnswerUpdated;
use alloy_primitives::{b256, Address, LogData, B256, I256, U256};
use alloy_rpc_types_eth::{Filter, Log};
use alloy_sol_types::SolEvent;
use diorama_devnet::echo::{emit, Echo, SENDER};

alloy_sol_types::sol! {
    /// OCR2's transmission event (the recorded fixture decodes and
    /// re-encodes to its bytes).
    event NewTransmission(uint32 indexed aggregatorRoundId, int192 answer, address transmitter, uint32 observationsTimestamp, int192[] observations, bytes observers, int192 juelsPerFeeCoin, bytes32 configDigest, uint40 epochAndRound);
    event NewRound(uint256 indexed roundId, address indexed startedBy, uint256 startedAt);
}

/// Every event the bridged aggregators emit, read 2026-12-13 from our reth
/// node over 20,000 blocks for all ten targets: `NewTransmission`,
/// `NewRound` and `AnswerUpdated` at every one, and two more (one indexed
/// word, no data) at the two SVR aggregators (`0x7c7f…20e3f8`,
/// `0xdc71…580502`).
pub(crate) const EVENTS: [B256; 5] = [
    NewTransmission::SIGNATURE_HASH,
    NewRound::SIGNATURE_HASH,
    AnswerUpdated::SIGNATURE_HASH,
    b256!("8d530b9ddc4b318d28fdd4c3a21fcfecece54c1a72a824f262985b99afef009b"),
    b256!("da2435684a37fba6f7841e49b59e6ad975e462bbebd28ec9da4ed9746a6992be"),
];

/// The one filter of a pass's read: every target, the event set. Pure.
fn window_filter(targets: &[Address]) -> Filter {
    Filter::new().address(targets.to_vec()).event_signature(EVENTS.to_vec())
}

/// The blocks a pass echoes for the following feeds: past the last block
/// echoed, up to the applied block `at` (`None`: nothing new, or nothing
/// echoed yet). Pure.
fn window(through: Option<u64>, at: u64) -> Option<(u64, u64)> {
    through.filter(|done| at > *done).map(|done| (done + 1, at))
}

/// How far back first contact (a start, an install, a hand-back) looks for
/// the round it publishes: a day of 12-second blocks, the longest heartbeat
/// of the bridged feeds (the stables', 86,400 s).
const FIRST_CONTACT_LOOKBACK_BLOCKS: u64 = 7_200;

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

/// One pass's echo for the bridge, at the applied block `at`, the bridge
/// echoed `through` (its last pass's block): the `following` targets get
/// every event of the window past `through` (one read, every target), in
/// source order across them; each `first` target, at first contact, only
/// the transaction of the aggregator round it published (one lookback read
/// for all of them). Returns the block the bridge is echoed through now.
/// IO: at most two `eth_getLogs` on the source (split by the multiplexer at
/// the node's range), one transaction per log on T.
pub(crate) async fn echo_pass(
    ctx: &Ctx,
    following: &[Address],
    first: &[(Address, u128)],
    (through, at): (Option<u64>, u64),
) -> Result<u64> {
    let mut each: Vec<(Address, Echo)> = Vec::new();
    if let Some((from, to)) = window(through, at).filter(|_| !following.is_empty()) {
        let logs = ctx.source_rpc.logs_range(&window_filter(following), from, to).await?;
        each.extend(logs.iter().filter(|log| following.contains(&log.address())).map(|log| (log.address(), Echo::from(log.data()))));
    }
    if !first.is_empty() {
        let targets: Vec<Address> = first.iter().map(|(target, _)| *target).collect();
        let logs = ctx
            .source_rpc
            .logs_range(&window_filter(&targets), at.saturating_sub(FIRST_CONTACT_LOOKBACK_BLOCKS), at)
            .await?;
        for (target, round_id) in first {
            let mine: Vec<Log> = logs.iter().filter(|log| log.address() == *target).cloned().collect();
            each.extend(round_transaction(&mine, *round_id).into_iter().map(|log| (*target, Echo::from(log.data()))));
        }
    }
    let refs: Vec<(Address, &Echo)> = each.iter().map(|(target, echo)| (*target, echo)).collect();
    diorama_devnet::echo::emit_each(&ctx.target_rpc, SENDER, &refs).await?;
    if !each.is_empty() {
        tracing::debug!(echoed = each.len(), at, "feed bridge echoed the source aggregators' events");
    }
    Ok(through.map_or(at, |done| done.max(at)))
}

/// The events of a scripted round, shaped on `template` (the source
/// aggregator's latest update, in its order): `NewTransmission` with the
/// round id, the answer, the stamp as its observations' time and every
/// observation the answer; `NewRound` with the round id and the stamp;
/// `AnswerUpdated` with the answer, the round id and the stamp. Any other
/// log of the template is left out. Pure.
///
/// # Errors
/// A template log that does not decode as its event; an answer or id wider
/// than the event's field.
pub(crate) fn scripted_round(template: &[LogData], round_id: u128, answer: i128, stamp: u64) -> Result<Vec<Echo>> {
    let abi = |what: &'static str| move |e: alloy_sol_types::Error| crate::parent::error::Error::FeedBridgeAbi { what, detail: e.to_string() };
    let wide = |what: &'static str| crate::parent::error::Error::FeedBridgeAbi { what, detail: "wider than the event's field".into() };
    let mut out = Vec::new();
    for log in template {
        let shaped = match log.topics().first() {
            Some(topic) if *topic == NewTransmission::SIGNATURE_HASH => {
                let mut event = NewTransmission::decode_log_data(log).map_err(abi("a NewTransmission template"))?;
                let answer192 = alloy_primitives::Signed::<192, 3>::try_from(answer).map_err(|_| wide("the scripted answer"))?;
                event.aggregatorRoundId = u32::try_from(round_id).map_err(|_| wide("the round id"))?;
                event.answer = answer192;
                event.observationsTimestamp = u32::try_from(stamp).map_err(|_| wide("the stamp"))?;
                event.observations = vec![answer192; event.observations.len().max(1)];
                event.encode_log_data()
            }
            Some(topic) if *topic == NewRound::SIGNATURE_HASH => {
                let mut event = NewRound::decode_log_data(log).map_err(abi("a NewRound template"))?;
                event.roundId = U256::from(round_id);
                event.startedAt = U256::from(stamp);
                event.encode_log_data()
            }
            Some(topic) if *topic == AnswerUpdated::SIGNATURE_HASH => AnswerUpdated {
                current: I256::try_from(answer).map_err(|_| wide("the scripted answer"))?,
                roundId: U256::from(round_id),
                updatedAt: U256::from(stamp),
            }
            .encode_log_data(),
            _ => continue,
        };
        out.push(Echo::from(&shaped));
    }
    Ok(out)
}

/// The source aggregator's latest update before `at` (a day back at most):
/// the logs of the last transaction there that emitted `AnswerUpdated`.
/// Empty when it made none in that day. IO: one `eth_getLogs` on the source.
async fn latest_update(ctx: &Ctx, target: Address, at: u64) -> Result<Vec<LogData>> {
    let logs = ctx
        .source_rpc
        .logs_range(&Filter::new().address(target), at.saturating_sub(FIRST_CONTACT_LOOKBACK_BLOCKS), at)
        .await?;
    let tx = logs
        .iter()
        .rev()
        .find(|log| log.topics().first() == Some(&AnswerUpdated::SIGNATURE_HASH))
        .and_then(|log| log.transaction_hash);
    Ok(logs
        .iter()
        .filter(|log| tx.is_some() && log.transaction_hash == tx)
        .map(|log| log.data().clone())
        .collect())
}

/// Emit a scripted round's events at `target` ([`scripted_round`], shaped
/// on the source's latest update before the applied block `at`). With no
/// source update in that day there is no shape: only `AnswerUpdated` and
/// `NewRound` are emitted, from their own fields. IO: the source's logs, one
/// transaction per event on T.
pub(crate) async fn emit_scripted(
    ctx: &Ctx,
    target: Address,
    at: u64,
    (round_id, answer, stamp): (u128, i128, u64),
) -> Result<()> {
    let mut template = latest_update(ctx, target, at).await?;
    if template.is_empty() {
        let round = NewRound { roundId: U256::ZERO, startedBy: Address::ZERO, startedAt: U256::ZERO };
        let updated = AnswerUpdated { current: I256::ZERO, roundId: U256::ZERO, updatedAt: U256::ZERO };
        template = vec![round.encode_log_data(), updated.encode_log_data()];
        tracing::warn!(%target, "no source update at the aggregator in a day: the scripted round emits NewRound and AnswerUpdated only");
    }
    let events = scripted_round(&template, round_id, answer, stamp)?;
    emit(&ctx.target_rpc, target, SENDER, &events).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Following, every block since the last pass is echoed once; a pass at
    /// a block already echoed (or behind it), or before anything was
    /// echoed, reads nothing.
    #[test]
    fn each_mirrored_block_is_echoed_once() {
        assert_eq!(window(Some(100), 103), Some((101, 103)));
        assert_eq!(window(Some(103), 103), None);
        assert_eq!(window(Some(110), 103), None);
        assert_eq!(window(None, 103), None);
    }

    /// The pass's one read names every target and the five events the
    /// aggregators emit: one filter, not one a feed.
    #[test]
    fn one_filter_reads_every_target_and_the_event_set() {
        let targets: Vec<Address> = (1..=10u8).map(Address::repeat_byte).collect();
        let filter = window_filter(&targets);
        let json = serde_json::to_value(&filter).unwrap();
        assert_eq!(json["address"].as_array().unwrap().len(), 10);
        assert_eq!(json["topics"][0].as_array().unwrap().len(), 5);
        assert!(EVENTS.contains(&AnswerUpdated::SIGNATURE_HASH));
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

    fn recorded_update() -> Vec<LogData> {
        let file: serde_json::Value =
            serde_json::from_str(include_str!("../../../../devnet/fixtures/recorded-logs.json")).unwrap();
        file["chainlink"].as_array().unwrap()[..3]
            .iter()
            .map(|log| {
                let topics = log["topics"].as_array().unwrap().iter().map(|t| t.as_str().unwrap().parse().unwrap()).collect();
                let data = alloy_primitives::hex::decode(log["data"].as_str().unwrap()).unwrap();
                LogData::new_unchecked(topics, data.into())
            })
            .collect()
    }

    /// Law: the event types are the production ones: the recorded ETH/USD
    /// update decodes and re-encodes to its own bytes.
    #[test]
    fn the_recorded_update_decodes_and_reencodes_byte_for_byte() {
        let update = recorded_update();
        assert_eq!(NewTransmission::decode_log_data(&update[0]).unwrap().encode_log_data(), update[0]);
        assert_eq!(NewRound::decode_log_data(&update[1]).unwrap().encode_log_data(), update[1]);
        assert_eq!(AnswerUpdated::decode_log_data(&update[2]).unwrap().encode_log_data(), update[2]);
    }

    /// Law: a scripted round's events are the production update's, with the
    /// scripted answer, round id and stamp in every field that carries them
    /// and the source's transmitter, observers and config digest kept.
    #[test]
    fn a_scripted_round_is_shaped_on_the_production_update() {
        let update = recorded_update();
        let source = NewTransmission::decode_log_data(&update[0]).unwrap();
        let (id, answer, stamp) = (0x9284_u128, 120_000_000_000_i128, 1_797_160_000_u64);
        let events = scripted_round(&update, id, answer, stamp).unwrap();
        assert_eq!(events.len(), 3);
        let decode = |echo: &Echo| LogData::new_unchecked(echo.topics.clone(), echo.data.clone());
        let tx = NewTransmission::decode_log_data(&decode(&events[0])).unwrap();
        assert_eq!((tx.aggregatorRoundId, tx.observationsTimestamp), (0x9284, 1_797_160_000));
        assert_eq!(tx.answer.to_string(), answer.to_string());
        assert!(tx.observations.iter().all(|o| *o == tx.answer) && tx.observations.len() == source.observations.len());
        assert_eq!((tx.transmitter, tx.configDigest, &tx.observers), (source.transmitter, source.configDigest, &source.observers));
        let round = NewRound::decode_log_data(&decode(&events[1])).unwrap();
        assert_eq!((round.roundId, round.startedBy, round.startedAt), (U256::from(id), Address::ZERO, U256::from(stamp)));
        let updated = AnswerUpdated::decode_log_data(&decode(&events[2])).unwrap();
        assert_eq!((updated.current, updated.roundId, updated.updatedAt), (I256::try_from(answer).unwrap(), U256::from(id), U256::from(stamp)));
    }
}
