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

/// Law: the follower never opens more connections a minute than the venue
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
