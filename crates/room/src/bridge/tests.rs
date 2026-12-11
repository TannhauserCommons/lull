//! What the bridge sends and refuses (ADR-0106): a room path to the configured endpoint, and nothing of the player's own.

use std::sync::Mutex;

use axum::body::Body;
use axum::http::Request;
use axum::routing::any;
use tower::ServiceExt;

use super::*;

type Seen = Arc<Mutex<Vec<(String, Vec<String>)>>>;

/// An endpoint that records the path and the header names it was called with, and answers with its clock.
async fn recording_endpoint() -> (String, Seen) {
    let seen: Seen = Arc::default();
    let log = seen.clone();
    let app = Router::new().route(
        "/{*path}",
        any(move |uri: axum::http::Uri, headers: HeaderMap| {
            let log = log.clone();
            async move {
                let names = headers.keys().map(|k| k.as_str().to_owned()).collect();
                log.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push((uri.to_string(), names));
                ([("x-room-time", "42")], axum::Json(json!({ "ok": true })))
            }
        }),
    );
    // A failed bind leaves an empty origin, which every test that uses it fails on.
    let Ok(listener) = tokio::net::TcpListener::bind("127.0.0.1:0").await else {
        return (String::new(), seen);
    };
    let origin = listener
        .local_addr()
        .map_or_else(|_| String::new(), |a| format!("http://{a}"));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (origin, seen)
}

async fn call(app: &Router, method: &str, path: &str, headers: &[(&str, &str)]) -> StatusCode {
    let mut req = Request::builder().method(method).uri(path);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let res = app
        .clone()
        .oneshot(req.body(Body::from("{}")).unwrap_or_default())
        .await;
    res.map_or(StatusCode::INTERNAL_SERVER_ERROR, |r| r.status())
}

fn bridge_to(origin: Option<String>) -> Router {
    // No client leaves an empty router, whose 404s fail every test that uses it.
    Bridge::new(origin, None).map_or_else(|_| Router::new(), |b| router(Arc::new(b)))
}

#[tokio::test]
async fn a_room_call_leaves_with_the_room_token_and_none_of_the_players_headers() {
    let (origin, seen) = recording_endpoint().await;
    let app = bridge_to(Some(origin));
    let player = [
        ("x-room-token", "member.secret-0123456789"),
        ("cookie", "lull_device=abc"),
        ("authorization", "Bearer device-token"),
        ("origin", "https://my-hub.example"),
        ("referer", "https://my-hub.example/#/listen"),
        ("x-forwarded-for", "10.0.0.2"),
        ("user-agent", "lull/0.2.25 (hub)"),
    ];
    assert_eq!(
        call(
            &app,
            "GET",
            "/api/room/relay/v1/rooms/abc_DEF-123/state?after=4&wait=20",
            &player
        )
        .await,
        StatusCode::OK
    );
    let seen = seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    let (path, names) = seen.first().cloned().unwrap_or_default();
    assert_eq!(path, "/v1/rooms/abc_DEF-123/state?after=4&wait=20");
    for private in ["cookie", "authorization", "origin", "referer", "x-forwarded-for"] {
        assert!(!names.iter().any(|n| n == private), "{private} left the hub: {names:?}");
    }
    assert!(names.iter().any(|n| n == "x-room-token"), "{names:?}");
}

#[tokio::test]
async fn the_bridge_reaches_only_room_paths_with_poll_numbers_and_the_one_configured_endpoint() {
    let (origin, seen) = recording_endpoint().await;
    let app = bridge_to(Some(origin));
    for path in [
        "/api/room/relay/v1/rooms/../x",
        "/api/room/relay/v2/rooms/a",
        "/api/room/relay/v1/other/a",
        "/api/room/relay/v1/rooms/a%2E%2E",
        "/api/room/relay/v1/rooms/a/b/c/d/e/f",
        "/api/room/relay/v1/rooms/a/state?after=x",
        "/api/room/relay/v1/rooms/a/state?url=http://evil.example",
        "/api/room/relay/v1/rooms/a/state?after=1&after=2&k=v",
    ] {
        assert_eq!(call(&app, "GET", path, &[]).await, StatusCode::BAD_REQUEST, "{path}");
    }
    assert_eq!(
        call(&app, "PATCH", "/api/room/relay/v1/rooms/abc", &[]).await,
        StatusCode::BAD_REQUEST
    );
    assert!(
        seen.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty(),
        "a refused call reached the endpoint"
    );
}

#[tokio::test]
async fn without_an_endpoint_the_bridge_says_so_and_calls_nobody() {
    let app = bridge_to(None);
    assert_eq!(
        call(&app, "GET", "/api/room/relay/v1/rooms/abc", &[]).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn an_unreachable_endpoint_is_a_bad_gateway_that_names_no_address() {
    let app = bridge_to(Some("http://127.0.0.1:9".into()));
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/room/relay/v1/rooms/abc")
                .body(Body::empty())
                .unwrap_or_default(),
        )
        .await;
    let res = res.unwrap_or_default();
    assert_eq!(res.status(), StatusCode::BAD_GATEWAY);
    let body = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap_or_default();
    assert!(!String::from_utf8_lossy(&body).contains("127.0.0.1"), "{body:?}");
}

#[tokio::test]
async fn an_endpoint_that_answers_with_more_than_a_state_can_hold_is_a_bad_gateway() {
    let big = Router::new().route("/{*path}", any(|| async { vec![b'x'; MAX_ANSWER + 1] }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await;
    assert!(listener.is_ok(), "no local port to serve the oversize answer");
    let Ok(listener) = listener else { return };
    let origin = listener
        .local_addr()
        .map_or_else(|_| String::new(), |a| format!("http://{a}"));
    tokio::spawn(async move {
        let _ = axum::serve(listener, big).await;
    });
    let status = call(&bridge_to(Some(origin)), "GET", "/api/room/relay/v1/rooms/abc", &[]).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn an_endpoint_that_drops_mid_answer_is_a_bad_gateway_not_a_short_answer() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await;
    assert!(listener.is_ok(), "no local port to serve the cut answer");
    let Ok(listener) = listener else { return };
    let origin = listener
        .local_addr()
        .map_or_else(|_| String::new(), |a| format!("http://{a}"));
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\nshort")
                .await;
        }
    });
    let status = call(&bridge_to(Some(origin)), "GET", "/api/room/relay/v1/rooms/abc", &[]).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
}

/// A SOCKS5 proxy that records the destination each client asked for, by name when it was sent as one, and then
/// connects to `target` instead, standing in for Tor's exit.
async fn socks_proxy(target: std::net::SocketAddr) -> (String, Arc<Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let asked: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = asked.clone();
    let Ok(listener) = tokio::net::TcpListener::bind("127.0.0.1:0").await else {
        return (String::new(), asked);
    };
    let address = listener.local_addr().map_or_else(|_| String::new(), |a| a.to_string());
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let log = log.clone();
            tokio::spawn(async move {
                let mut head = [0u8; 2];
                client.read_exact(&mut head).await.ok()?;
                let mut methods = vec![0u8; usize::from(head[1])];
                client.read_exact(&mut methods).await.ok()?;
                client.write_all(&[5, 0]).await.ok()?;
                let mut req = [0u8; 4];
                client.read_exact(&mut req).await.ok()?;
                let asked = match req[3] {
                    3 => {
                        let mut len = [0u8; 1];
                        client.read_exact(&mut len).await.ok()?;
                        let mut name = vec![0u8; usize::from(len[0])];
                        client.read_exact(&mut name).await.ok()?;
                        format!("name:{}", String::from_utf8_lossy(&name))
                    }
                    1 => {
                        let mut ip = [0u8; 4];
                        client.read_exact(&mut ip).await.ok()?;
                        format!("ip:{}", std::net::Ipv4Addr::from(ip))
                    }
                    other => format!("atyp:{other}"),
                };
                let mut port = [0u8; 2];
                client.read_exact(&mut port).await.ok()?;
                log.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(asked);
                let mut upstream = tokio::net::TcpStream::connect(target).await.ok()?;
                client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.ok()?;
                tokio::io::copy_bidirectional(&mut client, &mut upstream).await.ok()
            });
        }
    });
    (address, asked)
}

fn host_port(origin: &str) -> std::net::SocketAddr {
    origin
        .trim_start_matches("http://")
        .parse()
        .unwrap_or_else(|_| std::net::SocketAddr::from(([127, 0, 0, 1], 1)))
}

fn bridge_via(relay: &str, proxy: Option<String>) -> Router {
    Bridge::new(Some(relay.to_owned()), proxy).map_or_else(|_| Router::new(), |b| router(Arc::new(b)))
}

#[tokio::test]
async fn with_a_proxy_the_endpoint_name_goes_to_the_proxy_unresolved_and_the_headers_stay_the_same() {
    let (origin, seen) = recording_endpoint().await;
    let (proxy, asked) = socks_proxy(host_port(&origin)).await;
    // A name nothing resolves: the call can only arrive if the proxy was given the name.
    let app = bridge_via("http://relay.invalid:8099", Some(proxy));
    let player = [
        ("x-room-token", "member.secret-0123456789"),
        ("x-room-route", "tor"),
        ("x-forwarded-for", "10.0.0.2"),
        ("cookie", "lull_device=abc"),
    ];
    assert_eq!(
        call(
            &app,
            "GET",
            "/api/room/relay/v1/rooms/abc/state?after=1&wait=0",
            &player
        )
        .await,
        StatusCode::OK
    );
    let asked = asked.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    assert_eq!(asked, vec!["name:relay.invalid".to_owned()]);
    let seen = seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    let (_, names) = seen.first().cloned().unwrap_or_default();
    for private in [
        "x-room-route",
        "x-forwarded-for",
        "cookie",
        "origin",
        "referer",
        "forwarded",
        "via",
    ] {
        assert!(
            !names.iter().any(|n| n == private),
            "{private} reached the endpoint: {names:?}"
        );
    }
}

#[tokio::test]
async fn a_proxy_that_is_down_fails_the_call_and_nothing_goes_out_directly() {
    let (origin, seen) = recording_endpoint().await;
    // A port nothing listens on: bound once to get a free number, then closed.
    let dead = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
        Ok(l) => l.local_addr().map_or_else(|_| String::new(), |a| a.to_string()),
        Err(_) => String::new(),
    };
    let app = bridge_via(&origin, Some(dead));
    assert_eq!(
        call(&app, "PUT", "/api/room/relay/v1/rooms/abc", &[("x-room-token", "t")]).await,
        StatusCode::BAD_GATEWAY
    );
    assert!(
        seen.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty(),
        "the endpoint was reached without the proxy"
    );
}

#[tokio::test]
async fn a_room_begun_on_tor_is_refused_by_a_hub_that_lost_its_proxy_and_sends_nothing() {
    let (origin, seen) = recording_endpoint().await;
    let app = bridge_to(Some(origin));
    assert_eq!(
        call(
            &app,
            "GET",
            "/api/room/relay/v1/rooms/abc/state",
            &[("x-room-route", "tor")]
        )
        .await,
        StatusCode::CONFLICT
    );
    assert_eq!(
        call(
            &app,
            "GET",
            "/api/room/relay/v1/rooms/abc/state",
            &[("x-room-route", "elsewhere")]
        )
        .await,
        StatusCode::BAD_REQUEST
    );
    assert!(
        seen.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty(),
        "a refused call reached the endpoint"
    );
}

async fn endpoint_status(app: Router) -> serde_json::Value {
    let res = app
        .oneshot(
            Request::builder()
                .uri("/api/room/endpoint")
                .body(Body::empty())
                .unwrap_or_default(),
        )
        .await;
    let bytes = match res {
        Ok(r) => axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap_or_default(),
        Err(_) => Bytes::new(),
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

#[tokio::test]
async fn the_endpoint_answer_names_the_proxy_and_how_it_is_doing_without_asking_the_internet() {
    let (origin, _seen) = recording_endpoint().await;
    let (proxy, _asked) = socks_proxy(host_port(&origin)).await;
    let app = bridge_via(&origin, Some(proxy.clone()));
    let before = endpoint_status(app.clone()).await;
    assert_eq!(
        before["proxy"],
        json!({ "address": proxy, "reachable": true, "link": "unknown" })
    );
    assert_eq!(
        call(&app, "GET", "/api/room/relay/v1/rooms/abc/state", &[]).await,
        StatusCode::OK
    );
    assert_eq!(endpoint_status(app).await["proxy"]["link"], "ok");
    assert_eq!(
        endpoint_status(bridge_to(Some(origin))).await["proxy"],
        serde_json::Value::Null
    );
}
