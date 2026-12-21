//! The shadow scan's loss path, against a scripted node: blocks whose history
//! anvil has pruned (`--prune-history`) cannot be traced, so the walk finds
//! the window's edge, names the lost range in one ERROR, marks the blocks the
//! window still holds and moves the watermark past the range.

use super::scan_range;
use crate::plane::Plane;
use alloy_primitives::{Address, B256};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

/// A node whose every block `1..=head` carries one transaction from its own
/// sender ([`sender`]), and which holds the state after block `oldest` and
/// every later one (anvil's `--prune-history` window). A state read at a
/// block reads the state after it; a trace of block `n` replays the state
/// after `n - 1`. So the first block it can trace is `oldest + 1`, and every
/// read older than that gets anvil's pruned-history refusal.
#[derive(Clone, Copy)]
struct Pruned {
    head: u64,
    oldest: u64,
}

/// Block `n`'s one sender.
fn sender(n: u64) -> Address {
    Address::left_padding_from(&n.to_be_bytes())
}

/// Block `n`'s one transaction's hash (its number, as a word).
fn tx_hash(n: u64) -> B256 {
    B256::left_padding_from(&n.to_be_bytes())
}

/// Anvil's answer to a read below its history window (the error text the
/// classifier keys on, `Error::is_history_unavailable`).
const PRUNED: &str = "historical state needed to replay";

impl Pruned {
    fn tx(n: u64) -> Value {
        json!({"type": "0x0", "hash": tx_hash(n), "nonce": "0x0", "blockHash": B256::with_last_byte(1),
            "blockNumber": format!("{n:#x}"), "transactionIndex": "0x0", "from": sender(n),
            "to": Address::with_last_byte(0xee), "value": "0x0", "gasPrice": "0x1", "gas": "0x5208",
            "input": "0x", "v": "0x1b", "r": "0x1", "s": "0x1"})
    }

    fn block(n: u64) -> Value {
        let zero = B256::ZERO;
        json!({"hash": B256::left_padding_from(&(n + 1_000).to_be_bytes()), "parentHash": zero, "sha3Uncles": zero,
            "miner": Address::ZERO, "stateRoot": zero, "transactionsRoot": zero, "receiptsRoot": zero,
            "logsBloom": format!("0x{}", "00".repeat(256)), "difficulty": "0x0", "number": format!("{n:#x}"),
            "gasLimit": "0x1c9c380", "gasUsed": "0x5208", "timestamp": format!("{:#x}", 1_700_000_000 + n),
            "extraData": "0x", "mixHash": zero, "nonce": "0x0000000000000000", "baseFeePerGas": "0x1",
            "uncles": [], "transactions": [Self::tx(n)], "size": "0x0"})
    }

    /// The block a call names: a tx hash is its block's number.
    fn number(param: &Value) -> u64 {
        let text = param.as_str().unwrap_or_default().trim_start_matches("0x");
        u64::from_str_radix(text.trim_start_matches('0'), 16).unwrap_or(0)
    }

    fn answer(self, call: &Value) -> Value {
        let (method, params) = (call["method"].as_str().unwrap_or_default(), &call["params"]);
        // The state a call replays: a trace, its block's parent's.
        let state = match method {
            "debug_traceTransaction" => Some(Self::number(&params[0]).saturating_sub(1)),
            "eth_getStorageAt" => Some(Self::number(&params[2])),
            _ => None,
        };
        if state.is_some_and(|n| n < self.oldest) {
            return json!({"jsonrpc": "2.0", "id": call["id"], "error": {"code": -32000, "message": PRUNED}});
        }
        let result = match method {
            "eth_getBlockByNumber" => match Self::number(&params[0]) {
                n if (1..=self.head).contains(&n) => Self::block(n),
                _ => Value::Null,
            },
            "debug_traceTransaction" => json!({"pre": {}, "post": {}}),
            "eth_getStorageAt" => json!(B256::ZERO),
            _ => Value::Null,
        };
        json!({"jsonrpc": "2.0", "id": call["id"], "result": result})
    }

    /// Serve the node on a local port. IO: a listener, for the test's life.
    async fn serve(self) -> diorama_anvil::Rpc {
        let router = axum::Router::new().route(
            "/",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| async move {
                axum::Json(match body {
                    Value::Array(calls) => Value::Array(calls.iter().map(|call| self.answer(call)).collect()),
                    call => self.answer(&call),
                })
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        diorama_anvil::Rpc::new(&url, std::time::Duration::from_secs(5)).unwrap()
    }
}

/// The log lines a test's subscriber wrote.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Self;
    fn make_writer(&'a self) -> Self {
        self.clone()
    }
}

/// Law (C5's loss path, 2026-12-21): a walk from a watermark below anvil's
/// history window loses the blocks the window no longer holds. It names them
/// in ONE ERROR (`lost_from` = the first unscanned block, `lost_to` = the
/// last block below the window's edge, `pruned` = how many), marks every
/// block the window still holds, and moves the watermark to the walk's end
/// (walking the lost range again cannot succeed), and the walk ends.
#[tokio::test]
async fn a_walk_below_the_history_window_names_the_lost_range_once_at_error() {
    // State from block 100 on: blocks 101..=140 can be traced, 11..=100 are lost.
    let node = Pruned { head: 140, oldest: 100 };
    let rpc = node.serve().await;
    let dir = crate::test_dir("scan-loss");
    let _ = std::fs::remove_dir_all(&dir);
    let plane = Plane::open(&dir, dir.join("journal"), 16, &[]).unwrap();
    plane.shadow_scanned_upto.store(10, Ordering::Relaxed);
    let logs = Captured::default();
    let subscriber = tracing_subscriber::fmt().with_writer(logs.clone()).with_ansi(false).finish();
    let walk = {
        let _guard = tracing::subscriber::set_default(subscriber);
        // The walk ends: an edge search that lands inside the lost range would
        // re-walk its first block forever.
        tokio::time::timeout(std::time::Duration::from_secs(10), scan_range(&plane, &rpc, 10, node.head))
            .await
            .expect("the walk ends")
            .unwrap()
    };
    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    let lost: Vec<&str> = text.lines().filter(|line| line.contains("history window")).collect();
    assert_eq!(lost.len(), 1, "one summary for the walk: {text}");
    assert!(lost[0].contains("ERROR"), "a loss is an ERROR: {}", lost[0]);
    for field in ["pruned=90", "lost_from=11", "lost_to=100"] {
        assert!(lost[0].contains(field), "the summary names {field}: {}", lost[0]);
    }
    assert_eq!(plane.shadow_scanned_upto.load(Ordering::Relaxed), node.head, "the watermark passes the lost range");
    assert_eq!(walk.walked, node.head - node.oldest, "every block the window can trace is walked");
    let shadow = plane.shadow.lock().unwrap();
    for n in node.oldest + 1..=node.head {
        assert!(shadow.accounts.contains(&sender(n)), "block {n}'s sender is marked");
    }
}
