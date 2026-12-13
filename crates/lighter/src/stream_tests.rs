use super::*;
use diorama_follow::{Handled, Socket};
use futures_util::{SinkExt, StreamExt};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;

fn dec(s: &str) -> Decimal {
    s.parse().unwrap()
}

/// The lane over a market that lists ETH (market 0) and keeps its book.
fn lane() -> MarketStream {
    let market = Arc::new(LighterMarket::memory(vec!["ETH".to_string()]));
    market.put_listing(crate::listing::tests::listing());
    MarketStream { market, depth: 2 }
}

fn meter() -> Meter {
    Meter::new(crate::follow::LIMITS, 50)
}

fn snapshot(nonce: u64) -> String {
    format!(
        r#"{{"channel":"order_book:0","offset":1,"order_book":{{"code":0,"asks":[{{"price":"101.00","size":"1.0"}},{{"price":"102.00","size":"2.0"}},{{"price":"103.00","size":"3.0"}}],"bids":[{{"price":"99.00","size":"1.0"}},{{"price":"98.00","size":"2.0"}}],"offset":1,"nonce":{nonce},"last_updated_at":1,"begin_nonce":0}},"timestamp":1,"type":"subscribed/order_book"}}"#
    )
}

fn update(begin: u64, nonce: u64, asks: &str, bids: &str) -> String {
    format!(
        r#"{{"channel":"order_book:0","offset":2,"order_book":{{"code":0,"asks":[{asks}],"bids":[{bids}],"offset":2,"nonce":{nonce},"last_updated_at":2,"begin_nonce":{begin}}},"timestamp":2,"type":"update/order_book"}}"#
    )
}

/// Law: a snapshot and the updates that continue it rebuild the venue's
/// book: a level's new size replaces its old one, a zero size removes it,
/// and the served book is the top `depth` levels a side, best first.
#[test]
fn a_snapshot_and_its_updates_rebuild_the_book() {
    let lane = lane();
    let meter = meter();
    let mut socket = Socket::<MarketStream>::default();
    let now = crate::now_ms();
    socket.sync(&lane, &meter, now).unwrap();
    assert_eq!(socket.handle(&lane, &meter, &snapshot(10), now), Handled::Data { first: true });
    let book = lane.market.book("ETH", now).unwrap();
    assert_eq!(book.levels[1].iter().map(|l| l.px).collect::<Vec<_>>(), [dec("101"), dec("102")], "the top two asks");
    assert_eq!(book.levels[0][0].px, dec("99"), "the best bid first");

    let removed = update(10, 11, r#"{"price":"101.00","size":"0.00000"}"#, r#"{"price":"99.50","size":"4.0"}"#);
    socket.handle(&lane, &meter, &removed, now);
    let book = lane.market.book("ETH", now).unwrap();
    assert_eq!(book.levels[1].iter().map(|l| l.px).collect::<Vec<_>>(), [dec("102"), dec("103")], "the zero size removed 101; the depth refills");
    assert_eq!((book.levels[0][0].px, book.levels[0][0].sz), (dec("99.5"), dec("4")), "a new best bid");
    assert!(socket.pending_resync().is_empty());
}

/// Law: an update whose `begin_nonce` is not the previous `nonce` is a gap:
/// the book is not moved, and the next sync resubscribes it for a fresh
/// snapshot. An update before any snapshot (in flight from a dropped
/// subscription) waits for its snapshot and is no gap.
#[test]
fn a_gap_resubscribes_the_book_and_an_update_before_its_snapshot_waits() {
    let lane = lane();
    let meter = meter();
    let mut socket = Socket::<MarketStream>::default();
    let now = crate::now_ms();
    assert_eq!(
        socket.sync(&lane, &meter, now).unwrap(),
        [r#"{"type":"subscribe","channel":"order_book/0"}"#, r#"{"type":"subscribe","channel":"trade/0"}"#]
    );
    socket.handle(&lane, &meter, &update(10, 11, "", r#"{"price":"99.00","size":"7.0"}"#), now);
    assert!(socket.pending_resync().is_empty(), "no snapshot yet: the update waits");
    assert!(lane.market.book("ETH", now).is_none());

    socket.handle(&lane, &meter, &snapshot(10), now);
    socket.handle(&lane, &meter, &update(12, 13, "", r#"{"price":"99.00","size":"7.0"}"#), now);
    assert!(socket.pending_resync().contains(&Channel::Book(0)));
    assert_eq!(lane.market.book("ETH", now).unwrap().levels[0][0].sz, dec("1"), "the gap did not move the book");
    assert_eq!(
        socket.sync(&lane, &meter, now).unwrap(),
        [r#"{"type":"unsubscribe","channel":"order_book/0"}"#, r#"{"type":"subscribe","channel":"order_book/0"}"#]
    );
}

/// Law: `market_stats` quotes every market it carries at the venue's mark,
/// index and published rate, the rate read in percent an hour (ETH's
/// `0.0011` is 0.000011 an hour), whether or not its book is streamed.
#[test]
fn market_stats_quote_every_perp_at_the_venues_published_rate() {
    let lane = lane();
    let meter = meter();
    let mut socket = Socket::<MarketStream>::default();
    let now = crate::now_ms();
    let stats = r#"{"channel":"market_stats:all","market_stats":{"0":{"symbol":"ETH","market_id":0,"index_price":"1456.38","mark_price":"1455.85","current_funding_rate":"0.0011","funding_rate":"0.0009","funding_timestamp":1796983200000},"1":{"symbol":"BTC","market_id":1,"index_price":"46780.5","mark_price":"46779.0","current_funding_rate":"-0.0024","funding_rate":"0.0012","funding_timestamp":1796983200000},"2":{"symbol":"BROKEN"}},"timestamp":1,"type":"update/market_stats"}"#;
    assert_eq!(socket.handle(&lane, &meter, stats, now), Handled::Data { first: true });
    let market = &lane.market;
    assert_eq!((market.mark("ETH"), market.oracle("ETH")), (Some(dec("1455.85")), Some(dec("1456.38"))));
    assert_eq!(market.funding("ETH", now), Some(dec("0.000011")));
    assert_eq!(market.funding("BTC", now), Some(dec("-0.000024")), "a market whose book is not streamed");
    assert_eq!(market.mark("BROKEN"), None, "a market that does not parse is skipped, not the push");
}

/// Law: the socket carries the kept markets' books and tapes always and a
/// needed one's while it is needed (after its grace they are unsubscribed); a
/// market Lighter does not list is never subscribed.
#[test]
fn the_books_streamed_are_the_kept_and_the_needed_ones() {
    let lane = lane();
    let mut listing = crate::listing::tests::listing();
    let mut btc = listing.markets[0].clone();
    btc.detail.symbol = "BTC".into();
    btc.detail.market_id = 1;
    listing.markets.push(btc);
    lane.market.put_listing(listing);
    let now = crate::now_ms();
    let eth = || [Channel::Book(0), Channel::Trades(0)];
    assert_eq!(lane.desired(now), eth().into_iter().collect());
    assert!(lane.market.want_book("BTC", now));
    assert!(!lane.market.want_book("NOPE", now), "not listed: never subscribed");
    assert_eq!(lane.desired(now), eth().into_iter().chain([Channel::Book(1), Channel::Trades(1)]).collect());
    let after = now + diorama_follow::interest::GRACE_MS + 1;
    assert_eq!(lane.desired(after), eth().into_iter().collect(), "the grace ran out");
}

/// A shutdown push ends the session as served (the follower reconnects).
#[test]
fn a_shutdown_push_is_the_venue_closing() {
    let lane = lane();
    let mut ladders = Ladders::default();
    let frame = lane.fold(r#"{"type":"shutdown","close_in_ms":7350}"#, &BTreeSet::new(), &mut ladders, 0);
    assert_eq!(frame, Frame::Closing);
    let error = lane.fold(r#"{"error":{"code":30005,"message":"Invalid Channel:  (marketId)"}}"#, &BTreeSet::new(), &mut ladders, 0);
    assert_eq!(error, Frame::Control, "an error names no channel: the socket is kept");
}

/// A fake Lighter `/stream`: greets, answers `market_stats/all` and
/// `order_book/0` as the venue does (the stats' mark is 1400 + the
/// connection's number), records every frame, and drops the first connection
/// once it has served a book.
async fn fake_lighter() -> (String, Arc<Mutex<Vec<(usize, String)>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/stream", listener.local_addr().unwrap());
    let seen: Arc<Mutex<Vec<(usize, String)>>> = Arc::default();
    let log = seen.clone();
    let connections = Arc::new(AtomicUsize::new(0));
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let id = connections.fetch_add(1, Ordering::Relaxed);
            let log = log.clone();
            tokio::spawn(async move {
                let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
                let _ = socket.send(Message::Text(r#"{"session_id":"x","type":"connected"}"#.into())).await;
                while let Some(Ok(message)) = socket.next().await {
                    let Message::Text(text) = message else { continue };
                    log.lock().unwrap().push((id, text.to_string()));
                    let reply = if text.contains("market_stats/all") {
                        format!(r#"{{"channel":"market_stats:all","market_stats":{{"0":{{"symbol":"ETH","market_id":0,"index_price":"{0}","mark_price":"{0}","current_funding_rate":"0.0011"}}}},"type":"subscribed/market_stats"}}"#, 1400 + id)
                    } else if text.contains(r#""subscribe","channel":"order_book/0""#) {
                        snapshot(10)
                    } else {
                        continue;
                    };
                    if socket.send(Message::Text(reply.into())).await.is_err() {
                        return;
                    }
                    if id == 0 && text.contains("order_book/0") {
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        return;
                    }
                }
            });
        }
    });
    (url, seen)
}

/// Law: the lane follows Lighter's stream end to end through the shared
/// follower: `market_stats/all` on every socket, the kept book subscribed
/// and served, and after the venue drops the socket a new one subscribes
/// both again and its pushes land.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_lane_follows_lighter_and_resubscribes_after_a_reconnect() {
    let (url, seen) = fake_lighter().await;
    let market = Arc::new(LighterMarket::memory(vec!["ETH".to_string()]));
    market.put_listing(crate::listing::tests::listing());
    let pool = EndpointPool::new(&[url], diorama_anvil::Scheme::Ws, diorama_anvil::PoolPolicy::default()).unwrap();
    let task = tokio::spawn(client(market.clone(), pool, Arc::new(meter()), 250).run());
    let wait = |mark: i64| {
        let market = market.clone();
        async move {
            for _ in 0..150 {
                if market.mark("ETH") == Some(Decimal::from(mark)) && market.book("ETH", crate::now_ms()).is_some() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            false
        }
    };
    assert!(wait(1400).await, "the first socket's stats and book landed");
    assert!(wait(1401).await, "the second socket's stats landed after the drop");
    assert_eq!(market.funding("ETH", crate::now_ms()), Some(dec("0.000011")));
    let log = seen.lock().unwrap().clone();
    for id in [0, 1] {
        let on = |needle: &str| log.iter().any(|(conn, text)| *conn == id && text.contains(needle));
        assert!(on("market_stats/all") && on(r#""subscribe","channel":"order_book/0""#), "connection {id}: {log:?}");
    }
    task.abort();
}

/// Law: the venue's tape is kept per market in arrival order, a trade the
/// venue sends twice (the subscription's recent trades, then an update) kept
/// once, and the raw `market_stats` entries kept for serving.
#[test]
fn the_tape_and_the_stats_are_kept_as_the_venue_sent_them() {
    let lane = lane();
    let meter = meter();
    let mut socket = Socket::<MarketStream>::default();
    let now = crate::now_ms();
    let trade = |id: u64, px: &str| format!(r#"{{"trade_id":{id},"market_id":0,"size":"1.0","price":"{px}","type":"trade"}}"#);
    let push = |kind: &str, trades: &str| format!(r#"{{"channel":"trade:0","liquidation_trades":[],"nonce":1,"trades":[{trades}],"type":"{kind}/trade"}}"#);
    socket.handle(&lane, &meter, &push("subscribed", &format!("{},{}", trade(1, "100"), trade(2, "101"))), now);
    socket.handle(&lane, &meter, &push("update", &format!("{},{}", trade(2, "101"), trade(3, "102"))), now);
    let (trades, last) = lane.market.trades_after(0, 0);
    assert_eq!(trades.iter().map(|t| t["trade_id"].as_u64().unwrap()).collect::<Vec<_>>(), [1, 2, 3]);
    assert_eq!(lane.market.trades_after(0, last).0.len(), 0, "nothing after the newest");
    let stats = r#"{"channel":"market_stats:all","market_stats":{"0":{"symbol":"ETH","market_id":0,"index_price":"100","mark_price":"100","current_funding_rate":"0.0011","open_interest":"7"}},"type":"update/market_stats"}"#;
    socket.handle(&lane, &meter, stats, now);
    assert_eq!(lane.market.stats(0).unwrap()["open_interest"], "7");
}

/// Law: the chronology of a book push is its nonce chain. An update sent
/// twice (the same `begin_nonce` → `nonce`) is a discontinuity the second
/// time: it is not applied again, and the book is resubscribed. A book of a
/// market the listing does not name (an unknown id) lands in no market's
/// book; id zero is a market like any other.
#[test]
fn an_exact_duplicate_update_is_a_gap_and_an_unknown_id_lands_nowhere() {
    assert_eq!(market_id("order_book:0"), Some(0), "id zero is an id");
    let lane = lane();
    let meter = meter();
    let mut socket = Socket::<MarketStream>::default();
    let now = crate::now_ms();
    socket.sync(&lane, &meter, now).unwrap();
    socket.handle(&lane, &meter, &snapshot(10), now);
    let grow = update(10, 11, "", r#"{"price":"99.00","size":"5.0"}"#);
    socket.handle(&lane, &meter, &grow, now);
    socket.handle(&lane, &meter, &grow, now);
    assert_eq!(lane.market.book("ETH", now).unwrap().levels[0][0].sz, dec("5"), "applied once");
    assert!(socket.pending_resync().contains(&Channel::Book(0)), "the repeat broke the chain");
    let unknown = snapshot(1).replace("order_book:0", "order_book:4242");
    let mut ladders = Ladders::default();
    assert_eq!(lane.fold(&unknown, &BTreeSet::new(), &mut ladders, now), Frame::Of(Channel::Book(4242)));
    assert!(lane.market.book("NOPE", now).is_none());
    assert_eq!(lane.market.book("ETH", now).unwrap().levels[0][0].sz, dec("5"), "ETH's book untouched");
}

/// Law: a `market_stats` entry missing a field the quote needs is skipped
/// whole: its other fields do not renew the market's quote.
#[test]
fn a_partial_stats_entry_renews_nothing() {
    let lane = lane();
    let meter = meter();
    let mut socket = Socket::<MarketStream>::default();
    let now = crate::now_ms();
    let full = r#"{"channel":"market_stats:all","market_stats":{"0":{"symbol":"ETH","market_id":0,"index_price":"1456.38","mark_price":"1455.85","current_funding_rate":"0.0011"}},"timestamp":1,"type":"update/market_stats"}"#;
    socket.handle(&lane, &meter, full, now);
    let partial = r#"{"channel":"market_stats:all","market_stats":{"0":{"symbol":"ETH","market_id":0,"mark_price":"1500"}},"timestamp":2,"type":"update/market_stats"}"#;
    socket.handle(&lane, &meter, partial, now + 1);
    assert_eq!((lane.market.mark("ETH"), lane.market.oracle("ETH")), (Some(dec("1455.85")), Some(dec("1456.38"))), "the partial entry moved nothing");
}
