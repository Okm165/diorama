//! The followed websocket's faults: logged by the follower's reconnect loop,
//! never propagated (a fault rotates the endpoint and the follower comes
//! back).
use std::time::Duration;

/// Why one session to the venue's stream ended as a failed attempt.
#[derive(Debug, thiserror::Error)]
pub enum StreamError {
    /// The handshake did not answer inside the follower's connect budget (a
    /// hung accept): a retryable failure, never an unbounded wait.
    #[error("connecting the venue's websocket: no answer in {0:?}")]
    ConnectTimeout(Duration),
    #[error("connecting the venue's websocket")]
    Connect(#[source] tokio_tungstenite::tungstenite::Error),
    #[error("sending on the venue's websocket")]
    Send(#[source] tokio_tungstenite::tungstenite::Error),
    #[error("reading the venue's websocket")]
    Read(#[source] tokio_tungstenite::tungstenite::Error),
    /// A frame the venue's protocol could not encode: a session fault (the
    /// reconnect retries), never an empty message that leaves the socket up
    /// with no data flowing.
    #[error("encoding a websocket request")]
    Encode(#[source] serde_json::Error),
    /// The socket accepted and subscribed but never pushed data inside the
    /// first-data budget.
    #[error("the venue's websocket accepted but pushed no data in {0:?}")]
    NoData(Duration),
    /// The session was live, then stopped pushing for the venue's idle
    /// bound: a half-open socket, not a healthy quiet market.
    #[error("the venue's websocket went data-idle for {0:?}")]
    Idle(Duration),
    #[error("the venue's websocket closed before its first data frame")]
    ClosedBeforeData,
    /// The venue refused the session itself (not one stream of it).
    #[error("the venue refused the session: {0}")]
    Refused(String),
}
