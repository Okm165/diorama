//! The aggregator wire: the Chainlink read surface on both chains, and the
//! mirror runtime the bridge installs and writes on the devnet side. One
//! home, so the layout cannot drift between the install, the read and the
//! write.
//!
//! The mirror runtime serves at the aggregator address behind the echo front
//! (`diorama_devnet::echo`): the front is the aggregator's code, the runtime
//! sits at the front's side address and runs against the aggregator's
//! storage, so the proxy reads the runtime and the bridge's echo sender has
//! the aggregator emit the source's logs.
use crate::parent::error::{Error, Result};
use alloy_primitives::{keccak256, Address, Bytes, U256};
use alloy_sol_types::{sol, SolCall};
use diorama_anvil::Write;

sol! {
    /// The Chainlink read surface (the source's real aggregators and the
    /// mirror runtime answer the same calls).
    interface AggregatorV3Interface {
        function latestRoundData() external view returns (uint80 roundId, int256 answer, uint256 startedAt, uint256 updatedAt, uint80 answeredInRound);
        function decimals() external view returns (uint8);
    }

    /// Chainlink's proxy: the aggregator its current phase reads.
    interface AggregatorProxy {
        function aggregator() external view returns (address);
    }

    /// The aggregator's event naming each new round (its round id indexed,
    /// aggregator-level).
    event AnswerUpdated(int256 indexed current, uint256 indexed roundId, uint256 updatedAt);
}

/// The mirror aggregator's runtime code, compiled from
/// `assets/MirrorPriceFeed.sol` with the consumer's contracts profile (solc
/// 0.8.24, `evm_version = "cancun"`, `via_ir = true`, optimizer off,
/// `bytecode_hash = "none"`, `cbor_metadata = false`): `forge inspect
/// MirrorPriceFeed deployedBytecode`. It lives here so the bridge installs its
/// target itself; since DI-02 it keeps round history, which the consumer's
/// test fixture of the same name does not.
const MIRROR_FEED_CODE: &str = include_str!("../../../assets/mirror_price_feed.hex");

/// The runtime's storage layout (`assets/MirrorPriceFeed.sol`); slots 0/1/5
/// are the words `diorama_devnet::feeds` writes for a scenario.
const SLOT_ANSWER: u64 = 0;
const SLOT_UPDATED_AT: u64 = 1;
const SLOT_DECIMALS: u64 = 2;
/// The description string; an empty one is a zero word.
const SLOT_DESCRIPTION: u64 = 3;
const SLOT_INITIALIZED: u64 = 4;
const SLOT_ROUND: u64 = 5;
/// The rounds the target served before its latest (`mapping(uint256 => Round)`).
const SLOT_HISTORY: u64 = 6;

/// One served round: the answer and the stamp it was observed at. The pair is
/// one fact — Chainlink republishes an unchanged answer on its heartbeat, and
/// every consumer's max-age is measured from the stamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub(crate) struct Round {
    pub answer: i128,
    pub updated_at: u64,
}

/// The mirror runtime as bytes.
pub(crate) fn mirror_feed_code() -> Bytes {
    let hex = MIRROR_FEED_CODE.trim().trim_start_matches("0x");
    Bytes::from(alloy_primitives::hex::decode(hex).expect("the embedded feed runtime is hex"))
}

pub(crate) async fn read_decimals(rpc: &diorama_anvil::Rpc, aggregator: Address) -> Result<u8> {
    Ok(rpc
        .call_decode(aggregator, &AggregatorV3Interface::decimalsCall {})
        .await?)
}

/// The aggregator's latest round and its round id, at `block` (a source
/// height) or at the node's current state (`None`: the devnet side, whose
/// cheatcode writes are visible before the next block).
pub(crate) async fn read_round(
    rpc: &diorama_anvil::Rpc,
    aggregator: Address,
    block: Option<u64>,
) -> Result<(Round, u128)> {
    let data = Bytes::from(AggregatorV3Interface::latestRoundDataCall {}.abi_encode());
    let out = match block {
        Some(n) => rpc.call_at(aggregator, &data, n).await?,
        None => rpc.call_latest(aggregator, &data).await?,
    };
    let decoded =
        AggregatorV3Interface::latestRoundDataCall::abi_decode_returns(&out).map_err(|e| {
            Error::FeedBridgeAbi {
                what: "latestRoundData()",
                detail: e.to_string(),
            }
        })?;
    let answer = decoded
        .answer
        .try_into()
        .map_err(|_| Error::FeedBridgeAbi {
            what: "latestRoundData() answer",
            detail: "does not fit i128".into(),
        })?;
    let updated_at = decoded
        .updatedAt
        .try_into()
        .map_err(|_| Error::FeedBridgeAbi {
            what: "latestRoundData() updatedAt",
            detail: "does not fit u64".into(),
        })?;
    let round_id = decoded.roundId.to::<u128>();
    Ok((Round { answer, updated_at }, round_id))
}

/// The aggregator id of a proxy's round id (`phaseId << 64 |
/// aggregatorRoundId`): what the mirror runtime at the aggregator serves, the
/// proxy adding its phase back.
pub(crate) fn aggregator_round_id(proxy_round_id: u128) -> u128 {
    proxy_round_id & u128::from(u64::MAX)
}

/// The aggregator `proxy` reads now (on `rpc`'s latest state).
pub(crate) async fn proxy_aggregator(rpc: &diorama_anvil::Rpc, proxy: Address) -> Result<Address> {
    Ok(rpc
        .call_decode(proxy, &AggregatorProxy::aggregatorCall {})
        .await?)
}

/// Whether `target` holds the front over the mirror runtime with the
/// source's decimals: the facts an install establishes.
pub(crate) async fn is_installed(
    rpc: &diorama_anvil::Rpc,
    target: Address,
    decimals: u8,
) -> Result<bool> {
    let head = rpc.block_number().await?;
    let side = diorama_devnet::echo::side_address(target);
    if rpc.code_at(target, head).await? != diorama_devnet::echo::front(diorama_devnet::echo::SENDER, side)
        || rpc.code_at(side, head).await? != mirror_feed_code()
    {
        return Ok(false);
    }
    let word = rpc
        .storage_at_latest(target, U256::from(SLOT_DECIMALS))
        .await?;
    Ok(U256::from_be_bytes(word.0) == U256::from(decimals))
}

/// The target's round and round id, or `None` when the words under the
/// runtime do not decode as a round (an answer wider than a price, a stamp
/// wider than a time): the target is not serving a feed, whatever put the
/// words there. A transport fault stays a fault.
pub(crate) async fn read_target_round(
    rpc: &diorama_anvil::Rpc,
    target: Address,
) -> Result<Option<(Round, u128)>> {
    match read_round(rpc, target, None).await {
        Ok(round) => Ok(Some(round)),
        Err(Error::FeedBridgeAbi { .. }) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Install the mirror runtime at `target`: the front at the address, the
/// runtime at its side address, and **every word of its layout**. The target
/// is the canonical aggregator address, and it still carries the real
/// aggregator's storage, whose low words the runtime would serve as a round
/// (measured 2026-11-25 when the runtime sat at the proxies: the proxy's slot
/// 0 is its owner's address, and every feed failed each pass on an answer
/// that was an address).
/// The round words start at zero; the first publish writes them. The history
/// mapping is not cleared (a mapping cannot be enumerated): on a fresh fork it
/// is empty; on a reinstall over a running feed, an entry the earlier install
/// wrote stays readable under its id until a new round supersedes that id.
pub(crate) async fn install(
    rpc: &diorama_anvil::Rpc,
    target: Address,
    decimals: u8,
    chunk_size: usize,
) -> Result<()> {
    apply(rpc, &install_writes(target, decimals), chunk_size).await
}

/// The install's writes: the runtime at the side address, the front at the
/// target, then slots 0 through 5 in order.
fn install_writes(target: Address, decimals: u8) -> [Write; 8] {
    let side = diorama_devnet::echo::side_address(target);
    [
        Write::Code {
            address: side,
            value: mirror_feed_code(),
        },
        Write::Code {
            address: target,
            value: diorama_devnet::echo::front(diorama_devnet::echo::SENDER, side),
        },
        storage(target, SLOT_ANSWER, U256::ZERO),
        storage(target, SLOT_UPDATED_AT, U256::ZERO),
        storage(target, SLOT_DECIMALS, U256::from(decimals)),
        storage(target, SLOT_DESCRIPTION, U256::ZERO),
        storage(target, SLOT_INITIALIZED, U256::from(1)),
        storage(target, SLOT_ROUND, U256::ZERO),
    ]
}

/// Write one round onto the target: the round the target serves now is
/// copied into the runtime's history under its id (so `getRoundData(id)` keeps
/// answering it once superseded — the guard prices a proof at a named round
/// and reads its successor at `id + 1`), then the new round becomes the latest
/// under [`next_round_id`]. `served` is what the target serves now (`None`:
/// its words do not decode as a round); `next` is the round to write with the
/// source round's own id (`None`: a scenario's round, which has no source).
/// Returns the id the round is served under.
pub(crate) async fn write_round(
    rpc: &diorama_anvil::Rpc,
    target: Address,
    served: Option<(Round, u128)>,
    next: (Round, Option<u128>),
    chunk_size: usize,
) -> Result<u128> {
    let id = next_round_id(served, next.1);
    apply(rpc, &round_writes(target, served, next)?, chunk_size).await?;
    Ok(id)
}

/// The id a new round is served under: **one past the round it supersedes**,
/// because the guard finds a round's successor at `id + 1` and the indexer
/// orders a feed by id. The first round the target serves takes the source
/// aggregator's own id ([`aggregator_round_id`]); the proxy in front adds its
/// phase, so the proxy's ids carry the source's `phaseId << 64 |
/// aggregatorRoundId` shape. While nothing is missed and no scenario
/// intervened, every id equals the source's (and the echoed `AnswerUpdated`
/// names it); a source round the bridge never saw, or a scenario's round,
/// leaves the ids one apart and counting on from the served one.
fn next_round_id(served: Option<(Round, u128)>, source_id: Option<u128>) -> u128 {
    let served_id = served
        .filter(|(round, _)| round.updated_at != 0)
        .map(|(_, id)| id);
    match (served_id, source_id) {
        (None, Some(source)) => source,
        (None, None) => 1,
        (Some(served), _) => served.saturating_add(1),
    }
}

/// The writes of [`write_round`]: the superseded round's history entry (when
/// the target served one), then the latest round's answer, stamp and id.
fn round_writes(
    target: Address,
    served: Option<(Round, u128)>,
    (round, source_id): (Round, Option<u128>),
) -> Result<Vec<Write>> {
    let mut writes = Vec::with_capacity(5);
    if let Some((old, old_id)) = served.filter(|(old, _)| old.updated_at != 0) {
        let entry = history_entry(old_id);
        writes.push(storage_word(target, entry, price_word(old.answer)?));
        writes.push(storage_word(
            target,
            entry + U256::from(1),
            U256::from(old.updated_at),
        ));
    }
    writes.push(storage(target, SLOT_ANSWER, price_word(round.answer)?));
    writes.push(storage(
        target,
        SLOT_UPDATED_AT,
        U256::from(round.updated_at),
    ));
    writes.push(storage(
        target,
        SLOT_ROUND,
        U256::from(next_round_id(served, source_id)),
    ));
    Ok(writes)
}

/// Round `id`'s history entry: the runtime's `mapping(uint256 => Round)` at
/// slot [`SLOT_HISTORY`], so the answer word is `keccak256(abi.encode(id,
/// SLOT_HISTORY))` and the stamp the word after it.
fn history_entry(id: u128) -> U256 {
    let mut key = [0u8; 64];
    key[..32].copy_from_slice(&U256::from(id).to_be_bytes::<32>());
    key[32..].copy_from_slice(&U256::from(SLOT_HISTORY).to_be_bytes::<32>());
    U256::from_be_bytes(keccak256(key).0)
}

/// An answer as its storage word; the mirror feeds are prices, so a negative
/// answer is refused rather than written as a two's-complement word.
fn price_word(answer: i128) -> Result<U256> {
    u128::try_from(answer)
        .map(U256::from)
        .map_err(|_| Error::FeedBridgeAbi {
            what: "answer",
            detail: format!("{answer} is negative; the mirror feeds are prices"),
        })
}

fn storage_word(address: Address, slot: U256, value: U256) -> Write {
    Write::Storage {
        address,
        slot,
        value,
    }
}

fn storage(address: Address, slot: u64, value: U256) -> Write {
    storage_word(address, U256::from(slot), value)
}

/// Every write must land: a partial round (the answer without its stamp) is
/// a price the source never served.
pub(crate) async fn apply(rpc: &diorama_anvil::Rpc, writes: &[Write], chunk_size: usize) -> Result<()> {
    let applied = diorama_anvil::apply_writes(rpc, writes, chunk_size).await?;
    if applied != writes.len() {
        return Err(Error::FeedBridgeAbi {
            what: "mirror feed write",
            detail: format!("{applied} of {} writes applied", writes.len()),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::address;

    /// The install leaves no word of the layout to whatever the address held
    /// before: the runtime at the side address, the front at the target,
    /// then slots 0 through 5, each exactly once.
    #[test]
    fn the_install_writes_every_word_of_the_layout() {
        let target = TARGET;
        let side = diorama_devnet::echo::side_address(target);
        let writes = install_writes(target, 8);
        assert!(
            matches!(&writes[0], Write::Code { address, value } if *address == side && *value == mirror_feed_code())
        );
        assert!(
            matches!(&writes[1], Write::Code { address, value } if *address == target
                && *value == diorama_devnet::echo::front(diorama_devnet::echo::SENDER, side))
        );
        let words: Vec<(U256, U256)> = writes[2..]
            .iter()
            .map(|w| match w {
                Write::Storage {
                    address,
                    slot,
                    value,
                } if *address == target => (*slot, *value),
                other => panic!("not a storage write to the target: {other:?}"),
            })
            .collect();
        let expected: Vec<(U256, U256)> = [0u64, 0, 8, 0, 1, 0]
            .iter()
            .enumerate()
            .map(|(slot, value)| (U256::from(slot), U256::from(*value)))
            .collect();
        assert_eq!(words, expected);
    }

    /// WETH/USD's aggregator behind proxy `0x5f4e…8419` (its `aggregator()`,
    /// 2026-12-13).
    const TARGET: Address = address!("7d4E742018fb52E48b08BE73d041C18B21de6Fb5");
    /// WETH/USD's source round at 13:58Z on 2026-11-25 as the proxy names it:
    /// phase 7, aggregator round 36,364.
    const PROXY_ID: u128 = 129_127_208_515_966_897_676;
    /// The same round as the aggregator names it.
    const SOURCE_ID: u128 = 36_364;

    /// The proxy's id is the phase over the aggregator's: the runtime at the
    /// aggregator serves the low word.
    #[test]
    fn the_aggregator_id_is_the_proxy_ids_low_word() {
        assert_eq!(PROXY_ID >> 64, 7);
        assert_eq!(aggregator_round_id(PROXY_ID), SOURCE_ID);
        assert_eq!(aggregator_round_id(SOURCE_ID), SOURCE_ID);
    }

    fn round(answer: i128, updated_at: u64) -> Round {
        Round { answer, updated_at }
    }

    fn words(writes: &[Write]) -> Vec<(U256, U256)> {
        writes
            .iter()
            .map(|w| match w {
                Write::Storage {
                    address,
                    slot,
                    value,
                } if *address == TARGET => (*slot, *value),
                other => panic!("not a storage write to the target: {other:?}"),
            })
            .collect()
    }

    /// The history entry is where solc puts `mapping(uint256 => Round)` at
    /// slot 6: `keccak256(abi.encode(id, 6))` (value pinned with
    /// `cast index uint256 1 6`).
    #[test]
    fn the_history_entry_is_the_runtime_mapping_slot() {
        assert_eq!(
            history_entry(1),
            "0x3e5fec24aa4dc4e5aee2e025e51e1392c72a2500577559fae9665c6d52bd6a31"
                .parse::<U256>()
                .unwrap()
        );
    }

    /// DI-02: a superseded round stays readable. Publishing the next round
    /// copies the one the target serves into its history under its own id,
    /// and the new round is served one id later — where the guard reads a
    /// round's successor.
    #[test]
    fn a_publish_keeps_the_superseded_round_under_its_id() {
        let old = round(163_327_168_906, 1_795_613_519);
        let new = round(163_105_000_000, 1_795_617_119);
        let writes =
            round_writes(TARGET, Some((old, SOURCE_ID)), (new, Some(SOURCE_ID + 1))).unwrap();
        let entry = history_entry(SOURCE_ID);
        assert_eq!(
            words(&writes),
            vec![
                (entry, U256::from(163_327_168_906_u64)),
                (entry + U256::from(1), U256::from(1_795_613_519_u64)),
                (U256::from(SLOT_ANSWER), U256::from(163_105_000_000_u64)),
                (U256::from(SLOT_UPDATED_AT), U256::from(1_795_617_119_u64)),
                (U256::from(SLOT_ROUND), U256::from(SOURCE_ID + 1)),
            ]
        );
    }

    /// A fresh install serves nothing: the first round takes the source's id
    /// and leaves no history entry for the empty install words.
    #[test]
    fn the_first_round_takes_the_source_id() {
        let writes = round_writes(
            TARGET,
            Some((round(0, 0), 1)),
            (round(163_327_168_906, 1_795_613_519), Some(SOURCE_ID)),
        )
        .unwrap();
        assert_eq!(writes.len(), 3, "no history entry for an empty round");
        assert_eq!(
            words(&writes)[2],
            (U256::from(SLOT_ROUND), U256::from(SOURCE_ID))
        );
    }

    /// The ids are consecutive, because the guard finds a successor at
    /// `id + 1`: a source round the bridge never saw, or a scenario's round,
    /// still takes the served id plus one (the phase is the proxy's, never
    /// the aggregator's).
    #[test]
    fn ids_count_on_from_the_served_round() {
        let served = Some((round(1, 10), SOURCE_ID));
        assert_eq!(next_round_id(served, Some(SOURCE_ID + 3)), SOURCE_ID + 1);
        assert_eq!(next_round_id(served, None), SOURCE_ID + 1);
        assert_eq!(next_round_id(None, None), 1);
    }

    /// Law, end to end on a fork of the source (`DIORAMA_TEST_FORK_URL`, an
    /// Ethereum node serving recent state; CI has neither it nor anvil): with
    /// the runtime installed behind the front at WETH/USD's aggregator and a
    /// round written, the production proxy's own code reads that round
    /// through the front, the phase added to the aggregator's id; and the
    /// recorded update's three logs, echoed at the aggregator, read back
    /// byte for byte.
    #[tokio::test]
    #[ignore = "needs anvil and DIORAMA_TEST_FORK_URL; run with --ignored"]
    async fn the_production_proxy_reads_the_runtime_through_the_front() {
        use diorama_devnet::echo::{emit, Echo, SENDER};
        let url = std::env::var("DIORAMA_TEST_FORK_URL").expect("DIORAMA_TEST_FORK_URL names a source node");
        let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        let mut node = std::process::Command::new(home.join(".foundry/bin/anvil"))
            .args(["--port", "0", "--no-mining", "--fork-url", &url])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("anvil starts");
        let port = {
            use std::io::BufRead;
            let mut lines = std::io::BufReader::new(node.stdout.take().unwrap()).lines();
            let port = loop {
                let line = lines.next().expect("anvil listened").unwrap();
                if let Some(at) = line.strip_prefix("Listening on ") {
                    break at.rsplit(':').next().unwrap().trim().to_string();
                }
            };
            std::thread::spawn(move || lines.for_each(drop));
            port
        };
        let rpc = diorama_anvil::Rpc::new(&format!("http://127.0.0.1:{port}"), std::time::Duration::from_secs(60)).unwrap();
        let proxy = address!("5f4eC3Df9cbd43714FE2740f5E3616155c5b8419");
        assert_eq!(proxy_aggregator(&rpc, proxy).await.unwrap(), TARGET);
        let (_, proxy_id) = read_round(&rpc, proxy, None).await.unwrap();

        install(&rpc, TARGET, 8, 16).await.unwrap();
        assert!(is_installed(&rpc, TARGET, 8).await.unwrap());
        let round = round(163_327_168_906, 1_795_613_519);
        write_round(&rpc, TARGET, None, (round, Some(aggregator_round_id(proxy_id))), 16).await.unwrap();
        let (through_proxy, id) = read_round(&rpc, proxy, None).await.unwrap();
        assert_eq!(through_proxy, round, "the proxy's code reads the runtime at the aggregator");
        assert_eq!(id, proxy_id, "the phase over the aggregator's id");

        let file: serde_json::Value =
            serde_json::from_str(include_str!("../../../../devnet/fixtures/recorded-logs.json")).unwrap();
        let recorded: Vec<Echo> = file["chainlink"].as_array().unwrap()[..3]
            .iter()
            .map(|log| Echo {
                topics: log["topics"].as_array().unwrap().iter().map(|t| t.as_str().unwrap().parse().unwrap()).collect(),
                data: alloy_primitives::hex::decode(log["data"].as_str().unwrap()).unwrap().into(),
            })
            .collect();
        emit(&rpc, TARGET, SENDER, &recorded).await.unwrap();
        rpc.anvil_mine(1).await.unwrap();
        let head = rpc.block_number().await.unwrap();
        let logs = rpc.logs_range(&alloy_rpc_types_eth::Filter::new().address(TARGET), head, head).await.unwrap();
        let echoed: Vec<Echo> = logs.iter().map(|log| Echo::from(log.data())).collect();
        assert_eq!(echoed, recorded);
        let _ = node.kill();
        let _ = node.wait();
    }
}
