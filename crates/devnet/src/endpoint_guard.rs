//! `endpoint-guard` — the chain's endpoint as its clients reach it.
//!
//! Why this exists
//! ---------------
//! A real chain's public endpoint refuses an `eth_getLogs` wider than its
//! range at once; anvil answers any range. A client that never meets the
//! refusal on the mirror would meet it first on the chain, and stall there.
//! Measured 2026-12-10 on rpc.hyperliquid.xyz/evm: a range with `to - from`
//! 1,001 is refused, `{"code":-32602,"message":"query exceeds max block
//! range 1000"}`, and 1,000 is not (Hyperliquid's docs say "up to 50 blocks
//! in query range"; the endpoint answered 52).
//!
//! What it does
//! ------------
//! It stands in front of the unit's anvil (its own rolling Deployment,
//! `k8s/kinds/chain/endpoint-guard.yaml`, reaching anvil through the chain's
//! node Service; the chain's Service port points at it) and refuses, as reth does, an
//! `eth_getLogs` whose `to - from` exceeds the chain's `max_block_range` (its
//! `[chains]` row): reth's `QueryExceedsMaxBlocks`, -32602, "query exceeds
//! max block range N", HTTP 200, the call's own id. A refused range never
//! reaches anvil. Tags are resolved by asking anvil for the block; a
//! `blockHash` filter is one block. A batch is answered item by item, the
//! refused items here and the rest by anvil, in the batch's order. Over a
//! WebSocket (anvil serves its subscriptions on the same port) a refused
//! call is answered on the socket and never sent on; a batch frame with a
//! refused item is answered in two frames, the refusals first (a known
//! difference: the real endpoint answers one). It refuses, the same way and
//! at the same places, every call in a node-only namespace ([`NODE_ONLY`]:
//! anvil_, evm_, hardhat_, debug_) with reth's -32601 "Method not found":
//! a real chain's endpoint serves no cheatcode, and the guard is what a
//! consumer is given (26 Dec 2026: it forwarded them, an open relay to mint
//! any balance). Diorama's own services call them on the node.
//! Everything else is anvil's, forwarded byte for byte.
use crate::engine::ShellFault;
use axum::{
    body::Bytes,
    extract::ws::{Message as ClientMessage, WebSocket, WebSocketUpgrade},
    extract::{DefaultBodyLimit, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message as NodeMessage;

/// Bound on the guard's outbox to a WebSocket client: a slow reader applies backpressure to the node's frames
/// instead of growing memory without limit.
const WS_OUTBOX: usize = 256;
/// A forwarded HTTP request's upper bound; the forwarder keeps nothing, so a hung node must not pin a caller.
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// One bound of a log filter's range: a block number, or a tag the node
/// resolves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Bound {
    Number(u64),
    Tag(String),
}

/// The range an `eth_getLogs` call asks, as it is written: `None` for any
/// other call, a `blockHash` filter (one block), or a bound that is not a
/// block (the node answers that). A missing bound is `latest`, as reth reads
/// it. Pure.
#[must_use]
pub fn asked(call: &Value) -> Option<(Bound, Bound)> {
    if call.get("method")?.as_str()? != "eth_getLogs" {
        return None;
    }
    let filter = call.get("params")?.get(0)?;
    if filter.get("blockHash").is_some_and(|hash| !hash.is_null()) {
        return None;
    }
    let bound = |key: &str| match filter.get(key) {
        None | Some(Value::Null) => Some(Bound::Tag("latest".to_owned())),
        Some(Value::String(text)) if text == "earliest" => Some(Bound::Number(0)),
        Some(Value::String(text)) => match text.strip_prefix("0x") {
            Some(hex) => u64::from_str_radix(hex, 16).ok().map(Bound::Number),
            None => Some(Bound::Tag(text.clone())),
        },
        Some(Value::Number(number)) => number.as_u64().map(Bound::Number),
        Some(_) => None,
    };
    Some((bound("fromBlock")?, bound("toBlock")?))
}

/// Whether reth refuses the range: `to - from` over the cap
/// (`max_blocks_per_filter`). A reversed range is the node's to answer.
/// Pure.
#[must_use]
pub fn exceeds(from: u64, to: u64, cap: u64) -> bool {
    to >= from && to - from > cap
}

/// reth's refusal of a range wider than `cap`, to the call `id`, as the
/// real endpoint writes it (its field order kept). Pure.
#[must_use]
pub fn refusal(id: &Value, cap: u64) -> String {
    format!(r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32602,"message":"query exceeds max block range {cap}"}}}}"#)
}

/// The namespaces only a node's operator calls: anvil's cheatcodes and the
/// tracers. A real chain's endpoint does not serve them, so the endpoint a
/// consumer is given does not either; diorama's own services reach them on
/// the chain's node (the `[chains]` row's `node`), never through a guard.
pub const NODE_ONLY: [&str; 4] = ["anvil_", "evm_", "hardhat_", "debug_"];

/// Whether `call`'s method is in a node-only namespace. Pure.
#[must_use]
pub fn node_only(call: &Value) -> bool {
    call.get("method").and_then(Value::as_str).is_some_and(|method| NODE_ONLY.iter().any(|prefix| method.starts_with(prefix)))
}

/// reth's answer to a method it does not serve, to the call `id`, as the
/// real node writes it (reth v2.8.0, the chain-1 source, measured 26 Dec 2026
/// for anvil_nodeInfo, anvil_setBalance, evm_mine and hardhat_setBalance:
/// -32601 "Method not found", HTTP 200, the call's id). Pure.
#[must_use]
pub fn not_found(id: &Value) -> String {
    format!(r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32601,"message":"Method not found"}}}}"#)
}

/// A batch's answer in its own order: each refused call's refusal, and each
/// other call's answer from `answers` (the node's, matched by id; a
/// notification has none). Pure.
#[must_use]
pub fn merged(calls: &[Value], refused: &[Option<String>], answers: Vec<Value>) -> String {
    let mut answers: Vec<Option<Value>> = answers.into_iter().map(Some).collect();
    let mut out = Vec::new();
    for (call, refusal) in calls.iter().zip(refused) {
        if let Some(refusal) = refusal {
            out.push(refusal.clone());
            continue;
        }
        let Some(id) = call.get("id") else { continue };
        let found = answers.iter_mut().find(|a| a.as_ref().is_some_and(|a| a.get("id") == Some(id)));
        if let Some(answer) = found.and_then(Option::take) {
            out.push(answer.to_string());
        }
    }
    format!("[{}]", out.join(","))
}

/// The guard: the node it fronts and the chain's range.
pub struct Guard {
    upstream: String,
    upstream_ws: String,
    cap: u64,
    client: reqwest::Client,
    /// Set once, when the guard stops: every WebSocket splice closes its
    /// client with 1001 going away ([`Guard::close_sockets`]).
    closing: tokio::sync::watch::Sender<bool>,
    /// One clone per live splice: the sockets still open are its count less
    /// the guard's own.
    live: Arc<()>,
}

/// How long a stopping guard waits for its sockets to close (inside the pod's
/// 30 s grace), and how long one splice waits for its client's Close reply.
const CLOSE_DRAIN: Duration = Duration::from_secs(5);
const CLOSE_REPLY: Duration = Duration::from_secs(1);

impl Guard {
    /// A guard of `upstream` (an `http://` node) refusing ranges over `cap`.
    pub fn new(upstream: &str, cap: u64) -> reqwest::Result<Self> {
        Ok(Self {
            upstream: upstream.to_owned(),
            upstream_ws: upstream.replacen("http", "ws", 1),
            cap,
            client: reqwest::Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .timeout(UPSTREAM_TIMEOUT)
                .http1_only()
                .build()?,
            closing: tokio::sync::watch::Sender::new(false),
            live: Arc::new(()),
        })
    }

    /// Close every client socket with 1001 going away and wait, up to
    /// `drain`, for each splice to finish its closing handshake. Returns the
    /// sockets still open at the bound (each then ends with the process).
    pub(crate) async fn close_sockets(&self, drain: Duration) -> usize {
        let open = Arc::strong_count(&self.live) - 1;
        self.closing.send_replace(true);
        let deadline = tokio::time::Instant::now() + drain;
        while Arc::strong_count(&self.live) > 1 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let left = Arc::strong_count(&self.live) - 1;
        if left > 0 {
            tracing::warn!(open, left, "endpoint guard: sockets still open at the close bound");
        } else {
            tracing::info!(closed = open, "endpoint guard: every socket closed with 1001 going away");
        }
        left
    }

    /// The refusal of `call` when its method is node-only, or when it asks
    /// a range over the cap. IO: a tag is resolved by asking the node for its
    /// block; one it cannot resolve leaves the call to the node.
    async fn refused(&self, call: &Value) -> Option<String> {
        if node_only(call) {
            let method = call.get("method").and_then(Value::as_str).unwrap_or_default();
            tracing::info!(method, "endpoint guard: a node-only method refused as a real endpoint refuses it");
            return Some(not_found(call.get("id").unwrap_or(&Value::Null)));
        }
        let (from, to) = asked(call)?;
        let (from, to) = (self.resolve(from).await?, self.resolve(to).await?);
        if !exceeds(from, to, self.cap) {
            return None;
        }
        tracing::info!(from, to, cap = self.cap, "endpoint guard: an eth_getLogs wider than the chain's range refused");
        Some(refusal(call.get("id").unwrap_or(&Value::Null), self.cap))
    }

    async fn resolve(&self, bound: Bound) -> Option<u64> {
        match bound {
            Bound::Number(number) => Some(number),
            Bound::Tag(tag) => {
                let call = json!({"jsonrpc": "2.0", "id": 1, "method": "eth_getBlockByNumber", "params": [tag, false]});
                let answer: Value = self.client.post(&self.upstream).json(&call).send().await.ok()?.json().await.ok()?;
                let hex = answer.get("result")?.get("number")?.as_str()?;
                u64::from_str_radix(hex.trim_start_matches("0x"), 16).ok()
            }
        }
    }

    /// Each call's refusal, or `None` for one the node answers.
    async fn screen(&self, calls: &[Value]) -> Vec<Option<String>> {
        let mut refused = Vec::with_capacity(calls.len());
        for call in calls {
            refused.push(self.refused(call).await);
        }
        refused
    }

    /// One HTTP request: refused here, or forwarded verbatim.
    async fn post(&self, body: Bytes) -> Response {
        match serde_json::from_slice::<Value>(&body) {
            Ok(Value::Array(calls)) => self.batch(body, calls).await,
            Ok(call) => match self.refused(&call).await {
                Some(refusal) => json_answer(refusal),
                None => self.forward(body).await,
            },
            Err(_) => self.forward(body).await,
        }
    }

    /// A batch: forwarded whole when nothing in it is refused, else its
    /// other calls forwarded as a batch and the answers merged in order.
    async fn batch(&self, body: Bytes, calls: Vec<Value>) -> Response {
        let refused = self.screen(&calls).await;
        if refused.iter().all(Option::is_none) {
            return self.forward(body).await;
        }
        let rest: Vec<&Value> = calls.iter().zip(&refused).filter(|(_, r)| r.is_none()).map(|(c, _)| c).collect();
        let answers = if rest.is_empty() {
            Vec::new()
        } else {
            let sent = self.client.post(&self.upstream).json(&rest).send().await;
            match sent {
                Ok(answer) => {
                    let status = answer.status();
                    if !status.is_success() {
                        return (StatusCode::BAD_GATEWAY, format!("endpoint guard: the node answered HTTP {}", status.as_u16())).into_response();
                    }
                    match answer.json::<Vec<Value>>().await {
                        Ok(answers) => answers,
                        Err(error) => return unreachable_node(&error),
                    }
                }
                Err(error) => return unreachable_node(&error),
            }
        };
        json_answer(merged(&calls, &refused, answers))
    }

    /// The body to the node, its answer back as it is.
    async fn forward(&self, body: Bytes) -> Response {
        let sent = self.client.post(&self.upstream).header(header::CONTENT_TYPE, "application/json").body(body).send().await;
        match sent {
            Ok(answer) => {
                let status = answer.status();
                match answer.bytes().await {
                    Ok(bytes) => (status, [(header::CONTENT_TYPE, "application/json")], bytes).into_response(),
                    Err(error) => unreachable_node(&error),
                }
            }
            Err(error) => unreachable_node(&error),
        }
    }

    /// A client's socket spliced to the node's: frames both ways, a refused
    /// call answered on the client's socket and not sent on.
    async fn splice(self: Arc<Self>, client: WebSocket) {
        let _live = Arc::clone(&self.live);
        let mut closing = self.closing.subscribe();
        let Ok((node, _)) = tokio_tungstenite::connect_async(self.upstream_ws.as_str()).await else {
            tracing::warn!("endpoint guard: the node refused a WebSocket");
            return;
        };
        let (mut node_tx, mut node_rx) = node.split();
        let (mut client_tx, mut client_rx) = client.split();
        let (to_client, mut outbox) = tokio::sync::mpsc::channel::<ClientMessage>(WS_OUTBOX);
        let answers = to_client.clone();
        // The node's Close is not passed on as it came: the client is closed
        // below with 1001, which says the node went away.
        let from_node = async move {
            while let Some(Ok(frame)) = node_rx.next().await {
                if matches!(frame, NodeMessage::Close(_)) {
                    break;
                }
                let Some(frame) = to_client_frame(frame) else { continue };
                if to_client.send(frame).await.is_err() {
                    break;
                }
            }
        };
        let from_client = self.client_to_node(&mut client_rx, &answers, &mut node_tx);
        let to_client = async {
            while let Some(frame) = outbox.recv().await {
                if client_tx.send(frame).await.is_err() {
                    break;
                }
            }
        };
        let stopping = async {
            let _ = closing.wait_for(|closing| *closing).await;
        };
        // Why the client's socket is closed with 1001 (`None`: the client
        // went, and there is no one to tell).
        let away = tokio::select! {
            () = from_node => Some(NODE_WENT_AWAY),
            () = from_client => None,
            () = to_client => None,
            () = stopping => Some(GUARD_STOPPING),
        };
        if let Some(reason) = away {
            if reason == NODE_WENT_AWAY {
                tracing::info!("endpoint guard: the node ended a socket; its client is closed with 1001 going away");
            }
            drain_then_close(&mut outbox, &mut client_tx, &mut client_rx, reason).await;
            let _ = node_tx.close().await;
        }
    }

    /// The client's frames on to the node, a refused call answered on the
    /// client's socket (`answers`) and not sent on; ends when either side
    /// does.
    async fn client_to_node<S>(
        &self,
        client_rx: &mut futures_util::stream::SplitStream<WebSocket>,
        answers: &tokio::sync::mpsc::Sender<ClientMessage>,
        node_tx: &mut S,
    ) where
        S: SinkExt<NodeMessage> + Unpin,
    {
        while let Some(Ok(frame)) = client_rx.next().await {
            let frame = match &frame {
                ClientMessage::Text(text) => match self.refused_frame(text.as_str()).await {
                    Some((refusals, rest)) => {
                        if answers.send(ClientMessage::Text(refusals.into())).await.is_err() {
                            break;
                        }
                        match rest {
                            Some(rest) => ClientMessage::Text(rest.into()),
                            None => continue,
                        }
                    }
                    None => frame,
                },
                _ => frame,
            };
            if !frame_to_node(node_tx, frame).await {
                break;
            }
        }
    }

    /// A text frame's refusals and what of it goes on to the node (`None`:
    /// nothing), or `None` when nothing in it is refused.
    async fn refused_frame(&self, text: &str) -> Option<(String, Option<String>)> {
        match serde_json::from_str::<Value>(text).ok()? {
            Value::Array(calls) => {
                let refused = self.screen(&calls).await;
                if refused.iter().all(Option::is_none) {
                    return None;
                }
                let rest: Vec<&Value> = calls.iter().zip(&refused).filter(|(_, r)| r.is_none()).map(|(c, _)| c).collect();
                let rest = (!rest.is_empty()).then(|| json!(rest).to_string());
                Some((merged(&calls, &refused, Vec::new()), rest))
            }
            call => self.refused(&call).await.map(|refusal| (refusal, None)),
        }
    }
}

/// A node frame as the client's socket carries it (`None`: a raw frame).
fn to_client_frame(frame: NodeMessage) -> Option<ClientMessage> {
    Some(match frame {
        NodeMessage::Text(text) => ClientMessage::Text(text.as_str().into()),
        NodeMessage::Binary(bytes) => ClientMessage::Binary(bytes),
        NodeMessage::Ping(bytes) => ClientMessage::Ping(bytes),
        NodeMessage::Pong(bytes) => ClientMessage::Pong(bytes),
        NodeMessage::Close(_) => ClientMessage::Close(None),
        NodeMessage::Frame(_) => return None,
    })
}

/// A client frame sent on to the node; `false` once the node's socket is
/// gone.
async fn frame_to_node<S>(node: &mut S, frame: ClientMessage) -> bool
where
    S: SinkExt<NodeMessage> + Unpin,
{
    let frame = match frame {
        ClientMessage::Text(text) => NodeMessage::Text(text.as_str().into()),
        ClientMessage::Binary(bytes) => NodeMessage::Binary(bytes),
        ClientMessage::Ping(bytes) => NodeMessage::Ping(bytes),
        ClientMessage::Pong(bytes) => NodeMessage::Pong(bytes),
        ClientMessage::Close(_) => NodeMessage::Close(None),
    };
    node.send(frame).await.is_ok()
}

/// A JSON-RPC answer written here, HTTP 200 as the real endpoint's.
fn json_answer(body: String) -> Response {
    (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

/// The node did not answer: 502, its fault named without the URL.
fn unreachable_node(error: &reqwest::Error) -> Response {
    let detail = if error.is_connect() {
        "could not connect"
    } else if error.is_timeout() {
        "timed out"
    } else {
        "transport"
    };
    (StatusCode::BAD_GATEWAY, format!("endpoint guard: the node did not answer ({detail})")).into_response()
}

async fn post(State(guard): State<Arc<Guard>>, body: Bytes) -> Response {
    guard.post(body).await
}

/// How long readiness waits for the node's block number: under the probe's
/// own 3 s timeout, so a slow node reads as not ready, never as a probe error.
const READY_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// `/healthz`, the readiness the chain's Service routes by: 200 while the
/// node behind answers `eth_blockNumber`, 503 otherwise. A guard whose node
/// is gone (stopping, loading its state, killed) is no endpoint of the
/// chain: answering ready then made the Service send every call to a 502
/// (2026-12-10, the Ethereum fork's roll). IO: one call to the node.
async fn ready(State(guard): State<Arc<Guard>>) -> Response {
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "eth_blockNumber", "params": []});
    let asked = guard.client.post(&guard.upstream).json(&call).timeout(READY_WAIT).send().await;
    let answered = match asked {
        Ok(answer) => answer.json::<Value>().await.ok().is_some_and(|body| body.get("result").is_some()),
        Err(_) => false,
    };
    if answered {
        (StatusCode::OK, "ok").into_response()
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "endpoint guard: the node does not answer").into_response()
    }
}

async fn socket(State(guard): State<Arc<Guard>>, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(move |client| guard.splice(client))
}

/// The guard's routes: JSON-RPC over HTTP and WebSocket at `/`; `/livez`,
/// the process alone (liveness and startup: a node still loading its state
/// is no reason to restart the guard); `/healthz`, the node behind it too
/// (readiness).
pub fn router(guard: Arc<Guard>) -> Router {
    Router::new()
        .route("/", get(socket).post(post))
        .route("/livez", get(|| async { "ok" }))
        .route("/healthz", get(ready))
        .layer(DefaultBodyLimit::disable())
        .with_state(guard)
}

/// Serve the guard of the unit at `config` until SIGTERM or SIGINT: its
/// `[chain.endpoint_guard]`, the cap of its own chain's `[chains]` row.
pub async fn run<E>(config: &std::path::Path) -> Result<(), E>
where
    E: From<ShellFault> + From<diorama_config::ConfigError>,
{
    let (instance, _unresolved) = diorama_config::Unit::inspect(config)?;
    let fault = |detail: String| {
        E::from(ShellFault::Io {
            what: "endpoint guard",
            path: config.display().to_string(),
            source: std::io::Error::other(detail),
        })
    };
    let section = instance
        .chain
        .as_ref()
        .map(|chain| chain.endpoint_guard.clone())
        .ok_or_else(|| fault("the unit has no [chain]".to_owned()))?;
    let cap = instance.chain_row(&instance.unit.name)?.max_block_range;
    let guard = Guard::new(&section.upstream, cap).map_err(|e| fault(e.to_string()))?;
    tracing::info!(cap, "endpoint guard starting");
    let addr = format!("{}:{}", section.addr, section.port);
    serve_until(Arc::new(guard), addr, (diorama_config::boot::shutdown_signal(), crate::engine::FORWARDER_DRAIN)).await
}

/// Serve `guard` at `addr` until `stop` and its drain, then close its clients' sockets
/// with 1001 going away (bounded by [`CLOSE_DRAIN`]) before it returns: a
/// roll must read as a planned reconnect, not a reset (2026-12-21 21:45:02Z,
/// daloc's indexer: 'Connection reset without closing handshake').
pub async fn serve_until<E>(guard: Arc<Guard>, addr: String, stop: (impl std::future::Future<Output = ()>, Duration)) -> Result<(), E>
where
    E: From<ShellFault>,
{
    let served = router(Arc::clone(&guard));
    crate::engine::serve_router_until("endpoint guard", diorama_config::served::Requests::Forward, addr, served, stop).await?;
    guard.close_sockets(CLOSE_DRAIN).await;
    Ok(())
}

/// The Close reason when the guard stops ([`Guard::close_sockets`]).
const GUARD_STOPPING: &str = "the endpoint guard is stopping";

/// The Close reason when the node ends the socket the client's is spliced
/// to (its own Close, or its end without one: an anvil's restart). Decided
/// 22 Dec 2026 (ORCH): the client is told 1001 going away, as at the guard's
/// own stop, never a reset (the splice dropped the client's socket) or a
/// Close with no code (the node's Close passed on bare). Rejected: keeping
/// the client's socket and reopening the node's (its subscriptions are the
/// node's, and lost with it). Wrong if a client must tell a node's restart
/// from the guard's: then the reason names it, as it does.
const NODE_WENT_AWAY: &str = "the node went away";

/// What the node already sent goes to the client first, then the planned
/// close ([`close_client`]); nothing more if the client is gone meanwhile.
async fn drain_then_close(
    outbox: &mut tokio::sync::mpsc::Receiver<ClientMessage>,
    tx: &mut futures_util::stream::SplitSink<WebSocket, ClientMessage>,
    rx: &mut futures_util::stream::SplitStream<WebSocket>,
    reason: &'static str,
) {
    while let Ok(frame) = outbox.try_recv() {
        if tx.send(frame).await.is_err() {
            return;
        }
    }
    close_client(tx, rx, reason).await;
}

/// Close a client's socket with 1001 going away, saying `reason`, then wait
/// (bounded by [`CLOSE_REPLY`]) for its Close, which completes the closing
/// handshake.
async fn close_client(
    tx: &mut futures_util::stream::SplitSink<WebSocket, ClientMessage>,
    rx: &mut futures_util::stream::SplitStream<WebSocket>,
    reason: &'static str,
) {
    let frame = axum::extract::ws::CloseFrame { code: axum::extract::ws::close_code::AWAY, reason: reason.into() };
    if tx.send(ClientMessage::Close(Some(frame))).await.is_err() {
        return;
    }
    let reply = async {
        while let Some(Ok(frame)) = rx.next().await {
            if matches!(frame, ClientMessage::Close(_)) {
                break;
            }
        }
    };
    let _ = tokio::time::timeout(CLOSE_REPLY, reply).await;
}

#[cfg(test)]
#[path = "endpoint_guard_tests.rs"]
mod tests;
