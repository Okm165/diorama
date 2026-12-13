use super::*;
use crate::stream::tests::{limits, Toy};
use std::sync::atomic::{AtomicUsize, Ordering};

/// A venue that accepts, pushes one data frame, and closes: every session is
/// served, so only the reconnect floor spaces the follower's connections.
async fn flapping_venue() -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let connections = Arc::new(AtomicUsize::new(0));
    let count = connections.clone();
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            count.fetch_add(1, Ordering::Relaxed);
            tokio::spawn(async move {
                let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
                let _ = socket.send(Message::Text("data".into())).await;
                let _ = socket.close(None).await;
            });
        }
    });
    (url, connections)
}

/// D21. Law: the follower never opens more connections a minute than the venue
/// allows the IP (a server that accepts and closes would otherwise be met
/// once a floor, 60 a minute), and a closed session releases its connection
/// and its subscriptions on the meter.
#[tokio::test]
async fn the_follower_opens_no_more_connections_than_the_venue_allows() {
    let (url, connections) = flapping_venue().await;
    let pool = EndpointPool::new(&[url], diorama_anvil::Scheme::Ws, diorama_anvil::PoolPolicy::default()).unwrap();
    let mut capped = limits(10, 100);
    capped.ws_connects_per_minute = 2;
    let meter = Arc::new(Meter::new(capped, 0));
    let toy = Toy::default();
    toy.want.lock().unwrap().insert(1);
    let task = tokio::spawn(Follower::new(toy, pool, meter.clone()).run());
    tokio::time::sleep(Duration::from_millis(3_500)).await;
    task.abort();
    assert_eq!(connections.load(Ordering::Relaxed), 2, "the venue's two a minute, not one a floor");
    assert_eq!(meter.open(), (0, 0), "nothing is held once the sessions closed");
}

/// A venue that accepts, pushes one data frame, then announces it is closing
/// and holds the socket open (a server draining for a deploy).
async fn draining_venue() -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let connections = Arc::new(AtomicUsize::new(0));
    let count = connections.clone();
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            count.fetch_add(1, Ordering::Relaxed);
            tokio::spawn(async move {
                let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
                let _ = socket.send(Message::Text("data".into())).await;
                let _ = socket.send(Message::Text("closing".into())).await;
                while socket.next().await.is_some() {}
            });
        }
    });
    (url, connections)
}

/// Law: a venue that announces it is closing the socket is met again at
/// once on a new one (Lighter's `shutdown`), as a served session: the
/// endpoint is not cooled as if it had failed.
#[tokio::test]
async fn a_closing_venue_is_met_again_as_served() {
    let (url, connections) = draining_venue().await;
    let pool = EndpointPool::new(&[url], diorama_anvil::Scheme::Ws, diorama_anvil::PoolPolicy::default()).unwrap();
    let meter = Arc::new(Meter::new(limits(10, 100), 0));
    let task = tokio::spawn(Follower::new(Toy::default(), pool.clone(), meter).run());
    tokio::time::sleep(Duration::from_millis(1_600)).await;
    task.abort();
    assert_eq!(connections.load(Ordering::Relaxed), 2, "the old socket left, a new one opened after the floor");
    assert!(!pool.admit(diorama_anvil::now_ms(), &[]).indices.is_empty(), "the endpoint was not cooled");
}

#[test]
fn reconnect_never_spins_below_the_floor() {
    assert_eq!(reconnect_delay(Duration::ZERO), MIN_RECONNECT_DELAY);
    assert_eq!(reconnect_delay(Duration::from_secs(30)), Duration::from_secs(30));
}

#[test]
fn a_cooling_wait_is_the_pools_own_cooldown_not_a_shorter_ceiling() {
    assert_eq!(cooling_wait(0), Duration::from_millis(1), "a zero wait must not spin");
    assert_eq!(cooling_wait(60_000), Duration::from_secs(60), "a configured minute is not truncated");
}

/// Law: the follower counts its sessions into the venue's metrics: a
/// session that went live and ended is one session and one disconnect.
#[tokio::test]
async fn the_follower_counts_its_sessions_into_the_venues_metrics() {
    let (url, _) = flapping_venue().await;
    let pool = EndpointPool::new(&[url], diorama_anvil::Scheme::Ws, diorama_anvil::PoolPolicy::default()).unwrap();
    let metrics = Arc::new(crate::metrics::FollowMetrics::default());
    let meter = Arc::new(Meter::new(limits(10, 100), 0));
    let task = tokio::spawn(Follower::new(Toy::default(), pool, meter.clone()).with_metrics(metrics.clone()).run());
    tokio::time::sleep(Duration::from_millis(500)).await;
    task.abort();
    let text = metrics.render("toy", &meter, diorama_anvil::now_ms());
    assert!(text.contains("venue_follow_sessions_total{venue=\"toy\"} 1"), "{text}");
    assert!(text.contains("venue_follow_disconnects_total{venue=\"toy\"} 1"), "{text}");
}

/// A venue that accepts, pushes one data frame, then `beat` every 100 ms for
/// as long as the socket lives.
async fn beating_venue(beat: &'static str) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
                let _ = socket.send(Message::Text("data".into())).await;
                while socket.send(Message::Text(beat.into())).await.is_ok() {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            });
        }
    });
    url
}

/// The follower's sessions gone live and ended against a venue beating
/// `beat`, read 1.6 s in (the toy venue's idle bound is one second).
async fn sessions_and_disconnects(beat: &'static str) -> (bool, bool) {
    let url = beating_venue(beat).await;
    let pool = EndpointPool::new(&[url], diorama_anvil::Scheme::Ws, diorama_anvil::PoolPolicy::default()).unwrap();
    let metrics = Arc::new(crate::metrics::FollowMetrics::default());
    let meter = Arc::new(Meter::new(limits(10, 100), 0));
    let toy = Toy::default();
    toy.want.lock().unwrap().insert(1);
    let task = tokio::spawn(Follower::new(toy, pool, meter.clone()).with_metrics(metrics.clone()).run());
    tokio::time::sleep(Duration::from_millis(1_600)).await;
    task.abort();
    let text = metrics.render("toy", &meter, diorama_anvil::now_ms());
    (text.contains("venue_follow_sessions_total{venue=\"toy\"} 1"), text.contains("venue_follow_disconnects_total{venue=\"toy\"} 1"))
}

/// D06. Law: a heartbeat never keeps a silent socket alive. A venue that
/// pushed data once and from then on only pongs, or only pushes frames of a
/// stream the socket does not carry, is failed at the venue's idle bound;
/// one that keeps pushing data is not.
#[tokio::test]
async fn a_socket_that_only_pongs_goes_idle_at_the_venues_bound() {
    let (pong, stray, data) = tokio::join!(sessions_and_disconnects("pong"), sessions_and_disconnects("of 9"), sessions_and_disconnects("data"));
    assert_eq!(pong, (true, true), "one session went live and was ended as idle while the pongs kept coming");
    assert_eq!(stray, (true, true), "frames of a stream the socket does not carry are no data either");
    assert_eq!(data, (true, false), "a socket that delivers data is kept");
}
