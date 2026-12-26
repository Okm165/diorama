//! A local JSON-RPC node for the drivers' laws: a chain of numbered blocks,
//! each with its hash and its `mixHash`, a head, (a fork) its pin, and the
//! storage words written to it. It answers the reads a driver makes of its
//! source or of its fork, accepts every write but the one it is told to
//! refuse, and records the method of each call in order.
use alloy_primitives::{Address, B256, U256};
use diorama_anvil::Rpc;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// One block's identity: its hash and the `mixHash` (`prevRandao`) it
/// carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Marked {
    pub hash: B256,
    pub mix: B256,
}

/// The chain a fake node serves.
#[derive(Debug, Default)]
pub(crate) struct Chain {
    pub head: u64,
    /// The block the `finalized` tag answers (`None`: the head).
    pub finalized: Option<u64>,
    /// The fork pin `anvil_nodeInfo` answers (`None`: not a fork).
    pub pin: Option<u64>,
    pub blocks: BTreeMap<u64, Marked>,
    /// The storage words `anvil_setStorageAt` wrote (an unwritten word reads
    /// zero).
    pub storage: BTreeMap<(Address, U256), B256>,
    /// A method the node answers with an error.
    pub refused: Option<&'static str>,
    /// The next call of this method is answered only after [`STALL`]: a
    /// node that does not answer within a client's timeout, once.
    pub stall_once: Option<&'static str>,
    /// The blocks that carry one transaction (a devnet tx; [`devnet_tx`]),
    /// whose trace answers an empty state diff.
    pub txs: std::collections::BTreeSet<u64>,
    /// The method of every call, in order.
    pub calls: Vec<String>,
}

/// Block `n`'s one devnet transaction (in a block hashed `block`): from an
/// account of its own, a plain call with no value.
pub(crate) fn devnet_tx(n: u64, block: B256) -> Value {
    json!({"type": "0x0", "hash": word(0x7e, n), "nonce": "0x0", "blockHash": block,
        "blockNumber": format!("{n:#x}"), "transactionIndex": "0x0", "from": Address::from_word(word(0x5e, n)),
        "to": Address::with_last_byte(0xee), "value": "0x0", "gasPrice": "0x1", "gas": "0x5208",
        "input": "0x", "v": "0x1b", "r": "0x1", "s": "0x1"})
}

/// A word that names `n` under `tag`: distinct for distinct pairs.
pub(crate) fn word(tag: u8, n: u64) -> B256 {
    let mut bytes = [0u8; 32];
    bytes[0] = tag;
    bytes[24..].copy_from_slice(&n.to_be_bytes());
    B256::from(bytes)
}

impl Chain {
    /// A chain whose blocks `from..=head` are hashed under `tag` and carry
    /// `mix(n)`.
    pub(crate) fn of(tag: u8, blocks: std::ops::RangeInclusive<u64>, mix: impl Fn(u64) -> B256) -> Self {
        let head = *blocks.end();
        Self {
            head,
            finalized: None,
            pin: None,
            blocks: blocks.map(|n| (n, Marked { hash: word(tag, n), mix: mix(n) })).collect(),
            ..Self::default()
        }
    }

    fn block(&self, n: u64) -> Value {
        let Some(marked) = self.blocks.get(&n).filter(|_| n <= self.head) else {
            return Value::Null;
        };
        let parent = n.checked_sub(1).and_then(|p| self.blocks.get(&p)).map_or(B256::ZERO, |p| p.hash);
        let zero = B256::ZERO;
        json!({"hash": marked.hash, "parentHash": parent, "sha3Uncles": zero, "miner": Address::ZERO,
            "stateRoot": zero, "transactionsRoot": zero, "receiptsRoot": zero,
            "logsBloom": format!("0x{}", "00".repeat(256)), "difficulty": "0x0", "number": format!("{n:#x}"),
            "gasLimit": "0x1c9c380", "gasUsed": "0x0", "timestamp": format!("{:#x}", 1_700_000_000 + n * 12), "extraData": "0x",
            "mixHash": marked.mix, "nonce": "0x0000000000000000", "baseFeePerGas": "0x1", "uncles": [],
            "transactions": if self.txs.contains(&n) { vec![devnet_tx(n, marked.hash)] } else { Vec::new() }, "size": "0x0"})
    }

    /// The storage key a call names: its address and its slot, whichever of
    /// the two spellings (a quantity, a 32-byte word) the method takes.
    fn key(call: &Value) -> Option<(Address, U256)> {
        let address = call["params"][0].as_str()?.parse().ok()?;
        let slot = U256::from_str_radix(call["params"][1].as_str()?.trim_start_matches("0x"), 16).ok()?;
        Some((address, slot))
    }

    fn answer(&mut self, call: &Value) -> Value {
        let method = call["method"].as_str().unwrap_or_default().to_string();
        if self.refused == Some(method.as_str()) {
            self.calls.push(method);
            return json!({"jsonrpc": "2.0", "id": call["id"], "error": {"code": -32000, "message": "refused"}});
        }
        let result = match method.as_str() {
            "eth_getStorageAt" => json!(Self::key(call).and_then(|key| self.storage.get(&key).copied()).unwrap_or_default()),
            "anvil_setStorageAt" => {
                if let (Some(key), Some(value)) = (Self::key(call), call["params"][2].as_str().and_then(|word| word.parse().ok())) {
                    self.storage.insert(key, value);
                }
                Value::Null
            }
            "eth_chainId" => json!("0x1"),
            "debug_traceTransaction" => json!({"pre": {}, "post": {}}),
            "eth_blockNumber" => json!(format!("{:#x}", self.head)),
            "eth_getBlockByNumber" => match call["params"][0].as_str().unwrap_or_default() {
                "latest" | "safe" => self.block(self.head),
                "finalized" => self.block(self.finalized.unwrap_or(self.head)),
                n => self.block(u64::from_str_radix(n.trim_start_matches("0x"), 16).unwrap_or(u64::MAX)),
            },
            "anvil_nodeInfo" => json!({
                "currentBlockNumber": format!("{:#x}", self.head), "currentBlockTimestamp": 1_700_000_000u64, "currentBlockHash": B256::ZERO,
                "hardFork": "Cancun", "transactionOrder": "fifo",
                "environment": {"baseFee": "0x1", "chainId": 1u64, "gasLimit": "0x1c9c380", "gasPrice": "0x1"},
                "forkConfig": {"forkUrl": self.pin.map(|_| "http://source.invalid"), "forkBlockNumber": self.pin, "forkRetryBackoff": 1000}
            }),
            _ => Value::Null,
        };
        self.calls.push(method);
        json!({"jsonrpc": "2.0", "id": call["id"], "result": result})
    }
}

/// How long a [`Chain::stall_once`] call waits before its answer.
pub(crate) const STALL: Duration = Duration::from_secs(2);

/// A fake node serving one [`Chain`] on a local port.
pub(crate) struct FakeNode {
    pub url: String,
    chain: Arc<Mutex<Chain>>,
}

impl FakeNode {
    /// Serve `chain`. IO: a local listener, for the test's life.
    pub(crate) async fn start(chain: Chain) -> Self {
        let chain = Arc::new(Mutex::new(chain));
        let served = chain.clone();
        let router = axum::Router::new().route(
            "/",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let served = served.clone();
                async move {
                    let stall = {
                        let mut chain = served.lock().unwrap();
                        let named = body["method"].as_str().is_some_and(|m| chain.stall_once == Some(m));
                        named && chain.stall_once.take().is_some()
                    };
                    if stall {
                        tokio::time::sleep(STALL).await;
                    }
                    let mut chain = served.lock().unwrap();
                    axum::Json(match body {
                        Value::Array(calls) => Value::Array(calls.iter().map(|call| chain.answer(call)).collect()),
                        call => chain.answer(&call),
                    })
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        Self { url, chain }
    }

    /// The chain, to read what it was asked or to move it.
    pub(crate) fn chain(&self) -> MutexGuard<'_, Chain> {
        self.chain.lock().unwrap()
    }

    /// How many calls of `method` the node has answered.
    pub(crate) fn count(&self, method: &str) -> usize {
        self.chain().calls.iter().filter(|call| *call == method).count()
    }

    /// A client of the node.
    pub(crate) fn rpc(&self) -> Rpc {
        Rpc::new(&self.url, Duration::from_secs(5)).unwrap()
    }
}
