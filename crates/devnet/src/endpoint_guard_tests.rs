//! Laws of the endpoint guard, against a node that mines on a timer and stops
//! mining while it serves a log range wider than the chain's (the most a
//! wide range could cost a fork): the laws hold that none reaches it.
use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const CAP: u64 = 1000;

/// A node: its head, the lock its miner and a wide log range share, how
/// many log ranges it served, wide and not, one account's balance (anvil's
/// `anvil_setBalance` writes it) and how many node-only calls reached it.
#[derive(Default)]
struct Node {
    head: AtomicU64,
    held: tokio::sync::Mutex<()>,
    wide: AtomicU64,
    narrow: AtomicU64,
    balance: AtomicU64,
    node_only: AtomicU64,
}

impl Node {
    async fn answer(&self, call: &Value) -> Value {
        let head = self.head.load(Ordering::SeqCst);
        let method = call["method"].as_str().unwrap_or_default();
        if ["anvil_", "evm_", "hardhat_", "debug_"].iter().any(|prefix| method.starts_with(prefix)) {
            self.node_only.fetch_add(1, Ordering::SeqCst);
        }
        let result = match call["method"].as_str() {
            Some("anvil_setBalance") => {
                let wei = call["params"][1].as_str().unwrap().trim_start_matches("0x");
                self.balance.store(u64::from_str_radix(wei, 16).unwrap(), Ordering::SeqCst);
                Value::Null
            }
            Some("eth_getBalance") => json!(format!("{:#x}", self.balance.load(Ordering::SeqCst))),
            Some("eth_blockNumber") => json!(format!("{head:#x}")),
            Some("eth_getBlockByNumber") => json!({"number": format!("{head:#x}")}),
            Some("eth_getLogs") => {
                let number = |key: &str| match &call["params"][0][key] {
                    Value::String(hex) if hex.starts_with("0x") => u64::from_str_radix(&hex[2..], 16).unwrap(),
                    _ => head,
                };
                if number("toBlock") - number("fromBlock") > CAP {
                    self.wide.fetch_add(1, Ordering::SeqCst);
                    let _held = self.held.lock().await;
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                } else {
                    self.narrow.fetch_add(1, Ordering::SeqCst);
                }
                json!([])
            }
            _ => Value::Null,
        };
        json!({"jsonrpc": "2.0", "id": call["id"], "result": result})
    }
}

async fn node_rpc(axum::extract::State(node): axum::extract::State<Arc<Node>>, axum::Json(body): axum::Json<Value>) -> axum::Json<Value> {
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

async fn listen(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    url
}

/// The node, mining a block every 5 ms unless a wide range holds it, and a
/// guard in front of it.
async fn world() -> (Arc<Node>, String, String) {
    let node = Arc::new(Node { head: AtomicU64::new(53_482_990), ..Node::default() });
    let miner = Arc::clone(&node);
    tokio::spawn(async move {
        loop {
            {
                let _turn = miner.held.lock().await;
                miner.head.fetch_add(1, Ordering::SeqCst);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    let node_url = listen(Router::new().route("/", axum::routing::post(node_rpc)).with_state(Arc::clone(&node))).await;
    let guard_url = listen(router(Arc::new(Guard::new(&node_url, CAP).unwrap()))).await;
    (node, node_url, guard_url)
}

fn logs(id: u64, from: &str, to: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "eth_getLogs", "params": [{"fromBlock": from, "toBlock": to}]})
}

async fn send(url: &str, body: &Value) -> String {
    reqwest::Client::new().post(url).json(body).send().await.unwrap().text().await.unwrap()
}

/// Law: as reth (and rpc.hyperliquid.xyz/evm, 2026-12-10) counts it, a
/// range with `to - from` at the cap passes and one past it is refused, in
/// the real endpoint's bytes: -32602 "query exceeds max block range 1000",
/// the call's own id. A missing bound is `latest`, `earliest` is 0, a
/// `blockHash` filter is one block, a reversed range is the node's.
#[test]
fn a_range_at_the_cap_passes_and_one_past_it_is_refused_in_reths_words() {
    assert!(!exceeds(100, 100 + CAP, CAP));
    assert!(exceeds(100, 100 + CAP + 1, CAP));
    assert!(!exceeds(5, 4, CAP), "reversed: the node answers it");
    assert_eq!(refusal(&json!(7), CAP), r#"{"jsonrpc":"2.0","id":7,"error":{"code":-32602,"message":"query exceeds max block range 1000"}}"#);
    let call = |filter: Value| json!({"method": "eth_getLogs", "params": [filter]});
    assert_eq!(asked(&call(json!({"fromBlock": "earliest", "toBlock": "0x3e9"}))), Some((Bound::Number(0), Bound::Number(1001))));
    assert_eq!(asked(&call(json!({}))), Some((Bound::Tag("latest".into()), Bound::Tag("latest".into()))));
    assert_eq!(asked(&call(json!({"blockHash": "0x01"}))), None);
    assert_eq!(asked(&json!({"method": "eth_call", "params": []})), None);
}

/// Law: a flood of ranges past the cap never reaches the node, and the node
/// keeps mining through it; the same range sent to the node itself holds
/// it. A range at the cap reaches the node; a batch mixing them is answered
/// in its own order, the wide call refused and the others the node's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flood_of_wide_ranges_never_reaches_the_node_and_it_keeps_mining() {
    let (node, node_url, guard_url) = world().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (before, start) = (node.head.load(Ordering::SeqCst), Instant::now());
    let flood: Vec<_> = (0..200).map(|id| {
        let (url, call) = (guard_url.clone(), if id % 2 == 0 { logs(id, "0x0", "latest") } else { logs(id, "0x64", &format!("{:#x}", 100 + CAP + 1)) });
        tokio::spawn(async move { (id, send(&url, &call).await) })
    }).collect();
    for answer in futures_util::future::join_all(flood).await {
        let (id, body) = answer.unwrap();
        assert_eq!(body, refusal(&json!(id), CAP));
    }
    let mined = node.head.load(Ordering::SeqCst) - before;
    assert_eq!(node.wide.load(Ordering::SeqCst), 0, "no wide range reached the node");
    assert!(mined * 20 >= u64::try_from(start.elapsed().as_millis()).unwrap(), "{mined} blocks in {:?}", start.elapsed());

    let at_cap = send(&guard_url, &logs(1, "0x64", &format!("{:#x}", 100 + CAP))).await;
    assert_eq!(serde_json::from_str::<Value>(&at_cap).unwrap()["result"], json!([]));
    assert_eq!(node.narrow.load(Ordering::SeqCst), 1, "the range at the cap is the node's");

    let batch = json!([logs(10, "0x0", "latest"), logs(11, "0x64", "0x65"), {"jsonrpc": "2.0", "id": 12, "method": "eth_blockNumber", "params": []}]);
    let answered: Vec<Value> = serde_json::from_str(&send(&guard_url, &batch).await).unwrap();
    assert_eq!(answered[0], serde_json::from_str::<Value>(&refusal(&json!(10), CAP)).unwrap());
    assert_eq!((answered[1]["id"].clone(), answered[1]["result"].clone()), (json!(11), json!([])));
    assert_eq!(answered[2]["id"], json!(12));
    assert_eq!(node.wide.load(Ordering::SeqCst), 0);

    let held = node.head.load(Ordering::SeqCst);
    let direct = tokio::spawn(async move { send(&node_url, &logs(2, "0x0", "latest")).await });
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(node.head.load(Ordering::SeqCst) <= held + 2, "the node itself stops mining under a wide range");
    direct.await.unwrap();
}

/// The guard in front of a real anvil (`GUARD_ANVIL`, e.g. a local `anvil
/// --block-time 1` with 3,000 blocks mined): a range at the cap is
/// answered, one past it refused; a WebSocket subscription reaches anvil
/// through the guard and a wide range sent on it is refused on it; anvil
/// keeps mining under a flood of wide ranges. Run by hand:
/// `GUARD_ANVIL=http://127.0.0.1:18990 cargo test -p diorama-devnet --lib endpoint_guard -- --ignored`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a running anvil at GUARD_ANVIL"]
async fn in_front_of_a_real_anvil() {
    let anvil = std::env::var("GUARD_ANVIL").expect("GUARD_ANVIL");
    let guard = listen(router(Arc::new(Guard::new(&anvil, CAP).unwrap()))).await;
    let head = |url: String| async move { u64::from_str_radix(serde_json::from_str::<Value>(&send(&url, &json!({"jsonrpc": "2.0", "id": 1, "method": "eth_blockNumber", "params": []})).await).unwrap()["result"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap() };
    let top = head(guard.clone()).await;
    assert!(top > CAP + 10, "mine past the cap first: {top}");
    let at_cap = send(&guard, &logs(1, &format!("{:#x}", top - CAP), &format!("{top:#x}"))).await;
    assert!(at_cap.contains("\"result\""), "{at_cap}");
    assert_eq!(send(&guard, &logs(2, &format!("{:#x}", top - CAP - 1), &format!("{top:#x}"))).await, refusal(&json!(2), CAP));

    let (mut socket, _) = tokio_tungstenite::connect_async(guard.replacen("http", "ws", 1)).await.unwrap();
    socket.send(NodeMessage::Text(r#"{"jsonrpc":"2.0","id":3,"method":"eth_subscribe","params":["newHeads"]}"#.into())).await.unwrap();
    let subscribed = socket.next().await.unwrap().unwrap().into_text().unwrap();
    assert!(subscribed.contains("\"result\":\"0x"), "{subscribed}");
    socket.send(NodeMessage::Text(logs(4, "0x0", "latest").to_string().into())).await.unwrap();
    let mut refused = false;
    for _ in 0..5 {
        let frame = socket.next().await.unwrap().unwrap().into_text().unwrap();
        if frame.contains("\"id\":4") {
            assert_eq!(frame.as_str(), refusal(&json!(4), CAP));
            refused = true;
            break;
        }
    }
    assert!(refused, "the wide range is answered on the socket");

    let before = head(anvil.clone()).await;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(4) {
        let flood: Vec<_> = (0..50).map(|id| { let url = guard.clone(); tokio::spawn(async move { send(&url, &logs(id, "0x0", "latest")).await }) }).collect();
        for answer in futures_util::future::join_all(flood).await {
            assert!(answer.unwrap().contains("query exceeds max block range 1000"));
        }
    }
    assert!(head(anvil).await >= before + 3, "anvil mined through the flood");
}

/// An address nothing listens on: bound, read and released.
async fn closed_port() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    url
}

async fn status(url: &str) -> u16 {
    reqwest::Client::new().get(url).timeout(Duration::from_secs(5)).send().await.unwrap().status().as_u16()
}

/// Law: the guard is ready only while the node behind it answers. With the
/// node up, `/healthz` is 200; with no node (stopping, loading its state),
/// it is 503, so the chain's Service sends no call to a guard that could
/// only answer 502 (2026-12-10, the Ethereum fork's roll: 560 of them in
/// ten minutes). `/livez` is 200 either way: a node still loading is no
/// reason to restart the guard.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_guard_is_ready_only_while_its_node_answers() {
    let (_node, _node_url, guard_url) = world().await;
    assert_eq!(status(&format!("{guard_url}/healthz")).await, 200);
    assert_eq!(status(&format!("{guard_url}/livez")).await, 200);

    let orphan = listen(router(Arc::new(Guard::new(&closed_port().await, CAP).unwrap()))).await;
    assert_eq!(status(&format!("{orphan}/healthz")).await, 503);
    assert_eq!(status(&format!("{orphan}/livez")).await, 200);
}

/// Law: a forwarder serves until its shutdown signal, answers through its
/// drain after it, and then ends, its port closed. The guard (and the fork
/// source) is its container's PID 1, which the kernel delivers no unhandled
/// SIGTERM to: before the signal was handled, a pod's stop waited out the
/// 600 s grace with the guard alive (2026-12-10 11:42:03 to 11:52:31Z) while
/// anvil had written its dump in 1.8 s. The drain (`FORWARDER_DRAIN`): at
/// 02:35:49Z on 22 Dec anvil-t's reads were refused by a fork source that
/// had stopped listening at its signal while the Service still routed to it.
/// Mutation: no drain (the forwarder before) refuses the request sent 100 ms
/// after the signal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forwarder_serves_until_its_shutdown_signal_then_ends() {
    let (_node, node_url, _guard_url) = world().await;
    let addr = closed_port().await.trim_start_matches("http://").to_owned();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let served = router(Arc::new(Guard::new(&node_url, CAP).unwrap()));
    let serving = tokio::spawn(crate::engine::serve_router_until::<ShellFault>(
        "endpoint guard",
        diorama_config::served::Requests::Forward,
        addr.clone(),
        served,
        (
            async move {
                stopped.await.ok();
            },
            Duration::from_millis(600),
        ),
    ));
    let livez = format!("http://{addr}/livez");
    let mut up = false;
    for _ in 0..50 {
        if reqwest::get(&livez).await.is_ok() {
            up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(up, "the forwarder never served");
    assert!(!serving.is_finished(), "it ended before its signal");

    stop.send(()).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(reqwest::get(&livez).await.is_ok(), "refused inside its drain");
    assert!(!serving.is_finished(), "it ended before its drain");
    let ended = tokio::time::timeout(Duration::from_secs(2), serving).await;
    assert!(matches!(ended, Ok(Ok(Ok(())))), "it did not end on its signal: {ended:?}");
    assert!(reqwest::get(&livez).await.is_err(), "its port still answers");
}

/// Law: when a guard has to split a mixed batch (refused ranges handled locally, the rest forwarded), an upstream
/// failure is a 502, never a silently shortened batch array: a client must not mistake a lost call for an answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_split_batch_keeps_an_upstream_failure_visible() {
    let broken = listen(Router::new().route("/", axum::routing::post(|| async {
        (StatusCode::INTERNAL_SERVER_ERROR, "upstream unavailable")
    }))).await;
    let guard = listen(router(Arc::new(Guard::new(&broken, CAP).unwrap()))).await;
    let batch = json!([logs(1, "0x0", &format!("{:#x}", CAP + 1)), logs(2, "0x64", "0x65")]);
    let answer = reqwest::Client::new().post(&guard).json(&batch).send().await.unwrap();
    assert_eq!(answer.status(), StatusCode::BAD_GATEWAY);
}

/// A node's WebSocket: it holds a client's socket open, reading until the
/// client goes.
async fn node_ws(upgrade: axum::extract::ws::WebSocketUpgrade) -> axum::response::Response {
    upgrade.on_upgrade(|mut socket| async move { while let Some(Ok(_)) = socket.recv().await {} })
}

/// Law (2026-12-21 21:45:02Z and 21:46:29Z: each guard's roll reset daloc's
/// chain sockets, 'Connection reset without closing handshake', and its
/// indexer re-listened from its checkpoint): on its shutdown signal the guard
/// closes every client's socket with a Close frame, 1001 going away, before
/// it ends, so a client sees a planned close, never a reset.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_connected_at_shutdown_is_closed_1001_not_reset() {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    use tokio_tungstenite::tungstenite::Message;
    let node = Arc::new(Node::default());
    let node_url = listen(Router::new().route("/", axum::routing::post(node_rpc).get(node_ws)).with_state(node)).await;
    let addr = closed_port().await.trim_start_matches("http://").to_owned();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let stop_after = async move {
        stopped.await.ok();
    };
    let serving = tokio::spawn(serve_until::<ShellFault>(Arc::new(Guard::new(&node_url, CAP).unwrap()), addr.clone(), (stop_after, Duration::ZERO)));
    let mut client = None;
    for _ in 0..50 {
        if let Ok((socket, _)) = tokio_tungstenite::connect_async(format!("ws://{addr}/")).await {
            client = Some(socket);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut client = client.expect("the guard never served its socket");
    tokio::time::sleep(Duration::from_millis(100)).await; // the splice reaches the node
    stop.send(()).unwrap();
    let frame = tokio::time::timeout(Duration::from_secs(5), client.next()).await;
    match frame {
        Ok(Some(Ok(Message::Close(Some(close))))) => assert_eq!(close.code, CloseCode::Away, "1001 going away"),
        other => panic!("the client was not closed with 1001: {other:?}"),
    }
    let ended = tokio::time::timeout(Duration::from_secs(5), serving).await;
    assert!(matches!(ended, Ok(Ok(Ok(())))), "the guard did not end: {ended:?}");
}

/// A node whose socket ends `after` it opened, with no Close (an anvil's
/// restart).
async fn node_ws_ending(upgrade: axum::extract::ws::WebSocketUpgrade) -> axum::response::Response {
    upgrade.on_upgrade(|socket| async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(socket);
    })
}

/// Law (ORCH, 22 Dec 2026): when the node ends the socket a client's is
/// spliced to (an anvil's restart: its socket ends with no Close), the guard
/// closes the client's with a Close frame, 1001 going away, saying the node
/// went away, never a reset. Mutation: the splice that ends without closing
/// the client (the guard before) leaves the client a reset, not a Close.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_whose_node_went_away_is_closed_1001_not_reset() {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    use tokio_tungstenite::tungstenite::Message;
    let node = Arc::new(Node::default());
    let node_url = listen(Router::new().route("/", axum::routing::post(node_rpc).get(node_ws_ending)).with_state(node)).await;
    let guard = listen(router(Arc::new(Guard::new(&node_url, CAP).unwrap()))).await;
    let (mut client, _) = tokio_tungstenite::connect_async(guard.replace("http://", "ws://")).await.unwrap();
    match tokio::time::timeout(Duration::from_secs(5), client.next()).await {
        Ok(Some(Ok(Message::Close(Some(close))))) => {
            assert_eq!(close.code, CloseCode::Away, "1001 going away");
            assert_eq!(close.reason.as_str(), "the node went away");
        }
        other => panic!("the client was not closed with 1001: {other:?}"),
    }
}


/// A node's WebSocket that answers each text frame as its HTTP port does.
async fn node_ws_rpc(axum::extract::State(node): axum::extract::State<Arc<Node>>, upgrade: axum::extract::ws::WebSocketUpgrade) -> axum::response::Response {
    upgrade.on_upgrade(|mut socket| async move {
        while let Some(Ok(axum::extract::ws::Message::Text(text))) = socket.recv().await {
            let answer = match serde_json::from_str::<Value>(text.as_str()).unwrap() {
                Value::Array(calls) => {
                    let mut answers = Vec::new();
                    for call in &calls {
                        answers.push(node.answer(call).await);
                    }
                    Value::Array(answers)
                }
                call => node.answer(&call).await,
            };
            if socket.send(axum::extract::ws::Message::Text(answer.to_string().into())).await.is_err() {
                break;
            }
        }
    })
}

/// reth's answer to a method it does not serve, as the chain-1 source
/// answered anvil_nodeInfo, anvil_setBalance, evm_mine and hardhat_setBalance
/// (reth v2.8.0, measured 26 Dec 2026 18:4xZ): -32601, HTTP 200, the call's id.
fn method_not_found(id: u64) -> String {
    format!(r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32601,"message":"Method not found"}}}}"#)
}

fn call(id: u64, method: &str, params: Value) -> Value {
    let mut call = json!({"jsonrpc": "2.0", "id": id, "method": method});
    call["params"] = params;
    call
}

const WHO: &str = "0x447f76ea2ebe7c51ac04a440c4873a460293f9c7";

/// RED LAW (PAGE-RPC-OPEN-RELAY step 3; the 26 Dec open relay: the guard
/// forwarded every cheatcode, so anyone given the chain's endpoint could mint
/// any balance): a consumer's endpoint answers like a real chain's. Every
/// call in a node-only namespace (anvil_, evm_, hardhat_, debug_) is refused
/// in reth's words, never reaches the node, and changes nothing:
/// anvil_setBalance through the guard leaves the balance as it was, while the
/// same call to the node itself (a diorama service's path) sets it. Per batch
/// item, in the batch's order, the other items the node's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cheatcode_through_the_guard_is_refused_in_reths_words_and_changes_nothing() {
    let (node, node_url, guard_url) = world().await;
    let set = |id| call(id, "anvil_setBalance", json!([WHO, "0xde0b6b3a7640000"]));
    let balance = |id| call(id, "eth_getBalance", json!([WHO, "latest"]));

    assert_eq!(send(&guard_url, &set(1)).await, method_not_found(1));
    let read: Value = serde_json::from_str(&send(&guard_url, &balance(2)).await).unwrap();
    assert_eq!(read["result"], json!("0x0"), "the balance is unchanged");
    for (id, method) in [(3, "anvil_mine"), (4, "evm_mine"), (5, "hardhat_setBalance"), (6, "debug_traceTransaction"), (7, "anvil_impersonateAccount")] {
        assert_eq!(send(&guard_url, &call(id, method, json!([]))).await, method_not_found(id), "{method}");
    }
    let batch = json!([set(10), call(11, "eth_blockNumber", json!([])), call(12, "debug_traceBlockByNumber", json!(["latest"]))]);
    let answered: Vec<Value> = serde_json::from_str(&send(&guard_url, &batch).await).unwrap();
    assert_eq!(answered[0], serde_json::from_str::<Value>(&method_not_found(10)).unwrap());
    assert_eq!(answered[1]["id"], json!(11));
    assert!(answered[1]["result"].is_string(), "the node answers the rest: {}", answered[1]);
    assert_eq!(answered[2], serde_json::from_str::<Value>(&method_not_found(12)).unwrap());
    assert_eq!(node.node_only.load(Ordering::SeqCst), 0, "no node-only call reached the node");
    assert_eq!(node.balance.load(Ordering::SeqCst), 0);

    // The control: the node itself (the chain's `node`, diorama's services' path) serves it.
    send(&node_url, &set(20)).await;
    assert_eq!(node.balance.load(Ordering::SeqCst), 1_000_000_000_000_000_000, "the node sets it");
}

/// RED LAW (step 3, the WebSocket half): over the guard's socket a node-only
/// call is answered on the socket in reth's words and never sent on; a batch
/// frame with one is answered refusals first, then the node's frame for the
/// rest (the known two-frame difference the range refusal has).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cheatcode_on_the_guards_socket_is_refused_on_it_and_never_sent_on() {
    use tokio_tungstenite::tungstenite::Message;
    let node = Arc::new(Node::default());
    let node_url = listen(Router::new().route("/", axum::routing::post(node_rpc).get(node_ws_rpc)).with_state(Arc::clone(&node))).await;
    let guard = listen(router(Arc::new(Guard::new(&node_url, CAP).unwrap()))).await;
    let (socket, _) = tokio_tungstenite::connect_async(guard.replace("http://", "ws://")).await.unwrap();
    let (mut tx, mut rx) = socket.split();
    let set = call(1, "anvil_setBalance", json!([WHO, "0xde0b6b3a7640000"])).to_string();
    tx.send(Message::Text(set.into())).await.unwrap();
    let mut recv = async || tokio::time::timeout(Duration::from_secs(5), rx.next()).await.unwrap().unwrap().unwrap().into_text().unwrap().to_string();
    assert_eq!(recv().await, method_not_found(1));

    let batch = json!([call(2, "evm_mine", json!([])), call(3, "eth_blockNumber", json!([]))]).to_string();
    tx.send(Message::Text(batch.into())).await.unwrap();
    assert_eq!(recv().await, format!("[{}]", method_not_found(2)), "the refusals first");
    let rest: Vec<Value> = serde_json::from_str(&recv().await).unwrap();
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0]["id"], json!(3), "then the node's answer to the rest");
    assert_eq!(node.node_only.load(Ordering::SeqCst), 0, "no node-only frame reached the node");
    assert_eq!(node.balance.load(Ordering::SeqCst), 0, "the balance is unchanged");
}
