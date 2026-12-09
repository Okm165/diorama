//! One log line per request a Diorama server answers: every HTTP surface (a
//! venue's API, the bridge's Iris, every control and admin port) is wrapped
//! by [`logged`], so what a consumer asked and what it was told is in the log
//! of the process that answered, without the consumer's own logs.
//!
//! Every request gets the process's next request id, `req`, and runs inside
//! a `request{req=…}` span: each line its handler logs (an order placed, a
//! refusal, a fill) carries the id of the request that caused it, in front of
//! the line.
//!
//! Each line is `request served`, ids first: `server`, `method`, `uri` (the
//! path and query, which name the account, market or message read), the
//! request's `body` when it is short (a read's JSON names its user and coin),
//! then `status` and `ms`. By level:
//!
//! - **info**: every request on a consumer's surface ([`Requests::Api`]), and
//!   every mutation (any method but `GET`/`HEAD`) on a control surface
//!   ([`Requests::Control`]);
//! - **debug**: the payload behind a line whose body was too long to ride it
//!   (a signed order, a `sendTx` form), and a 4xx that is the API's normal
//!   answer to what was asked (`request answered`: an account not found, an
//!   amount below a minimum), with the answer's body;
//! - **info**: a 4xx for a request that was itself wrong (`request refused`:
//!   malformed, unauthenticated, a stale nonce), with the answer's body;
//! - **warn**: a 503 (`request failed`: warming, not ready) and a probe that
//!   did not answer 2xx (why the pod is not ready), with its body;
//! - **error**: any other 5xx, with its body;
//! - **trace**: a probe that answered 2xx (`/livez`, `/readyz`, `/healthz`,
//!   `/health`, `/metrics`), a read on a control surface (the processes' own
//!   polling), and every success of a forwarder ([`Requests::Forward`]: the
//!   fork source answers its anvil's every cache miss).
//!
//! Which 4xx is an answer is [`Refusal`], one rule for every server: the
//! handler that wrote the response may mark it ([`refusal`]); unmarked, a
//! 404 or 410 is an answer and any other 4xx a wrong request. A client that
//! polls for an account until it exists meets the not-found answer every few
//! seconds (269 lines an hour from one simulator, 2026-12-09), which is the
//! API working, not a reader's business.
//!
//! A body is logged as sent, with the whitespace outside its strings removed
//! (no number is re-parsed, so none is rounded) and cut at [`LOGGED_BODY`]
//! bytes; a body the server streams or one longer than [`READ_LIMIT`] is not
//! read.
use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;
use axum::Router;
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::Instrument;

/// The process's request ids, one per request answered, from 1.
static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);

/// A request body at most this long rides its own info line.
pub const INLINE_BODY: usize = 256;
/// The most of a body (a request's payload, a refused answer) one line carries.
pub const LOGGED_BODY: usize = 8 * 1024;
/// The longest body read to be logged; a longer one passes unread.
pub const READ_LIMIT: usize = 1024 * 1024;

/// The paths the orchestrator and the processes probe on every port.
const PROBES: [&str; 5] = ["/livez", "/readyz", "/healthz", "/health", "/metrics"];

/// What a 4xx is, as the handler that wrote it knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The API's normal answer to what was asked: not found, below a minimum.
    Answer,
    /// The request itself was wrong: malformed, unauthenticated, stale.
    Malformed,
}

/// `response`, marked as a refusal of `kind` (read by the layer for its level).
#[must_use]
pub fn refusal(mut response: Response, kind: Refusal) -> Response {
    response.extensions_mut().insert(kind);
    response
}

/// Which requests of a surface are worth an info line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Requests {
    /// A consumer's surface (a venue's API, Iris): every request.
    Api,
    /// A control or admin port: its mutations; its reads are the processes'
    /// own polling and log at trace.
    Control,
    /// A forwarder (the fork source): only its failures.
    Forward,
}

#[derive(Debug, Clone, Copy)]
struct Surface {
    server: &'static str,
    requests: Requests,
}

/// `router` with every request it answers logged as `server` (see the
/// module docs).
pub fn logged(server: &'static str, requests: Requests, router: Router) -> Router {
    router.layer(axum::middleware::from_fn_with_state(Surface { server, requests }, served))
}

/// How loud one answered request is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Loudness {
    Quiet,
    Served,
    /// A 4xx that is the API's normal answer (debug).
    Answered,
    /// A 4xx for a wrong request (info).
    Refused,
    /// A 503 or a probe not ready (warn).
    Unready,
    /// Any other 5xx (error).
    Failed,
}

fn loudness(surface: Surface, (method, path): (&Method, &str), status: axum::http::StatusCode, marked: Option<Refusal>) -> Loudness {
    use axum::http::StatusCode;
    let probe = PROBES.contains(&path);
    if (probe && !status.is_success()) || status == StatusCode::SERVICE_UNAVAILABLE {
        return Loudness::Unready;
    }
    if status.is_client_error() || status.is_server_error() {
        let answer = marked.map_or(matches!(status, StatusCode::NOT_FOUND | StatusCode::GONE), |kind| kind == Refusal::Answer);
        return match (answer, status.is_server_error()) {
            (true, _) => Loudness::Answered,
            (false, false) => Loudness::Refused,
            (false, true) => Loudness::Failed,
        };
    }
    let read = method == Method::GET || method == Method::HEAD;
    let quiet = probe
        || match surface.requests {
            Requests::Api => false,
            Requests::Control => read,
            Requests::Forward => true,
        };
    if quiet {
        Loudness::Quiet
    } else {
        Loudness::Served
    }
}

async fn served(State(surface): State<Surface>, request: Request, next: Next) -> Response {
    let req = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
    answer(surface, request, next).instrument(tracing::info_span!("request", req)).await
}

/// One request answered and logged (inside its `request` span).
async fn answer(surface: Surface, request: Request, next: Next) -> Response {
    let started = std::time::Instant::now();
    let method = request.method().clone();
    let uri = request.uri().clone();
    let (request, body) = read_request(request).await;
    let response = next.run(request).await;
    let status = response.status();
    let ms = started.elapsed().as_millis();
    let (server, path) = (surface.server, uri.path());
    let marked = response.extensions().get::<Refusal>().copied();
    match loudness(surface, (&method, path), status, marked) {
        Loudness::Quiet => {
            tracing::trace!(server, %method, %uri, status = status.as_u16(), ms, "request served");
            response
        }
        Loudness::Served => {
            if body.is_empty() {
                tracing::info!(server, %method, %uri, status = status.as_u16(), ms, "request served");
            } else if body.len() <= INLINE_BODY {
                let body = one_line(&body, INLINE_BODY);
                tracing::info!(server, %method, %uri, %body, status = status.as_u16(), ms, "request served");
            } else {
                let bytes = body.len();
                tracing::info!(server, %method, %uri, body_bytes = bytes, status = status.as_u16(), ms, "request served");
                let body = one_line(&body, LOGGED_BODY);
                tracing::debug!(server, %method, %uri, %body, "request payload");
            }
            response
        }
        loud => {
            let (response, answer) = read_response(response).await;
            let body = one_line(&body, LOGGED_BODY);
            let answer = one_line(&answer, LOGGED_BODY);
            let status = status.as_u16();
            match loud {
                Loudness::Answered => tracing::debug!(server, %method, %uri, %body, status, %answer, ms, "request answered"),
                Loudness::Refused => tracing::info!(server, %method, %uri, %body, status, %answer, ms, "request refused"),
                Loudness::Unready => tracing::warn!(server, %method, %uri, %body, status, %answer, ms, "request failed"),
                _ => tracing::error!(server, %method, %uri, %body, status, %answer, ms, "request failed"),
            }
            response
        }
    }
}

/// The request with its body read back in, and the body; a body of unknown
/// or excessive length is left unread (and logged as empty).
async fn read_request(request: Request) -> (Request, Bytes) {
    let known = request.body().size_hint().exact();
    if !known.is_some_and(|n| n > 0 && n <= READ_LIMIT as u64) {
        return (request, Bytes::new());
    }
    let (parts, body) = request.into_parts();
    let bytes = axum::body::to_bytes(body, READ_LIMIT).await.unwrap_or_default();
    (Request::from_parts(parts, Body::from(bytes.clone())), bytes)
}

/// The response with its body read back in, and the body (a refusal's, so
/// short; one of unknown or excessive length is left unread).
async fn read_response(response: Response) -> (Response, Bytes) {
    let known = response.body().size_hint().exact();
    if !known.is_some_and(|n| n > 0 && n <= READ_LIMIT as u64) {
        return (response, Bytes::new());
    }
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, READ_LIMIT).await.unwrap_or_default();
    (Response::from_parts(parts, Body::from(bytes.clone())), bytes)
}

/// A body on one line: JSON without the whitespace outside its strings,
/// anything else quoted (its spaces and newlines escaped), cut at `limit`
/// bytes with the length it had.
#[must_use]
pub fn one_line(body: &[u8], limit: usize) -> String {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim_start();
    let line = if trimmed.starts_with('{') || trimmed.starts_with('[') {
        compact_json(trimmed)
    } else if text.contains(|c: char| c.is_whitespace() || c == '"') {
        format!("{text:?}")
    } else {
        text.into_owned()
    };
    if line.len() <= limit {
        return line;
    }
    let mut cut = limit;
    while !line.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…(+{} bytes)", &line[..cut], line.len() - cut)
}

/// JSON text without the whitespace between its tokens; the strings, and
/// every number, byte for byte as sent.
fn compact_json(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let (mut in_string, mut escaped) = (false, false);
    for c in text.chars() {
        if in_string {
            out.push(c);
            match (escaped, c) {
                (true, _) => escaped = false,
                (false, '\\') => escaped = true,
                (false, '"') => in_string = false,
                _ => {}
            }
        } else if c == '"' {
            in_string = true;
            out.push(c);
        } else if !c.is_whitespace() {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boot::Captured;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use tower::ServiceExt;

    fn router(requests: Requests) -> Router {
        let router = Router::new()
            .route("/info", post(|body: String| async move { body }))
            .route("/refuse", post(|| async { (StatusCode::BAD_REQUEST, r#"{"code":21104,"message":"invalid nonce"}"#) }))
            .route("/absent", get(|| async {
                let response = (StatusCode::BAD_REQUEST, r#"{"code":21100,"message":"account not found"}"#).into_response();
                refusal(response, Refusal::Answer)
            }))
            .route("/missing", get(|| async { (StatusCode::NOT_FOUND, "Message not found") }))
            .route("/warming", get(|| async { (StatusCode::SERVICE_UNAVAILABLE, "the market plane is warming up") }))
            .route("/fail", get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "store wedged") }))
            .route("/readyz", get(|| async { (StatusCode::SERVICE_UNAVAILABLE, "no live price for WHYPE") }))
            .route("/livez", get(|| async { "ok" }))
            .route("/state", get(|| async { "{}" }))
            .route("/order", post(|| async {
                tracing::info!(oid = 7, "order placed");
                "ok"
            }));
        logged("test api", requests, router)
    }

    async fn call(requests: Requests, method: &str, uri: &str, body: &str) -> (StatusCode, String) {
        let request = Request::builder().method(method).uri(uri).body(Body::from(body.to_string())).unwrap();
        let response = router(requests).oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    /// Law: every request on a consumer's surface is one info line naming
    /// what was asked (the short body's ids on the line itself), and the
    /// handler still reads the body the layer logged.
    #[tokio::test]
    async fn a_served_read_is_one_info_line_with_its_ids() {
        let logs = Captured::start("trace");
        let body = "{ \"type\": \"clearinghouseState\",\n \"user\": \"0xAbC\" }";
        let (status, echoed) = call(Requests::Api, "POST", "/info?dex=xyz", body).await;
        assert_eq!((status, echoed.as_str()), (StatusCode::OK, body), "the handler reads the body unchanged");
        let lines = logs.lines("request served");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains(r#": diorama_config::served: request served server="test api" method=POST uri=/info?dex=xyz body={"type":"clearinghouseState","user":"0xAbC"} status=200"#),
            "{}",
            lines[0]
        );
        assert!(lines[0].contains(" INFO request{req="), "{}", lines[0]);
    }

    /// Law: a line a handler logs carries the id of the request that caused
    /// it, the same id as the request's own line.
    #[tokio::test]
    async fn a_handlers_line_carries_its_requests_id() {
        let logs = Captured::start("info");
        call(Requests::Api, "POST", "/order", "").await;
        let id = |line: &str| line.split("request{req=").nth(1).and_then(|rest| rest.split('}').next()).map(str::to_string);
        let (placed, served) = (logs.lines("order placed"), logs.lines("request served"));
        assert!(id(&placed[0]).is_some(), "{placed:?}");
        assert_eq!(id(&placed[0]), id(&served[0]), "{}", logs.text());
    }

    /// Law: a long body is named by its length on the info line and logged
    /// whole (to the cut) at debug, the payload behind it.
    #[tokio::test]
    async fn a_long_body_is_the_debug_payload_behind_its_line() {
        let logs = Captured::start("debug");
        let body = format!("tx_type=14&tx_info={}", "7".repeat(300));
        call(Requests::Api, "POST", "/info", &body).await;
        let served = logs.lines("request served");
        assert!(served[0].contains("body_bytes=319 status=200"), "{served:?}");
        let payload = logs.lines("request payload");
        assert!(payload[0].contains("DEBUG") && payload[0].contains(&body), "{payload:?}");
    }

    /// Law: one rule for every server's refusals. The API's normal answer
    /// (a 4xx its handler marks as one, or a 404) is debug; a wrong request
    /// (any other 4xx) is info; a 503 or a probe not ready is a warn; any
    /// other 5xx an error; each carries the answer's own words.
    #[tokio::test]
    async fn a_normal_answer_is_debug_a_wrong_request_info_a_fault_warn_or_error() {
        let logs = Captured::start("debug");
        call(Requests::Api, "GET", "/absent", "").await;
        call(Requests::Api, "GET", "/missing", "").await;
        call(Requests::Api, "POST", "/refuse", "tx_type=14").await;
        call(Requests::Api, "GET", "/warming", "").await;
        call(Requests::Api, "GET", "/readyz", "").await;
        call(Requests::Api, "GET", "/fail", "").await;
        let answered = logs.lines("request answered");
        assert!(answered.len() == 2 && answered.iter().all(|l| l.contains("DEBUG")), "{answered:?}");
        assert!(answered[0].contains(r#"answer={"code":21100,"message":"account not found"}"#), "{answered:?}");
        let refused = logs.lines("request refused");
        assert!(refused[0].contains(" INFO ") && refused[0].contains(r#"body=tx_type=14 status=400 answer={"code":21104,"message":"invalid nonce"}"#), "{refused:?}");
        let failed = logs.lines("request failed");
        assert!(failed[0].contains(" WARN ") && failed[0].contains(r#"status=503 answer="the market plane is warming up""#), "{failed:?}");
        assert!(failed[1].contains(" WARN ") && failed[1].contains(r#"uri=/readyz body= status=503 answer="no live price for WHYPE""#), "{failed:?}");
        assert!(failed[2].contains("ERROR") && failed[2].contains(r#"status=500 answer="store wedged""#), "{failed:?}");
    }

    /// Law: nothing idle is louder than trace: a ready probe, a control
    /// port's read (the processes' own polling) and a forwarder's success;
    /// a control port's mutation is an info line.
    #[tokio::test]
    async fn probes_polling_and_forwarding_stay_below_debug() {
        let logs = Captured::start("debug");
        call(Requests::Api, "GET", "/livez", "").await;
        call(Requests::Control, "GET", "/state", "").await;
        call(Requests::Forward, "POST", "/info", "{}").await;
        assert_eq!(logs.text(), "", "nothing idle above trace");
        call(Requests::Control, "POST", "/info", "{\"asset\":\"WHYPE\"}").await;
        assert!(logs.lines("request served")[0].contains(r#"body={"asset":"WHYPE"}"#), "{}", logs.text());
    }

    /// Law: a body is cut at its limit with the length it had, never split
    /// inside a character, and no number in it is re-parsed.
    #[test]
    fn one_line_keeps_numbers_and_cuts_on_a_character() {
        assert_eq!(one_line(b"{\"n\": 123456789012345678901234567890}", 100), "{\"n\":123456789012345678901234567890}");
        assert_eq!(one_line("ééé".as_bytes(), 3), "é…(+4 bytes)");
        assert_eq!(one_line(b"not json\n", 100), "\"not json\\n\"");
        assert_eq!(one_line(b"a=1&b=2", 100), "a=1&b=2");
    }
}
