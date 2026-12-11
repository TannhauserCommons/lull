//! The hub's room-only bridge to the room endpoint (ADR-0106): `/api/room/relay/v1/rooms/...`.
//!
//! The player talks to its own hub, same origin, and the hub calls the endpoint the listener configured
//! (`LULL_ROOM_RELAY`). What leaves is a fresh request: the method, the room path, the numeric `after` and `wait`
//! of a poll, the JSON body, and the room token. Never the player's Origin, Referer, cookies, authorization or
//! device token, and never the hub's own address, because nothing of the incoming request is copied but those.
//! The destination is the configured origin alone, so a player (or an invitation) can't aim the hub elsewhere.
//!
//! With a Tor proxy configured (`LULL_ROOM_PROXY`) every call goes through it, the endpoint's name resolved by the
//! proxy (`socks5h`), so the endpoint sees the proxy's exit and the hub's resolver never learns the endpoint. There
//! is no direct fallback: a proxy that is down fails the call. A player that started its room on the proxy says so
//! with `x-room-route: tor`, and a hub that has since lost the setting refuses instead of sending directly.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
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

/// The request header a player sets when its room was opened on the Tor proxy.
const ROUTE: &str = "x-room-route";

/// How the last call through the proxy ended, for the status the listener reads.
const LINK_UNKNOWN: u8 = 0;
const LINK_OK: u8 = 1;
const LINK_FAILED: u8 = 2;

pub struct Bridge {
    /// The room endpoint's origin; `None` until the listener sets one.
    relay: Option<String>,
    /// The Tor proxy (`host:port`) every call goes through; `None` sends directly.
    proxy: Option<String>,
    link: AtomicU8,
    client: reqwest::Client,
}

impl Bridge {
    pub fn new(relay: Option<String>, proxy: Option<String>) -> Result<Bridge, reqwest::Error> {
        // No redirects (the endpoint is where it is), no cookie jar, and a fixed generic agent.
        let mut builder = reqwest::Client::builder()
            .user_agent("lull-room")
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(TIMEOUT);
        if let Some(address) = &proxy {
            // `no_proxy` first: it drops the environment's proxies, and the proxy added after it has no bypass list,
            // so `NO_PROXY` can never send a room call around Tor.
            builder = builder
                .no_proxy()
                .proxy(reqwest::Proxy::all(format!("socks5h://{address}"))?);
        }
        Ok(Bridge {
            relay,
            proxy,
            link: AtomicU8::new(LINK_UNKNOWN),
            client: builder.build()?,
        })
    }

    fn note_link(&self, state: u8) {
        if self.proxy.is_some() {
            self.link.store(state, Ordering::Relaxed);
        }
    }

    /// Whether the proxy accepts a connection now. This asks the proxy alone, never the internet, so nothing about the
    /// hub's address leaves it.
    async fn proxy_reachable(&self, address: &str) -> bool {
        tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect(address))
            .await
            .is_ok_and(|r| r.is_ok())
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
/// `proxy` is `null` for a hub that sends directly, else the proxy's address, whether it accepts connections now and how
/// the last room call through it ended (`ok`, `failed` or `unknown` before any).
async fn endpoint(State(bridge): State<Arc<Bridge>>) -> axum::Json<serde_json::Value> {
    let proxy = match &bridge.proxy {
        None => serde_json::Value::Null,
        Some(address) => json!({
            "address": address,
            "reachable": bridge.proxy_reachable(address).await,
            "link": match bridge.link.load(Ordering::Relaxed) {
                LINK_OK => "ok",
                LINK_FAILED => "failed",
                _ => "unknown",
            },
        }),
    };
    axum::Json(json!({ "relay": bridge.relay, "proxy": proxy }))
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
    match headers.get(ROUTE).map(|v| v.as_bytes()) {
        None => {}
        // The room began on Tor and this hub no longer has the proxy: nothing may go out directly.
        Some(b"tor") if bridge.proxy.is_none() => return refuse(StatusCode::CONFLICT, "route_changed"),
        Some(b"tor") => {}
        Some(_) => return refuse(StatusCode::BAD_REQUEST, "route"),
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
            bridge.note_link(LINK_FAILED);
            // The reason (a timeout, a refused connection) is the listener's own to read in their log.
            tracing::debug!("room endpoint unreachable: {e}");
            return refuse(StatusCode::BAD_GATEWAY, "unreachable");
        }
    };
    bridge.note_link(LINK_OK);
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
