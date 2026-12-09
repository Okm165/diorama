//! Laws of the bridge's writes on the mirror's one write path
//! (`diorama_anvil::Rpc::write_confirmed`), against a node that holds a pool:
//! a write stalls when its fee cap is under the fee its next block takes
//! (the mirror's block takes its source's base fee, above what the latest
//! block reports), a same-nonce write replaces a pending one only for higher
//! fees, and a second mint of one message reverts as `usedNonces` makes it.
//! It takes key-signed writes (`eth_sendRawTransaction`) and node-signed
//! ones (`eth_sendTransaction`), and `anvil_mine` mines one block whatever
//! the fees (the attester's install reads it: `crate::attester`).
use super::tests_support::sample_raw_message;
use super::{receive_message_calldata, receipt, TxSender, Wallet};
use alloy_eips::eip2718::Decodable2718;
use alloy_primitives::{Address, Bytes, B256};
use axum::extract::State;
use axum::Json;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(crate) const GWEI: u128 = 1_000_000_000;

/// One write in the node's pool.
pub(crate) struct Pending {
    hash: B256,
    cap: u128,
    tip: u128,
    input: Bytes,
}

/// A node with a pool, mining one key's writes in nonce order.
#[derive(Default)]
pub(crate) struct Node {
    /// The base fee the latest block reports.
    pub(crate) base: u128,
    /// The cap a write must offer to be mined.
    pub(crate) floor: u128,
    /// The key's nonce on chain.
    pub(crate) nonce: u64,
    pool: BTreeMap<u64, Pending>,
    /// Mined writes: hash, nonce, status.
    pub(crate) mined: Vec<(B256, u64, bool)>,
    /// Mints per message (the receive call's input): the first succeeds,
    /// any later one reverts.
    minted: HashMap<Bytes, u32>,
}

impl Node {
    /// A node whose latest block reports `base` and whose next block takes
    /// writes offering `floor`.
    pub(crate) fn new(base: u128, floor: u128) -> Self {
        Self { base, floor, ..Self::default() }
    }

    /// Mine every write at the key's nonce that offers the floor.
    fn mine(&mut self) {
        while self.pool.get(&self.nonce).is_some_and(|p| p.cap >= self.floor) {
            self.mine_next();
        }
    }

    /// Mine the write at the key's nonce, whatever it offers (`anvil_mine`).
    fn mine_next(&mut self) {
        let Some(pending) = self.pool.remove(&self.nonce) else { return };
        let mints = self.minted.entry(pending.input).or_default();
        *mints += 1;
        self.mined.push((pending.hash, self.nonce, *mints == 1));
        self.nonce += 1;
    }

    /// `eth_sendTransaction`: the node signs, the request as sent.
    fn admit_request(&mut self, request: &Value) -> Result<Value, Value> {
        let quantity = |name: &str| request[name].as_str().map(|hex| u128::from_str_radix(hex.trim_start_matches("0x"), 16).expect("quantity"));
        let input: Bytes = request.get("input").or_else(|| request.get("data")).and_then(Value::as_str).unwrap_or("0x").parse().expect("input");
        let nonce = u64::try_from(quantity("nonce").expect("a pinned nonce")).expect("nonce");
        let hash = alloy_primitives::keccak256(request.to_string());
        let pending = Pending { hash, cap: quantity("maxFeePerGas").expect("a cap"), tip: quantity("maxPriorityFeePerGas").unwrap_or_default(), input };
        self.insert(nonce, pending)
    }

    /// `eth_sendRawTransaction`: a write at the key's nonce or later, a
    /// pending one at its nonce replaced only for higher fees.
    fn admit(&mut self, raw: &str) -> Result<Value, Value> {
        let bytes = alloy_primitives::hex::decode(raw).expect("hex");
        let envelope = alloy_consensus::TxEnvelope::decode_2718(&mut bytes.as_slice()).expect("EIP-2718");
        let alloy_consensus::TxEnvelope::Eip1559(signed) = envelope else { panic!("an EIP-1559 write") };
        let (tx, hash) = (signed.tx(), *signed.hash());
        let pending = Pending { hash, cap: tx.max_fee_per_gas, tip: tx.max_priority_fee_per_gas, input: tx.input.clone() };
        self.insert(tx.nonce, pending)
    }

    /// A write at the key's nonce or later; a pending one at its nonce is
    /// replaced only for higher fees.
    fn insert(&mut self, nonce: u64, pending: Pending) -> Result<Value, Value> {
        if nonce < self.nonce {
            return Err(json!({"code": -32003, "message": "nonce too low"}));
        }
        if let Some(old) = self.pool.get(&nonce) {
            if pending.cap <= old.cap || pending.tip <= old.tip {
                return Err(json!({"code": -32003, "message": "replacement transaction underpriced"}));
            }
        }
        let hash = pending.hash;
        self.pool.insert(nonce, pending);
        Ok(json!(hash))
    }

    fn receipt(&mut self, hash: B256) -> Value {
        self.mine();
        let Some((_, nonce, status)) = self.mined.iter().find(|(h, ..)| *h == hash) else { return Value::Null };
        json!({"type": "0x2", "status": if *status { "0x1" } else { "0x0" }, "cumulativeGasUsed": "0x5208",
            "logs": [], "logsBloom": format!("0x{}", "00".repeat(256)), "transactionHash": hash,
            "transactionIndex": "0x0", "blockHash": B256::repeat_byte(1), "blockNumber": format!("{:#x}", nonce + 1),
            "gasUsed": "0x5208", "effectiveGasPrice": "0x1", "from": Address::ZERO, "to": Address::ZERO, "contractAddress": null})
    }

    fn block(&self) -> Value {
        let zero = B256::ZERO;
        json!({"hash": B256::repeat_byte(2), "parentHash": zero, "sha3Uncles": zero, "miner": Address::ZERO,
            "stateRoot": zero, "transactionsRoot": zero, "receiptsRoot": zero,
            "logsBloom": format!("0x{}", "00".repeat(256)), "difficulty": "0x0", "number": format!("{:#x}", self.mined.len() + 1),
            "gasLimit": "0x1c9c380", "gasUsed": "0x0", "timestamp": "0x1", "extraData": "0x", "mixHash": zero,
            "nonce": "0x0000000000000000", "baseFeePerGas": format!("{:#x}", self.base), "uncles": [], "transactions": [], "size": "0x0"})
    }

    fn answer(&mut self, method: &str, params: &Value) -> Result<Value, Value> {
        let hex = |n: u128| json!(format!("{n:#x}"));
        Ok(match method {
            "eth_chainId" => json!("0x7a69"),
            "eth_blockNumber" => hex(self.mined.len() as u128 + 1),
            "eth_getBlockByNumber" => self.block(),
            "eth_maxPriorityFeePerGas" => hex(GWEI),
            "eth_getTransactionCount" => hex(u128::from(self.nonce)),
            "eth_estimateGas" => hex(100_000),
            "txpool_contentFrom" => {
                let pending: serde_json::Map<String, Value> = self.pool.iter()
                    .map(|(n, p)| (n.to_string(), json!({"maxFeePerGas": hex(p.cap), "maxPriorityFeePerGas": hex(p.tip)})))
                    .collect();
                json!({"pending": pending, "queued": {}})
            }
            "eth_sendRawTransaction" => return self.admit(params[0].as_str().expect("raw")),
            "eth_sendTransaction" => return self.admit_request(&params[0]),
            "anvil_mine" => {
                self.mine_next();
                Value::Null
            }
            "eth_getTransactionReceipt" => self.receipt(params[0].as_str().expect("hash").parse().expect("hash")),
            "debug_traceTransaction" => json!({"type": "CALL", "error": "execution reverted"}),
            other => return Err(json!({"code": -32601, "message": format!("{other} is not served")})),
        })
    }
}

async fn rpc(State(node): State<Arc<Mutex<Node>>>, Json(call): Json<Value>) -> Json<Value> {
    let method = call["method"].as_str().unwrap_or_default().to_string();
    let answer = node.lock().expect("node").answer(&method, &call["params"]);
    Json(match answer {
        Ok(result) => json!({"jsonrpc": "2.0", "id": call["id"], "result": result}),
        Err(error) => json!({"jsonrpc": "2.0", "id": call["id"], "error": error}),
    })
}

/// The node served on a local port, and a write client of it whose attempts
/// wait 400 ms each.
pub(crate) async fn serve(node: Node) -> (Arc<Mutex<Node>>, diorama_anvil::Rpc) {
    let node = Arc::new(Mutex::new(node));
    let app = axum::Router::new().route("/", axum::routing::post(rpc)).with_state(Arc::clone(&node));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    tokio::spawn(async move { axum::serve(listener, app).await });
    let rpc = diorama_anvil::Rpc::new(&url, Duration::from_secs(5)).expect("client");
    (node, rpc.with_write_wait(Duration::from_millis(400)))
}

fn mint() -> Bytes {
    receive_message_calldata(&sample_raw_message(), &Bytes::from(vec![1u8; 65]))
}

/// Law: a mint that stalls is replaced at its nonce and lands exactly once.
/// Priced at twice the reported base fee plus the tip (21 gwei) under a
/// block that takes 22, it sits in the pool; after the wait it is re-sent at
/// the same nonce with its fees raised an eighth (23.6 gwei) and mines; the
/// stalled hash never does, and the message is minted once. Sent again for
/// the same burn (a record lost in a restart), the write lands at the next
/// nonce and reverts: one burn, one mint, whatever the relayer re-sends.
#[tokio::test]
async fn a_mint_replaced_after_a_stall_lands_exactly_once() {
    let (node, rpc) = serve(Node { base: 10 * GWEI, floor: 22 * GWEI, ..Node::default() }).await;
    let sender = TxSender::new(Wallet::from_bytes([7u8; 32]).expect("key"));
    let transmitter = Address::repeat_byte(0x81);
    let mut sent = Vec::new();
    let landed = sender.send(&rpc, transmitter, &mint(), &mut |hash| sent.push(hash)).await.expect("the replacement mines");
    assert_eq!(sent.len(), 2, "one stall, one replacement: {sent:?}");
    assert_eq!(landed.transaction_hash, sent[1]);
    assert!(receipt(&rpc, sent[0]).await.expect("read").is_none(), "the stalled write never mined");
    {
        let node = node.lock().expect("node");
        assert_eq!(node.mined, vec![(sent[1], 0, true)], "one write at nonce 0, a mint");
        assert_eq!(node.minted[&mint()], 1);
        assert!(node.pool.is_empty(), "nothing left queued behind it");
    }
    let again = sender.send(&rpc, transmitter, &mint(), &mut |_| {}).await;
    assert!(
        matches!(again, Err(crate::Error::Rpc(diorama_anvil::Error::WriteReverted { .. }))),
        "a second relay of the burn reverts: {again:?}"
    );
    let node = node.lock().expect("node");
    assert_eq!(node.mined.iter().filter(|(.., status)| *status).count(), 1, "minted once");
    assert_eq!(node.nonce, 2);
}

/// Law: a write of the key still pending at its nonce (one an earlier
/// process left, priced under the block) is outbid, not queued behind:
/// the new write takes its nonce at fees past the stuck one's and mines;
/// the stuck one never does.
#[tokio::test]
async fn a_write_outbids_its_keys_stuck_write_instead_of_queueing_behind() {
    let stuck = Pending { hash: B256::repeat_byte(0x5c), cap: 21_500_000_000, tip: GWEI, input: Bytes::from_static(b"old") };
    let node = Node { base: 10 * GWEI, floor: 22 * GWEI, pool: BTreeMap::from([(0, stuck)]), ..Node::default() };
    let (node, rpc) = serve(node).await;
    let sender = TxSender::new(Wallet::from_bytes([7u8; 32]).expect("key"));
    let mut sent = Vec::new();
    let landed = sender.send(&rpc, Address::repeat_byte(0x81), &mint(), &mut |hash| sent.push(hash)).await.expect("mines");
    assert_eq!(sent, vec![landed.transaction_hash], "mined at its first send");
    let node = node.lock().expect("node");
    assert_eq!(node.mined, vec![(sent[0], 0, true)], "at the stuck write's nonce, in its place");
    assert!(node.pool.is_empty());
}
