//! The hub's room-only bridge to the room endpoint (ADR-0106): `/api/room/relay/v1/rooms/...`.
//!
//! The player talks to its own hub, same origin, and the hub calls the endpoint the listener configured
//! (`LULL_ROOM_RELAY`). What leaves is a fresh request: the method, the room path, the numeric `after` and `wait`
//! of a poll, the JSON body, and the room token. Never the player's Origin, Referer, cookies, authorization or
//! device token, and never the hub's own address, because nothing of the incoming request is copied but those.
//! The destination is the configured origin alone, so a player (or an invitation) can't aim the hub elsewhere.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, RawQuery, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use serde_json::json;

/// A little over the endpoint's longest wait.
const TIMEOUT: Duration = Duration::from_secs(35);
const MAX_BODY: usize = 256 * 1024;

pub struct Bridge {
    /// The room endpoint's origin; `None` until the listener sets one.
    relay: Option<String>,
    client: reqwest::Client,
}

impl Bridge {
    pub fn new(relay: Option<String>) -> Result<Bridge, reqwest::Error> {
        // No redirects (the endpoint is where it is), no cookie jar, and a fixed generic agent.
        let client = reqwest::Client::builder()
            .user_agent("lull-room")
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(TIMEOUT)
            .build()?;
        Ok(Bridge { relay, client })
    }
}

pub fn router(bridge: Arc<Bridge>) -> Router {
    Router::new()
        .route("/api/room/endpoint", get(endpoint))
        .route(
            "/api/room/relay/{*path}",
            any(forward).layer(DefaultBodyLimit::max(MAX_BODY)),
        )
        .with_state(bridge)
}

/// The endpoint's origin, or `null`: the player shows it (and the origin an invitation names) to the listener.
async fn endpoint(State(bridge): State<Arc<Bridge>>) -> axum::Json<serde_json::Value> {
    axum::Json(json!({ "relay": bridge.relay }))
}

fn refuse(status: StatusCode, error: &str) -> Response {
    (status, axum::Json(json!({ "error": error }))).into_response()
}

/// A room path: `v1/rooms/<id>[/<name>[/<id>[/<name>]]]`, segments of letters, digits, `-` and `_` only.
fn path_ok(path: &str) -> bool {
    let mut parts = path.split('/');
    parts.next() == Some("v1")
        && parts.next() == Some("rooms")
        && path.split('/').count() <= 7
        && path
            .split('/')
            .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
}

/// The two numbers a poll carries, and nothing else.
fn query_ok(query: &str) -> bool {
    query.split('&').all(|pair| {
        pair.split_once('=').is_some_and(|(k, v)| {
            matches!(k, "after" | "wait") && !v.is_empty() && v.len() <= 16 && v.bytes().all(|b| b.is_ascii_digit())
        })
    })
}

async fn forward(
    State(bridge): State<Arc<Bridge>>,
    method: Method,
    Path(path): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(relay) = bridge.relay.as_deref() else {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, "no_endpoint");
    };
    if !matches!(method, Method::GET | Method::PUT | Method::POST | Method::DELETE) || !path_ok(&path) {
        return refuse(StatusCode::BAD_REQUEST, "path");
    }
    let mut url = format!("{relay}/{path}");
    if let Some(q) = query.filter(|q| !q.is_empty()) {
        if !query_ok(&q) {
            return refuse(StatusCode::BAD_REQUEST, "query");
        }
        url.push('?');
        url.push_str(&q);
    }
    let mut request = bridge.client.request(method, url);
    if let Some(token) = headers.get("x-room-token") {
        request = request.header("x-room-token", token);
    }
    if !body.is_empty() {
        request = request.header(header::CONTENT_TYPE, "application/json").body(body);
    }
    let answer = match request.send().await {
        Ok(a) => a,
        Err(e) => {
            // The reason (a timeout, a refused connection) is the listener's own to read in their log.
            tracing::debug!("room endpoint unreachable: {e}");
            return refuse(StatusCode::BAD_GATEWAY, "unreachable");
        }
    };
    let status = StatusCode::from_u16(answer.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let time = answer.headers().get("x-room-time").cloned();
    let Some(bytes) = read_capped(answer).await else {
        return refuse(StatusCode::BAD_GATEWAY, "unreachable");
    };
    let mut out = (status, [(header::CONTENT_TYPE, "application/json")], bytes).into_response();
    if let Some(t) = time {
        out.headers_mut().insert("x-room-time", t);
    }
    out
}

/// The most a room endpoint's answer may hold: the largest sealed state (256 KiB) with room for its envelope. An
/// endpoint is outside the hub's control, so an answer past this is refused instead of read into memory.
const MAX_ANSWER: usize = 1 << 20;

async fn read_capped(mut answer: reqwest::Response) -> Option<Bytes> {
    if answer.content_length().is_some_and(|n| n > MAX_ANSWER as u64) {
        return None;
    }
    let mut out = Vec::new();
    while let Some(chunk) = answer.chunk().await.ok()? {
        if out.len() + chunk.len() > MAX_ANSWER {
            return None;
        }
        out.extend_from_slice(&chunk);
    }
    Some(Bytes::from(out))
}

#[cfg(test)]
mod tests;
