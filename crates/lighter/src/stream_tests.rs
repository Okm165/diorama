use super::*;
use diorama_follow::{Handled, Socket};
use diorama_market::book::BookAge;
use diorama_market::plane::PricePlane;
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
    Meter::new(crate::follow::unit_limits(), 50)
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

/// D05. Law: an update whose `begin_nonce` is not the previous `nonce` is a gap:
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
    // The second socket's stats can land while the first socket's book is
    // still held, before the client has sent that socket's book subscribe:
    // wait for the subscribe itself (a gate under load once read the log
    // between the two).
    let book_again = || {
        seen.lock()
            .unwrap()
            .iter()
            .any(|(conn, text)| *conn == 1 && text.contains(r#""subscribe","channel":"order_book/0""#))
    };
    for _ in 0..150 {
        if book_again() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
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
    socket.sync(&lane, &meter, now).unwrap();
    socket.handle(&lane, &meter, &push("subscribed", &format!("{},{}", trade(1, "100"), trade(2, "101"))), now);
    socket.handle(&lane, &meter, &push("update", &format!("{},{}", trade(2, "101"), trade(3, "102"))), now);
    let (trades, last) = lane.market.trades_after(0, 0);
    assert_eq!(trades.iter().map(|t| t["trade_id"].as_u64().unwrap()).collect::<Vec<_>>(), [1, 2, 3]);
    assert_eq!(lane.market.trades_after(0, last).0.len(), 0, "nothing after the newest");
    let stats = r#"{"channel":"market_stats:all","market_stats":{"0":{"symbol":"ETH","market_id":0,"index_price":"100","mark_price":"100","current_funding_rate":"0.0011","open_interest":"7"}},"type":"update/market_stats"}"#;
    socket.handle(&lane, &meter, stats, now);
    assert_eq!(lane.market.stats(0).unwrap()["open_interest"], "7");
}

/// D05. Law: the chronology of a book push is its nonce chain. An update sent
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
    assert_eq!(socket.handle(&lane, &meter, &unknown, now), Handled::Quiet, "a channel the socket does not carry");
    assert!(lane.market.book("NOPE", now).is_none());
    assert_eq!(lane.market.book("ETH", now).unwrap().levels[0][0].sz, dec("5"), "ETH's book untouched");
}

/// The lane over a market that lists and keeps ETH (market 0) and BTC
/// (market 1).
fn two_market_lane() -> MarketStream {
    let market = Arc::new(LighterMarket::memory(vec!["ETH".to_string(), "BTC".to_string()]));
    let mut listing = crate::listing::tests::listing();
    let mut btc = listing.markets[0].clone();
    btc.detail.symbol = "BTC".into();
    btc.detail.market_id = 1;
    listing.markets.push(btc);
    market.put_listing(listing);
    MarketStream { market, depth: 2 }
}

/// D06. Law: one market silent while another flows goes stale on its own
/// clock. Lighter pushes a book only when it changes, so ETH's channel
/// delivering its snapshot and then nothing is a quiet book or a dead
/// subscription, and the socket cannot tell: while BTC's updates and the
/// `market_stats` pushes (ETH's own quote among them) keep coming, ETH's
/// book is fresh through the window and stale one millisecond past it;
/// BTC's stays fresh; ETH's own next update renews it.
#[test]
fn a_silent_market_goes_stale_on_its_own_clock_while_another_flows() {
    let lane = two_market_lane();
    let meter = meter();
    let mut socket = Socket::<MarketStream>::default();
    let start = crate::now_ms();
    socket.sync(&lane, &meter, start).unwrap();
    let btc = |frame: String| frame.replace("order_book:0", "order_book:1");
    socket.handle(&lane, &meter, &snapshot(10), start);
    socket.handle(&lane, &meter, &btc(snapshot(10)), start);
    let stats = r#"{"channel":"market_stats:all","market_stats":{"0":{"symbol":"ETH","market_id":0,"index_price":"100","mark_price":"100","current_funding_rate":"0.0011"}},"type":"update/market_stats"}"#;
    let window = PricePlane::MAX_STALE_MS;
    let plane = lane.market.plane();
    for (tick, now) in (start + 1_000..=start + window + 1).step_by(1_000).enumerate() {
        let nonce = 10 + tick as u64;
        assert!(socket.sync(&lane, &meter, now).unwrap().is_empty(), "both kept books stay subscribed");
        socket.handle(&lane, &meter, &btc(update(nonce, nonce + 1, "", r#"{"price":"99.00","size":"5.0"}"#)), now);
        socket.handle(&lane, &meter, stats, now);
    }
    assert!(socket.pending_resync().is_empty(), "BTC's chain held");
    assert_eq!(plane.book_age("ETH", start + window, window), BookAge::Fresh, "at the window");
    assert_eq!(plane.book_age("ETH", start + window + 1, window), BookAge::Stale(window + 1), "its own clock");
    assert_eq!(plane.book_age("BTC", start + window + 1, window), BookAge::Fresh, "the flowing market is independent");
    assert!(plane.stale_ms("ETH", start + window + 1).is_some_and(|age| age <= 1_000), "ETH's quote is its own clock too: still live");
    socket.handle(&lane, &meter, &update(10, 11, "", r#"{"price":"99.00","size":"7.0"}"#), start + window + 1);
    assert_eq!(plane.book_age("ETH", start + window + 1, window), BookAge::Fresh, "its own update renews it");
}

/// D06. Law: a push of a channel the socket does not carry lands nowhere.
/// Once a needed market's grace has run out and its book and tape are
/// unsubscribed, a late snapshot, a late update and a late trade of it are
/// no data: no book is rebuilt, the plane's book is not renewed and the tape
/// takes nothing.
#[test]
fn a_late_push_of_an_unsubscribed_channel_lands_nowhere() {
    let listed = two_market_lane().market.listing().unwrap();
    let market = Arc::new(LighterMarket::memory(vec!["ETH".to_string()]));
    market.put_listing((*listed).clone());
    let lane = MarketStream { market, depth: 2 };
    let meter = meter();
    let mut socket = Socket::<MarketStream>::default();
    let start = crate::now_ms();
    assert!(lane.market.want_book("BTC", start));
    socket.sync(&lane, &meter, start).unwrap();
    let btc = |frame: String| frame.replace("order_book:0", "order_book:1");
    assert_eq!(socket.handle(&lane, &meter, &btc(snapshot(10)), start), Handled::Data { first: true });
    let gone = start + diorama_follow::interest::GRACE_MS + 1;
    assert_eq!(socket.sync(&lane, &meter, gone).unwrap().len(), 2, "BTC's book and tape are unsubscribed");
    let late_trade = r#"{"channel":"trade:1","liquidation_trades":[],"nonce":1,"trades":[{"trade_id":1,"market_id":1,"size":"1.0","price":"100","type":"trade"}],"type":"update/trade"}"#;
    for late in [btc(snapshot(20)), btc(update(20, 21, "", r#"{"price":"99.00","size":"9.0"}"#)), late_trade.to_string()] {
        assert_eq!(socket.handle(&lane, &meter, &late, gone), Handled::Quiet, "{late}");
    }
    assert!(socket.venue_mut().books.is_empty(), "no book was rebuilt for it");
    let plane = lane.market.plane();
    assert!(plane.book("BTC", gone).is_none(), "its book went with its subscription, and the late pushes brought none back");
    assert_eq!(plane.book_age("BTC", gone, PricePlane::MAX_STALE_MS), BookAge::Warming);
    assert!(lane.market.trades_after(1, 0).0.is_empty(), "the tape took nothing");
}

/// The `market_stats/all` push of ETH's entry `fields` (its `market_id`
/// always there, as the venue's partial form sends it).
fn eth_stats(fields: &str) -> String {
    format!(r#"{{"channel":"market_stats:all","market_stats":{{"0":{{"market_id":0{fields}}}}},"timestamp":1,"type":"update/market_stats"}}"#)
}

/// D20. Law: a partial `market_stats` entry moves the fields it carries and
/// leaves the ones it omits with their old value and their old clock. After
/// a whole entry at `t`, an entry carrying only a new mark an instant later
/// moves the mark; the index and the rate stand; the kept entry holds the
/// new mark beside the old fields, each stamped when the venue last carried
/// it; and the quote's clock is still `t`, so the omitted fields were not
/// renewed by the one beside them: one window after `t` the quote is stale,
/// though its mark is a millisecond old.
#[test]
fn a_partial_stats_entry_moves_what_it_carries_and_renews_nothing_it_omits() {
    let lane = lane();
    let meter = meter();
    let mut socket = Socket::<MarketStream>::default();
    let now = crate::now_ms();
    let whole = eth_stats(r#","symbol":"ETH","index_price":"1456.38","mark_price":"1455.85","current_funding_rate":"0.0011","open_interest":"7""#);
    socket.handle(&lane, &meter, &whole, now);
    socket.handle(&lane, &meter, &eth_stats(r#","mark_price":"1500""#), now + 1);
    let (market, plane) = (&lane.market, lane.market.plane());
    assert_eq!(market.mark("ETH"), Some(dec("1500")), "the carried field moved");
    assert_eq!((market.oracle("ETH"), market.funding("ETH", now + 1)), (Some(dec("1456.38")), Some(dec("0.000011"))), "the omitted fields kept their values");
    let kept = market.stats(0).unwrap();
    assert_eq!((kept["mark_price"].as_str(), kept["index_price"].as_str(), kept["open_interest"].as_str(), kept["symbol"].as_str()), (Some("1500"), Some("1456.38"), Some("7"), Some("ETH")));
    let seen = market.put_stats(0, &serde_json::json!({}), now + 2);
    assert_eq!((seen.seen_at("mark_price"), seen.seen_at("index_price"), seen.seen_at("current_funding_rate")), (Some(now + 1), Some(now), Some(now)), "each field's own clock");
    assert_eq!(plane.last_quote_at("ETH"), Some(now), "the quote is as old as the field carried longest ago");
    let window = PricePlane::MAX_STALE_MS;
    assert_eq!(plane.stale_ms("ETH", now + window + 1), Some(window + 1), "stale by the omitted fields' clock, a fresh mark beside them");

    socket.handle(&lane, &meter, &whole, now + 5);
    assert_eq!((plane.last_quote_at("ETH"), market.mark("ETH")), (Some(now + 5), Some(dec("1455.85"))), "a whole entry renews the quote");
}

/// D20. Law: a field's clock is its own in both directions. An entry
/// carrying only a new rate stamps the rate's sample at its own instant (the
/// rate in force before it is still the old one) and leaves the quote's
/// clock at the prices'; an entry for a market never sent whole quotes
/// nothing, and a zero is a value while an omission is not.
#[test]
fn a_carried_rate_is_stamped_at_its_own_instant_and_a_market_never_sent_whole_stays_unquoted() {
    let lane = lane();
    let meter = meter();
    let mut socket = Socket::<MarketStream>::default();
    let now = crate::now_ms();
    socket.handle(&lane, &meter, &eth_stats(r#","mark_price":"1500""#), now);
    assert_eq!(lane.market.mark("ETH"), None, "no index and no rate were ever carried: unquoted");
    socket.handle(&lane, &meter, &eth_stats(r#","symbol":"ETH","index_price":"1456.38","current_funding_rate":"0.0011""#), now + 10);
    let plane = lane.market.plane();
    assert_eq!((lane.market.mark("ETH"), plane.last_quote_at("ETH")), (Some(dec("1500")), Some(now)), "whole at last: as old as its mark");

    socket.handle(&lane, &meter, &eth_stats(r#","current_funding_rate":"0.0000""#), now + 20);
    assert_eq!(lane.market.funding("ETH", now + 20), Some(Decimal::ZERO), "a zero rate is a value");
    assert_eq!(plane.funding_at("ETH", now + 20), Some(dec("0.000011")), "the rate in force before its own instant is the old one");
    assert_eq!(plane.funding_at("ETH", now + 21), Some(Decimal::ZERO), "and from its own instant the new one");
    assert_eq!(plane.last_quote_at("ETH"), Some(now), "the prices were not renewed by the rate");
}

/// D21. Law: the venue's own clocks of a book are kept as received, apart
/// from the sim's. A push's `last_updated_at` (microseconds) and
/// `timestamp` (milliseconds) land with the book it rebuilt, each update
/// replacing them with its own; the plane's own stamp for the book stays the
/// instant the push arrived. A push that states neither leaves the book
/// without clocks of the venue's rather than with invented ones.
#[test]
fn the_venues_book_clocks_are_kept_as_received_beside_the_sims() {
    use diorama_market::book::VenueClocks;
    let lane = lane();
    let meter = meter();
    let mut socket = Socket::<MarketStream>::default();
    let now = crate::now_ms();
    socket.sync(&lane, &meter, now).unwrap();
    let stamped = |frame: String, updated: u64, sent: u64| {
        frame.replacen(r#""begin_nonce""#, &format!(r#""last_updated_at":{updated},"begin_nonce""#), 1).replace(r#""timestamp":1,"#, &format!(r#""timestamp":{sent},"#)).replace(r#""timestamp":2,"#, &format!(r#""timestamp":{sent},"#))
    };
    let bare = |frame: String| frame.replace(r#""last_updated_at":1,"#, "").replace(r#""last_updated_at":2,"#, "");
    socket.handle(&lane, &meter, &stamped(bare(snapshot(10)), 1_774_884_082_309_144, 1_774_884_082_326), now);
    let book = lane.market.plane().book("ETH", now).unwrap();
    assert_eq!(book.clocks, Some(VenueClocks { updated: 1_774_884_082_309_144, sent: 1_774_884_082_326 }), "the venue's, in its own units");
    assert_eq!(book.time, now, "the sim's own stamp: when the push arrived");

    let grown = update(10, 11, "", r#"{"price":"99.00","size":"5.0"}"#);
    socket.handle(&lane, &meter, &stamped(bare(grown), 1_774_884_083_000_000, 1_774_884_083_017), now + 700);
    let book = lane.market.plane().book("ETH", now + 700).unwrap();
    assert_eq!((book.clocks, book.time), (Some(VenueClocks { updated: 1_774_884_083_000_000, sent: 1_774_884_083_017 }), now + 700), "each update's own");

    let unstamped = bare(update(11, 12, "", r#"{"price":"99.00","size":"6.0"}"#)).replace(r#""timestamp":2,"#, "");
    socket.handle(&lane, &meter, &unstamped, now + 900);
    let book = lane.market.plane().book("ETH", now + 900).unwrap();
    assert_eq!((book.levels[0][0].sz, book.clocks), (dec("6"), None), "applied, with no clock of the venue's to state");
}
