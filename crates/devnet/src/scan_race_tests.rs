//! Two scanners of one chain (the profile's shadow loop and the applier's
//! inline scan) share one watermark: a block one of them has walked is not
//! traced again by the other, even when both start at once.

use super::scan_range;
use crate::plane::Plane;
use alloy_primitives::{Address, B256};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// A node whose block 101 carries one devnet transaction; its trace answers
/// an empty diff after `TRACE_MS` (a trace is anvil's slowest read), and the
/// node counts the traces it served.
#[derive(Clone, Default)]
struct Counting {
    traces: Arc<AtomicUsize>,
}

const TRACE_MS: u64 = 100;

fn block(n: u64) -> Value {
    let zero = B256::ZERO;
    let hash = B256::with_last_byte(1);
    let txs = if n == 101 {
        vec![json!({"type": "0x0", "hash": B256::with_last_byte(0x7e), "nonce": "0x0", "blockHash": hash,
            "blockNumber": format!("{n:#x}"), "transactionIndex": "0x0", "from": Address::with_last_byte(0x5e),
            "to": Address::with_last_byte(0xee), "value": "0x0", "gasPrice": "0x1", "gas": "0x5208",
            "input": "0x", "v": "0x1b", "r": "0x1", "s": "0x1"})]
    } else {
        Vec::new()
    };
    json!({"hash": hash, "parentHash": zero, "sha3Uncles": zero, "miner": Address::ZERO, "stateRoot": zero,
        "transactionsRoot": zero, "receiptsRoot": zero, "logsBloom": format!("0x{}", "00".repeat(256)),
        "difficulty": "0x0", "number": format!("{n:#x}"), "gasLimit": "0x1c9c380", "gasUsed": "0x0",
        "timestamp": format!("{:#x}", 1_700_000_000 + n), "extraData": "0x", "mixHash": zero,
        "nonce": "0x0000000000000000", "baseFeePerGas": "0x1", "uncles": [], "transactions": txs, "size": "0x0"})
}

impl Counting {
    async fn answer(&self, call: &Value) -> Value {
        let result = match call["method"].as_str().unwrap_or_default() {
            "eth_getBlockByNumber" => {
                let n = u64::from_str_radix(call["params"][0].as_str().unwrap_or_default().trim_start_matches("0x"), 16);
                n.map_or(Value::Null, block)
            }
            "debug_traceTransaction" => {
                self.traces.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(TRACE_MS)).await;
                json!({"pre": {}, "post": {}})
            }
            _ => Value::Null,
        };
        json!({"jsonrpc": "2.0", "id": call["id"], "result": result})
    }

    /// Serve the node on a local port. IO: a listener, for the test's life.
    async fn serve(&self) -> diorama_anvil::Rpc {
        let node = self.clone();
        let router = axum::Router::new().route(
            "/",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let node = node.clone();
                async move {
                    axum::Json(match body {
                        Value::Array(calls) => {
                            let mut answers = Vec::new();
                            for call in &calls {
                                answers.push(node.answer(call).await);
                            }
                            Value::Array(answers)
                        }
                        call => node.answer(&call).await,
                    })
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        diorama_anvil::Rpc::new(&url, Duration::from_secs(5)).unwrap()
    }
}

/// Law (2026-12-21, the race left by 115bbe1): the shadow loop and an
/// apply's inline scan read the same watermark (100) and both walk to the
/// head (101) at once. Block 101 is traced once: one walk marks it, the
/// other finds the watermark already past it. Both walks end with the
/// watermark at 101.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_scanners_starting_at_once_trace_a_block_once() {
    let node = Counting::default();
    let rpc = node.serve().await;
    let dir = crate::test_dir("scan-race");
    let _ = std::fs::remove_dir_all(&dir);
    let plane = Plane::open(&dir, dir.join("journal"), 16, &[]).unwrap();
    plane.shadow_scanned_upto.store(100, Ordering::Relaxed);
    let (shadow_loop, inline) = tokio::join!(scan_range(&plane, &rpc, 100, 101), scan_range(&plane, &rpc, 100, 101));
    shadow_loop.unwrap();
    inline.unwrap();
    assert_eq!(node.traces.load(Ordering::SeqCst), 1, "block 101 is traced once");
    assert_eq!(plane.shadow_scanned_upto.load(Ordering::Relaxed), 101);
}
