//! Laws of the bridge's pass against a fake HyperEVM node: what a block does
//! is on the chain's reads by its next block, and the backlog is named.
use super::*;
use alloy_sol_types::SolValue;
use serde_json::{json, Value};

const HEAD: u64 = 4;
/// The block that carries the new account's deposit.
const DEPOSIT: u64 = 2;
const NEWCOMER: Address = Address::repeat_byte(0xc3);

fn word(n: u64, tag: u8) -> String {
    let mut bytes = [0u8; 32];
    bytes[0] = tag;
    bytes[24..].copy_from_slice(&n.to_be_bytes());
    format!("0x{}", alloy_primitives::hex::encode(bytes))
}

fn hex(n: u64) -> String {
    format!("{n:#x}")
}

/// A block's JSON: block `DEPOSIT` carries one transaction, a 1 HYPE send to
/// the HYPE system contract by the newcomer (full or by hash).
fn block(n: u64, full: bool) -> Value {
    let txs = if n == DEPOSIT {
        let hash = word(n, 0x7a);
        if full {
            json!([{
                "hash": hash, "nonce": "0x0", "blockHash": word(n, 0xb1), "blockNumber": hex(n),
                "transactionIndex": "0x0", "from": NEWCOMER, "to": system::HYPE_SYSTEM,
                "value": "0xde0b6b3a7640000", "gasPrice": "0x1", "gas": "0x5208", "input": "0x",
                "v": "0x1b", "r": word(1, 0x11), "s": word(1, 0x22), "type": "0x0"
            }])
        } else {
            json!([hash])
        }
    } else {
        json!([])
    };
    json!({
        "hash": word(n, 0xb1), "parentHash": word(n.saturating_sub(1), 0xb1), "sha3Uncles": word(0, 0),
        "miner": Address::ZERO, "stateRoot": word(0, 0), "transactionsRoot": word(0, 0), "receiptsRoot": word(0, 0),
        "logsBloom": format!("0x{}", "00".repeat(256)), "difficulty": "0x0", "number": hex(n),
        "gasLimit": "0x1c9c380", "gasUsed": "0x0", "timestamp": hex(1_796_900_000 + n), "extraData": "0x",
        "mixHash": word(0, 0), "nonce": "0x0000000000000000", "baseFeePerGas": "0x1", "uncles": [],
        "transactions": txs
    })
}

/// The deposit's receipt: the system contract's `Received(newcomer, 1 HYPE)`.
fn receipts(n: u64) -> Value {
    if n != DEPOSIT {
        return json!([]);
    }
    let received = alloy_primitives::keccak256("Received(address,uint256)");
    json!([{
        "transactionHash": word(n, 0x7a), "transactionIndex": "0x0", "blockHash": word(n, 0xb1),
        "blockNumber": hex(n), "from": NEWCOMER, "to": system::HYPE_SYSTEM, "gasUsed": "0x5208",
        "cumulativeGasUsed": "0x5208", "effectiveGasPrice": "0x1", "contractAddress": null, "status": "0x1",
        "type": "0x0", "logsBloom": format!("0x{}", "00".repeat(256)),
        "logs": [{
            "address": system::HYPE_SYSTEM, "topics": [received, NEWCOMER.into_word()],
            "data": format!("0x{}", alloy_primitives::hex::encode(U256::from(10u64).pow(U256::from(18u64)).abi_encode())),
            "blockHash": word(n, 0xb1), "blockNumber": hex(n), "transactionHash": word(n, 0x7a),
            "transactionIndex": "0x0", "logIndex": "0x0", "removed": false
        }]
    }])
}

type Calls = Arc<std::sync::Mutex<Vec<String>>>;

/// The heads the node answers `eth_blockNumber` with, in turn; the last one
/// stays.
type Heads = Arc<std::sync::Mutex<std::collections::VecDeque<u64>>>;

fn heads(values: &[u64]) -> Heads {
    Arc::new(std::sync::Mutex::new(values.iter().copied().collect()))
}

fn next_head(heads: &Heads) -> u64 {
    let mut heads = heads.lock().unwrap();
    if heads.len() > 1 {
        heads.pop_front().unwrap_or(HEAD)
    } else {
        heads.front().copied().unwrap_or(HEAD)
    }
}

/// The node: answers the bridge's reads and records every call in order.
async fn node(calls: Calls, heads: Heads, body: Value) -> Value {
    let method = body["method"].as_str().unwrap_or_default().to_string();
    let params = &body["params"];
    let block_of = |v: &Value| u64::from_str_radix(v.as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or(0);
    let result = match method.as_str() {
        "eth_blockNumber" => json!(hex(next_head(&heads))),
        "eth_getBlockByNumber" => block(block_of(&params[0]), params[1].as_bool().unwrap_or(false)),
        "eth_getBlockReceipts" => receipts(block_of(&params[0])),
        "debug_traceBlockByNumber" => json!([]),
        "anvil_nodeInfo" => json!({
            "currentBlockNumber": hex(HEAD), "currentBlockTimestamp": 1_796_900_004u64, "currentBlockHash": word(HEAD, 0xb1),
            "hardFork": "Cancun", "transactionOrder": "fifo",
            "environment": {"baseFee": "0x1", "chainId": 900_000_999u64, "gasLimit": "0x1c9c380", "gasPrice": "0x1"},
            "forkConfig": {"forkBlockNumber": null, "forkRetryBackoff": 1000}, "network": "ethereum"
        }),
        "eth_getCode" => json!("0x"),
        "anvil_setCode" | "anvil_setStorageAt" => Value::Null,
        _ => Value::Null,
    };
    let summary = match method.as_str() {
        "eth_getBlockByNumber" => format!("block {} {}", block_of(&params[0]), params[1]),
        "anvil_setStorageAt" => format!("store {} {}", params[0].as_str().unwrap_or_default().to_lowercase(), params[1]),
        other => other.to_string(),
    };
    calls.lock().unwrap().push(summary);
    json!({"jsonrpc": "2.0", "id": body["id"], "result": result})
}

fn spot_token(name: &str, index: u32) -> crate::wire::SpotToken {
    crate::wire::SpotToken {
        name: name.into(),
        sz_decimals: 2,
        wei_decimals: 8,
        index,
        is_canonical: true,
        evm_contract: None,
        token_id: None,
        full_name: None,
        deployer_trading_fee_share: rust_decimal::Decimal::ZERO,
    }
}

/// Law: what a block does is on the chain's reads by its next block. The
/// newcomer's deposit in block 2 creates its HyperCore account, and the
/// bridge writes `coreUserExists(newcomer) = true` into the precompile before
/// it reads block 3, not once the pass ends (2026-12-10 19:48-19:50Z: a pass
/// 90 s long left 38 activation sends reading false until its end).
/// The fake node on a local port: its URL.
async fn serve(calls: Calls, heads: Heads) -> String {
    let app = axum::Router::new().route(
        "/",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let (calls, heads) = (calls.clone(), heads.clone());
            async move { axum::Json(node(calls, heads, body).await) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    url
}

/// A bridge over the node at `url`, its cursor at `cursor`, the engine `sim`.
fn bridge_over(url: &str, sim: Arc<crate::sim::Sim>, cursor: u64, metrics: Arc<GatewayMetrics>) -> Gateway {
    let feed = Arc::new(MarketFeed::memory(Vec::new()));
    feed.put_spot_meta(crate::wire::SpotMeta { tokens: vec![spot_token("USDC", 0), spot_token("HYPE", 150)], universe: Vec::new() });
    let at = Arc::new(ChainCursor::default());
    at.set(cursor);
    Gateway::new(
        diorama_anvil::Rpc::new(url, Duration::from_secs(5)).unwrap(),
        (sim, at),
        feed,
        metrics,
        GatewayPolicy { poll: Duration::from_secs(1), system_gas_stipend: U256::ZERO },
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_account_a_block_creates_exists_before_the_next_block_is_read() {
    let calls: Calls = Arc::default();
    let url = serve(calls.clone(), heads(&[HEAD])).await;
    let bridge = bridge_over(&url, Arc::new(crate::sim::memory()), 1, Arc::new(GatewayMetrics::default()));
    bridge.pass().await.unwrap();

    let calls = calls.lock().unwrap().clone();
    let exists = precompiles::Answer::new(precompiles::USER_EXISTS, (NEWCOMER,).abi_encode_params(), true.abi_encode());
    let is_exists = |c: &String| {
        let mut parts = c.split(' ');
        parts.next() == Some("store")
            && parts.next().and_then(|t| t.parse::<Address>().ok()) == Some(exists.target)
            && parts.next().and_then(|slot| slot.trim_matches('"').parse::<U256>().ok()) == Some(exists.slot())
    };
    let written = calls.iter().position(is_exists).unwrap_or_else(|| panic!("never written: {calls:#?}"));
    let next = calls.iter().position(|c| c == "block 3 true").expect("block 3 read");
    assert!(written < next, "coreUserExists written at call {written}, block 3 read at {next}: {calls:#?}");
}

/// Law: the backlog's episode is named once each way: behind from
/// `BEHIND_BLOCKS` blocks (its peak kept), caught up at one block or less.
#[test]
fn the_backlog_falls_behind_and_catches_up_once_each() {
    assert_eq!(backlog_transition(0, 3), (0, None), "a short backlog is not behind");
    assert_eq!(backlog_transition(0, BEHIND_BLOCKS), (BEHIND_BLOCKS, Some(true)), "behind");
    assert_eq!(backlog_transition(BEHIND_BLOCKS, 57), (57, None), "still behind: the peak rises");
    assert_eq!(backlog_transition(57, 20), (57, None), "still behind: the peak stays");
    assert_eq!(backlog_transition(57, 1), (0, Some(false)), "caught up");
}

/// Law: only a block that applied something is saved, and its save is done
/// before the next block is read; empty blocks cause no save (2026-12-11
/// 05:49-06:11Z: a durable save after every block, 4 of 1,374 of them with a
/// transaction, held the bridge 4-6 min behind on a contended disk).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_block_that_applied_something_is_saved_before_the_next_is_read() {
    let calls: Calls = Arc::default();
    let url = serve(calls.clone(), heads(&[HEAD])).await;
    let journal = calls.clone();
    let saver: diorama_market::engine::Saver = Box::new(move |_| {
        journal.lock().unwrap().push("save".to_string());
        Ok(())
    });
    let sim = Arc::new(crate::sim::Sim::new(Default::default(), Some(saver), (16, crate::rules::rules()), crate::now_ms));
    bridge_over(&url, sim.clone(), 1, Arc::new(GatewayMetrics::default())).pass().await.unwrap();
    let log = calls.lock().unwrap().clone();
    let written: Vec<usize> = log.iter().enumerate().filter(|(_, c)| *c == "save").map(|(i, _)| i).collect();
    assert_eq!(written.len(), 1, "one save, for the one block that applied (block {DEPOSIT}): {log:#?}");
    let next = log.iter().position(|c| c == "block 3 true").expect("block 3 read");
    assert!(written[0] < next, "the deposit's block saved at call {}, block 3 read at {next}: {log:#?}", written[0]);

    calls.lock().unwrap().clear();
    bridge_over(&url, sim, DEPOSIT, Arc::new(GatewayMetrics::default())).pass().await.unwrap();
    let log = calls.lock().unwrap().clone();
    assert!(!log.iter().any(|c| c == "save"), "empty blocks 3-{HEAD} saved: {log:#?}");
}

/// Law: the lag gauge moves with every block of a pass, the chain's head
/// re-read every `HEAD_REREAD_BLOCKS` blocks, and does not hold the pass
/// start's backlog (2026-12-11 06:05-06:11Z: it read 239 for six minutes
/// while the bridge fell to 363 behind). A pass from block 1 to the head 25,
/// the chain at 30 by the first re-read, ends reading 5 behind, not 24.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_lag_gauge_moves_with_every_block_of_a_pass() {
    let calls: Calls = Arc::default();
    let url = serve(calls.clone(), heads(&[25, 30])).await;
    let metrics = Arc::new(GatewayMetrics::default());
    bridge_over(&url, Arc::new(crate::sim::memory()), 1, metrics.clone()).pass().await.unwrap();
    assert_eq!(metrics.lag_blocks(), 5, "the gauge after block 25 with the head re-read at 30");
}
