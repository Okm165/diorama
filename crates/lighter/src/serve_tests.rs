use super::*;
use diorama_market::book::{Book, Level};
use diorama_market::plane::Quote;
use futures_util::{SinkExt, StreamExt};

fn dec(s: &str) -> Decimal {
    s.parse().unwrap()
}

/// A server over a market listing ETH (market 0: two price, four size
/// decimals) that keeps `kept`, ETH quoted at 100 with a book 99 / 101.
fn server(kept: &[&str]) -> StreamServer {
    let market = Arc::new(LighterMarket::memory(kept.iter().map(|s| (*s).to_string()).collect()));
    market.put_listing(crate::listing::tests::listing());
    let now = crate::now_ms();
    market.plane().put_quote("ETH", Quote { mark: dec("100"), oracle: dec("100"), funding: dec("0.000011") }, now);
    book(&market, &[("99", "1")], &[("101", "1")]);
    StreamServer::new(market)
}

fn book(market: &LighterMarket, bids: &[(&str, &str)], asks: &[(&str, &str)]) {
    let side = |levels: &[(&str, &str)]| levels.iter().map(|(px, sz)| Level { px: dec(px), sz: dec(sz), n: 1 }).collect();
    let now = crate::now_ms();
    market.plane().put_book(Book { coin: "ETH".into(), time: now, levels: [side(bids), side(asks)], spread: None, clocks: None }, now);
}

fn value(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

fn ask(server: &StreamServer, subs: &mut Vec<Live>, request: &str) -> Option<Value> {
    server.request(request, subs).map(|answer| value(&answer))
}

/// Law: a request is answered as the venue answers it (measured
/// 2026-12-11): `pong`; `30000` for text that is no JSON; `30005` for an
/// unknown channel and for an unknown market; a subscription answered by its
/// first push, a repeat `30003`; an unsubscribe `unsubscribed`, a repeat
/// `30002`.
#[test]
fn requests_are_answered_as_the_venue_answers_them() {
    let server = server(&["ETH"]);
    let mut subs = Vec::new();
    let sub = |channel: &str| format!(r#"{{"type":"subscribe","channel":"{channel}"}}"#);
    let unsub = r#"{"type":"unsubscribe","channel":"order_book/0"}"#;
    assert_eq!(ask(&server, &mut subs, r#"{"type":"ping"}"#), Some(json!({"type": "pong"})));
    assert_eq!(ask(&server, &mut subs, "not json"), Some(json!({"error": {"code": 30000, "message": "Invalid Json"}})));
    assert_eq!(ask(&server, &mut subs, &sub("nosuch/1")), Some(json!({"error": {"code": 30005, "message": "Invalid Channel"}})));
    assert_eq!(ask(&server, &mut subs, &sub("order_book/99999")), Some(json!({"error": {"code": 30005, "message": "Invalid Channel:  (marketId)"}})));
    assert_eq!(ask(&server, &mut subs, &sub("order_book/0")), None, "the first push answers");
    assert_eq!(subs.len(), 1);
    assert_eq!(ask(&server, &mut subs, &sub("order_book/0")), Some(json!({"error": {"code": 30003, "message": "Already Subscribed to : order_book:0"}})));
    assert_eq!(ask(&server, &mut subs, unsub), Some(json!({"type": "unsubscribed", "channel": "order_book:0"})));
    assert_eq!(ask(&server, &mut subs, unsub), Some(json!({"error": {"code": 30002, "message": "Not Subscribed to : order_book:0"}})));
}

/// Law: `order_book` pushes the whole served book first (`begin_nonce` 0),
/// then only the levels that changed (a removed level at size zero), each
/// update's `begin_nonce` the previous `nonce`; nothing when nothing changed.
#[test]
fn the_book_streams_a_snapshot_then_the_changed_levels_chained_by_nonce() {
    let server = server(&["ETH"]);
    let mut subs = Vec::new();
    server.request(r#"{"type":"subscribe","channel":"order_book/0"}"#, &mut subs);
    let now = crate::now_ms();
    let first = value(&server.pushes(&mut subs[0], now)[0]);
    assert_eq!((first["type"].clone(), first["channel"].clone()), (json!("subscribed/order_book"), json!("order_book:0")));
    assert_eq!(first["order_book"]["begin_nonce"], 0);
    assert_eq!(first["order_book"]["asks"], json!([{"price": "101.00", "size": "1.0000"}]));
    assert_eq!(first["order_book"]["bids"], json!([{"price": "99.00", "size": "1.0000"}]));
    assert!(server.pushes(&mut subs[0], now).is_empty(), "nothing changed: nothing sent");
    book(&server.market, &[("99", "2")], &[("102", "1")]);
    let next = value(&server.pushes(&mut subs[0], now + 1)[0]);
    assert_eq!(next["type"], "update/order_book");
    assert_eq!(next["order_book"]["begin_nonce"], first["order_book"]["nonce"], "the venue's continuity rule");
    assert_eq!(next["order_book"]["nonce"].as_u64(), first["order_book"]["nonce"].as_u64().map(|n| n + 1));
    assert_eq!(next["order_book"]["bids"], json!([{"price": "99.00", "size": "2.0000"}]));
    assert_eq!(next["order_book"]["asks"], json!([{"price": "101.00", "size": "0.0000"}, {"price": "102.00", "size": "1.0000"}]));
}

/// Law: a served book states when it was read, not when it is served: its
/// `last_updated_at` is the book's own time (µs), the envelope's
/// `timestamp` the frame's.
#[test]
fn a_served_book_states_when_it_was_read() {
    let server = server(&["ETH"]);
    let mut subs = Vec::new();
    server.request(r#"{"type":"subscribe","channel":"order_book/0"}"#, &mut subs);
    let read = server.market.book("ETH", crate::now_ms()).unwrap().time;
    let served_at = read + 5_000;
    let frame = value(&server.pushes(&mut subs[0], served_at)[0]);
    assert_eq!(frame["last_updated_at"].as_u64(), Some(read * 1_000), "the book's own time");
    assert_eq!(frame["order_book"]["last_updated_at"].as_u64(), Some(read * 1_000));
    assert_eq!(frame["timestamp"].as_u64(), Some(served_at), "the frame's");
}

/// Law: `market_stats/all` sends every market on subscribe, the venue's own
/// entry with the plane's mark, index and rate over it, then only the
/// markets that changed.
#[test]
fn market_stats_send_the_venues_entries_then_what_changed() {
    let server = server(&["ETH"]);
    server.market.put_stats(0, &json!({"symbol": "ETH", "market_id": 0, "mark_price": "99.00", "open_interest": "7"}), crate::now_ms());
    let mut subs = Vec::new();
    server.request(r#"{"type":"subscribe","channel":"market_stats/all"}"#, &mut subs);
    let now = crate::now_ms();
    let first = value(&server.pushes(&mut subs[0], now)[0]);
    assert_eq!((first["type"].clone(), first["channel"].clone()), (json!("subscribed/market_stats"), json!("market_stats:all")));
    let eth = &first["market_stats"]["0"];
    assert_eq!((eth["mark_price"].clone(), eth["open_interest"].clone()), (json!("100.00"), json!("7")), "the plane's mark over the venue's entry");
    assert_eq!(eth["current_funding_rate"], "0.0011", "percent an hour, as the venue publishes it");
    assert!(server.pushes(&mut subs[0], now).is_empty());
    server.market.plane().put_quote("ETH", Quote { mark: dec("101"), oracle: dec("100"), funding: dec("0.000011") }, now);
    let next = value(&server.pushes(&mut subs[0], now)[0]);
    assert_eq!((next["type"].clone(), next["market_stats"]["0"]["mark_price"].clone()), (json!("update/market_stats"), json!("101.00")));
}

/// Law: `trade` sends the tape's recent trades and liquidations on
/// subscribe, then only each new batch.
#[test]
fn the_trade_channel_sends_the_tape_then_each_new_batch() {
    let server = server(&["ETH"]);
    let trade = |id: u64, kind: &str| json!({"trade_id": id, "type": kind, "market_id": 0, "price": "100.00", "size": "1.0000"});
    server.market.put_trades(0, &[trade(1, "trade"), trade(2, "liquidation")]);
    let mut subs = Vec::new();
    server.request(r#"{"type":"subscribe","channel":"trade/0"}"#, &mut subs);
    let first = value(&server.pushes(&mut subs[0], 0)[0]);
    assert_eq!(first["type"], "subscribed/trade");
    assert_eq!((first["trades"].clone(), first["liquidation_trades"].clone()), (json!([trade(1, "trade")]), json!([trade(2, "liquidation")])));
    assert!(server.pushes(&mut subs[0], 0).is_empty());
    server.market.put_trades(0, &[trade(3, "trade")]);
    let next = value(&server.pushes(&mut subs[0], 0)[0]);
    assert_eq!((next["type"].clone(), next["trades"].clone()), (json!("update/trade"), json!([trade(3, "trade")])));
}

/// Law: a book subscription keeps its market streamed while it lives (a
/// market no unit keeps), and its grace runs from the unsubscribe.
#[test]
fn a_subscription_keeps_its_market_streamed_while_it_lives() {
    let server = server(&[]);
    let mut subs = Vec::new();
    server.request(r#"{"type":"subscribe","channel":"order_book/0"}"#, &mut subs);
    let far = crate::now_ms() + 10 * diorama_follow::interest::GRACE_MS;
    assert_eq!(server.market.wanted_markets(far), ["ETH"], "leased");
    server.request(r#"{"type":"unsubscribe","channel":"order_book/0"}"#, &mut subs);
    assert!(server.market.wanted_markets(far).is_empty(), "the grace ran out after the unsubscribe");
}

/// Law: `/stream` on the venue's API greets as the venue does and serves a
/// subscription end to end through a real socket.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_api_serves_the_stream() {
    let venue = Arc::new(crate::venue::tests::venue());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/stream", listener.local_addr().unwrap());
    let router = crate::api::router(venue);
    tokio::spawn(async move { axum::serve(listener, router).await });
    let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    let greeting = next_frame(&mut socket).await.expect("a greeting");
    assert_eq!(greeting["type"], "connected");
    assert_eq!(greeting["session_id"].as_str().unwrap().len(), 36, "a UUID's shape");
    socket.send(tokio_tungstenite::tungstenite::Message::Text(r#"{"type":"subscribe","channel":"order_book/0"}"#.into())).await.unwrap();
    let frame = next_frame(&mut socket).await.expect("a snapshot");
    assert_eq!((frame["type"].clone(), frame["channel"].clone()), (json!("subscribed/order_book"), json!("order_book:0")));
    assert!(!frame["order_book"]["asks"].as_array().unwrap().is_empty());
}

/// The socket's next text frame as JSON, or `None` within two seconds.
async fn next_frame<S>(socket: &mut S) -> Option<Value>
where
    S: futures_util::Stream<Item = Result<tokio_tungstenite::tungstenite::Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    match tokio::time::timeout(Duration::from_secs(2), socket.next()).await {
        Ok(Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text)))) => Some(value(&text)),
        _ => None,
    }
}

/// D21. Law: the served book states the venue's own clocks, not the sim's.
/// A book the stream delivered with the venue's `last_updated_at` and
/// `timestamp` is pushed with exactly those, on the snapshot and on each
/// update, whenever the sim sends its frame; a book with no clocks of the
/// venue's (a REST read, a scenario) is stamped with the sim's: the instant
/// it was read, in microseconds, and the frame's own send time.
#[test]
fn the_served_book_states_the_venues_clocks_and_the_sims_only_when_it_has_none() {
    use diorama_market::book::VenueClocks;
    let server = server(&["ETH"]);
    let put = |size: &str, clocks: Option<VenueClocks>, at: u64| {
        let level = |px: &str, sz: &str| vec![Level { px: dec(px), sz: dec(sz), n: 1 }];
        server.market.plane().put_book(Book { coin: "ETH".into(), time: at, levels: [level("99", size), level("101", "1")], spread: None, clocks }, at);
    };
    let now = crate::now_ms();
    put("1", Some(VenueClocks { updated: 1_774_884_082_309_144, sent: 1_774_884_082_326 }), now);
    let mut subs = Vec::new();
    server.request(r#"{"type":"subscribe","channel":"order_book/0"}"#, &mut subs);
    let clocks = |frame: &Value| (frame["last_updated_at"].as_u64(), frame["order_book"]["last_updated_at"].as_u64(), frame["timestamp"].as_u64());
    let first = value(&server.pushes(&mut subs[0], now + 5_000)[0]);
    assert_eq!(clocks(&first), (Some(1_774_884_082_309_144), Some(1_774_884_082_309_144), Some(1_774_884_082_326)), "the venue's, five seconds after the sim received them");

    put("2", Some(VenueClocks { updated: 1_774_884_083_000_000, sent: 1_774_884_083_017 }), now + 6_000);
    let next = value(&server.pushes(&mut subs[0], now + 6_000)[0]);
    assert_eq!(clocks(&next), (Some(1_774_884_083_000_000), Some(1_774_884_083_000_000), Some(1_774_884_083_017)));

    put("3", None, now + 7_000);
    let read = value(&server.pushes(&mut subs[0], now + 7_500)[0]);
    assert_eq!(clocks(&read), (Some((now + 7_000) * 1_000), Some((now + 7_000) * 1_000), Some(now + 7_500)), "no clock of the venue's: the sim's read instant and send time");
}
