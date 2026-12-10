//! The endpoint's rules, driven through its router as a player would (docs/context/listen-along.md#the-room-endpoint).

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use super::*;

const ROOM: &str = "room-aaaaaaaaaaaaaaaa";
const HOST: &str = "host-token-0123456789abcdef";
const INVITE: &str = "invite-aaaaaaaaaaaaaaa";

struct Call {
    method: Method,
    path: String,
    token: Option<String>,
    body: Value,
}

async fn send(app: &Router, call: Call) -> (StatusCode, Value) {
    let mut req = Request::builder().method(call.method).uri(call.path);
    if let Some(t) = call.token {
        req = req.header("x-room-token", t);
    }
    let body = if call.body.is_null() {
        Body::empty()
    } else {
        Body::from(call.body.to_string())
    };
    let res = app
        .clone()
        .oneshot(req.body(body).unwrap_or_default())
        .await
        .unwrap_or_default();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap_or_default();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn call(method: Method, path: &str, token: Option<&str>, body: Value) -> Call {
    Call {
        method,
        path: path.to_owned(),
        token: token.map(str::to_owned),
        body,
    }
}

fn host(method: Method, path: &str, body: Value) -> Call {
    call(method, path, Some(HOST), body)
}

/// A room with an invitation, claimed by a guest and admitted: the guest's token.
async fn room_with_guest(app: &Router) -> String {
    assert_eq!(
        send(app, host(Method::PUT, &format!("/v1/rooms/{ROOM}"), Value::Null))
            .await
            .0,
        StatusCode::OK
    );
    let invite = format!("/v1/rooms/{ROOM}/invites/{INVITE}");
    assert_eq!(
        send(app, host(Method::PUT, &invite, json!({ "ttl": 60 }))).await.0,
        StatusCode::OK
    );
    let (status, claimed) = send(
        app,
        call(
            Method::POST,
            &format!("{invite}/claim"),
            None,
            json!({ "pub": "guest-key" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (member, token) = (
        claimed["member"].as_str().unwrap_or_default(),
        claimed["token"].as_str().unwrap_or_default(),
    );
    let grant = host(
        Method::PUT,
        &format!("/v1/rooms/{ROOM}/members/{member}/grant"),
        json!({ "epoch": 1, "sealed": "box" }),
    );
    assert_eq!(send(app, grant).await.0, StatusCode::OK);
    token.to_owned()
}

#[tokio::test]
async fn an_invitation_admits_one_guest_and_every_other_claim_reads_alike() {
    let app = router(Arc::new(Relay::default()));
    let _ = room_with_guest(&app).await;
    let second = call(
        Method::POST,
        &format!("/v1/rooms/{ROOM}/invites/{INVITE}/claim"),
        None,
        json!({ "pub": "other" }),
    );
    let unknown = call(
        Method::POST,
        &format!("/v1/rooms/{ROOM}/invites/unknown-aaaaaaaaaaaaaa/claim"),
        None,
        json!({ "pub": "other" }),
    );
    let (used, unused) = (send(&app, second).await, send(&app, unknown).await);
    assert_eq!(used.0, StatusCode::NOT_FOUND);
    assert_eq!((used.0, used.1["error"].clone()), (unused.0, unused.1["error"].clone()));
}

#[tokio::test]
async fn an_expired_or_revoked_invitation_admits_nobody() {
    let app = router(Arc::new(Relay::default()));
    send(&app, host(Method::PUT, &format!("/v1/rooms/{ROOM}"), Value::Null)).await;
    let short = format!("/v1/rooms/{ROOM}/invites/{INVITE}");
    send(&app, host(Method::PUT, &short, json!({ "ttl": 1 }))).await;
    let revoked = format!("/v1/rooms/{ROOM}/invites/revoked-aaaaaaaaaaaaa");
    send(&app, host(Method::PUT, &revoked, json!({ "ttl": 60 }))).await;
    send(&app, host(Method::DELETE, &revoked, Value::Null)).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    for invite in [short, revoked] {
        let claim = call(Method::POST, &format!("{invite}/claim"), None, json!({ "pub": "k" }));
        assert_eq!(send(&app, claim).await.0, StatusCode::NOT_FOUND, "{invite}");
    }
}

#[tokio::test]
async fn only_the_host_publishes_and_a_stale_revision_never_replaces_a_newer_one() {
    let app = router(Arc::new(Relay::default()));
    let guest = room_with_guest(&app).await;
    let state = format!("/v1/rooms/{ROOM}/state");
    let sealed = |rev: u64, text: &str| json!({ "rev": rev, "epoch": 1, "sealed": text });
    assert_eq!(
        send(&app, host(Method::PUT, &state, sealed(2, "second"))).await.0,
        StatusCode::OK
    );
    assert_eq!(
        send(&app, host(Method::PUT, &state, sealed(1, "first"))).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        send(&app, host(Method::PUT, &state, sealed(2, "again"))).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        send(&app, call(Method::PUT, &state, Some(&guest), sealed(3, "mine")))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let (status, read) = send(&app, call(Method::GET, &state, Some(&guest), Value::Null)).await;
    assert_eq!(
        (status, read["rev"].clone(), read["sealed"].clone()),
        (StatusCode::OK, json!(2), json!("second"))
    );
}

#[tokio::test]
async fn a_guest_waiting_for_news_gets_it_when_the_host_publishes_and_nothing_at_the_deadline() {
    let app = router(Arc::new(Relay::default()));
    let guest = room_with_guest(&app).await;
    let state = format!("/v1/rooms/{ROOM}/state");
    let waiting = {
        let (app, guest, state) = (app.clone(), guest.clone(), state.clone());
        tokio::spawn(async move {
            send(
                &app,
                call(
                    Method::GET,
                    &format!("{state}?after=0&wait=10"),
                    Some(&guest),
                    Value::Null,
                ),
            )
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    send(
        &app,
        host(Method::PUT, &state, json!({ "rev": 1, "epoch": 1, "sealed": "news" })),
    )
    .await;
    let (status, body) = waiting.await.unwrap_or_default();
    assert_eq!((status, body["rev"].clone()), (StatusCode::OK, json!(1)));
    let quiet = send(
        &app,
        call(
            Method::GET,
            &format!("{state}?after=1&wait=1"),
            Some(&guest),
            Value::Null,
        ),
    )
    .await;
    assert_eq!(quiet.0, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn a_guest_without_the_room_key_a_stranger_and_a_removed_guest_read_nothing() {
    let app = router(Arc::new(Relay::default()));
    let guest = room_with_guest(&app).await;
    send(
        &app,
        host(
            Method::PUT,
            &format!("/v1/rooms/{ROOM}/state"),
            json!({ "rev": 1, "epoch": 1, "sealed": "x" }),
        ),
    )
    .await;
    let state = format!("/v1/rooms/{ROOM}/state");
    let stranger = "someone.else-token-0123456789";
    assert_eq!(
        send(&app, call(Method::GET, &state, Some(stranger), Value::Null))
            .await
            .0,
        StatusCode::GONE
    );
    assert_eq!(
        send(&app, call(Method::GET, &state, None, Value::Null)).await.0,
        StatusCode::FORBIDDEN
    );
    let invite = format!("/v1/rooms/{ROOM}/invites/second-aaaaaaaaaaaaaa");
    send(&app, host(Method::PUT, &invite, json!({ "ttl": 60 }))).await;
    let (_, claimed) = send(
        &app,
        call(Method::POST, &format!("{invite}/claim"), None, json!({ "pub": "k2" })),
    )
    .await;
    let ungranted = claimed["token"].as_str().unwrap_or_default().to_owned();
    assert_eq!(
        send(&app, call(Method::GET, &state, Some(&ungranted), Value::Null))
            .await
            .0,
        StatusCode::FORBIDDEN,
        "a guest the host has not admitted reads no state"
    );
    let member = guest.split('.').next().unwrap_or_default();
    send(
        &app,
        host(
            Method::DELETE,
            &format!("/v1/rooms/{ROOM}/members/{member}"),
            Value::Null,
        ),
    )
    .await;
    let (status, body) = send(&app, call(Method::GET, &state, Some(&guest), Value::Null)).await;
    assert_eq!((status, body["error"].clone()), (StatusCode::GONE, json!("removed")));
}

#[tokio::test]
async fn a_guest_asks_for_a_song_and_only_the_host_reads_the_request() {
    let app = router(Arc::new(Relay::default()));
    let guest = room_with_guest(&app).await;
    let path = format!("/v1/rooms/{ROOM}/requests");
    let ask = call(Method::POST, &path, Some(&guest), json!({ "sealed": "song" }));
    assert_eq!(send(&app, ask).await.0, StatusCode::OK);
    assert_eq!(
        send(&app, call(Method::GET, &path, Some(&guest), Value::Null)).await.0,
        StatusCode::FORBIDDEN
    );
    let (status, body) = send(&app, host(Method::GET, &format!("{path}?after=0"), Value::Null)).await;
    assert_eq!(
        (status, body["items"][0]["sealed"].clone()),
        (StatusCode::OK, json!("song"))
    );
    let drained = send(&app, host(Method::GET, &format!("{path}?after=1"), Value::Null)).await;
    assert_eq!(drained.0, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn ending_the_room_tells_every_guest_and_a_guest_who_waits_for_admission_reads_no_state() {
    let app = router(Arc::new(Relay::default()));
    let guest = room_with_guest(&app).await;
    let invite = format!("/v1/rooms/{ROOM}/invites/second-aaaaaaaaaaaaaa");
    send(&app, host(Method::PUT, &invite, json!({ "ttl": 60 }))).await;
    let (_, waiting) = send(
        &app,
        call(Method::POST, &format!("{invite}/claim"), None, json!({ "pub": "k2" })),
    )
    .await;
    let waiting = waiting["token"].as_str().unwrap_or_default().to_owned();
    let state = format!("/v1/rooms/{ROOM}/state");
    assert_eq!(
        send(&app, call(Method::GET, &state, Some(&waiting), Value::Null))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(
            &app,
            call(Method::DELETE, &format!("/v1/rooms/{ROOM}"), Some(&guest), Value::Null)
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(&app, host(Method::DELETE, &format!("/v1/rooms/{ROOM}"), Value::Null))
            .await
            .0,
        StatusCode::OK
    );
    let (status, body) = send(&app, call(Method::GET, &state, Some(&guest), Value::Null)).await;
    assert_eq!((status, body["error"].clone()), (StatusCode::GONE, json!("ended")));
    for (method, path, body) in [
        (
            Method::PUT,
            state.clone(),
            json!({ "rev": 9, "epoch": 1, "sealed": "late" }),
        ),
        (
            Method::PUT,
            format!("/v1/rooms/{ROOM}/invites/third-aaaaaaaaaaaaaaa"),
            json!({ "ttl": 60 }),
        ),
        (Method::GET, format!("/v1/rooms/{ROOM}/members?after=0"), Value::Null),
    ] {
        assert_eq!(
            send(&app, host(method, &path, body)).await.0,
            StatusCode::GONE,
            "an ended room takes nothing from its host: {path}"
        );
    }
}

#[tokio::test]
async fn a_room_holds_no_more_than_its_member_limit() {
    let app = router(Arc::new(Relay::default()));
    send(&app, host(Method::PUT, &format!("/v1/rooms/{ROOM}"), Value::Null)).await;
    for n in 0..=MAX_MEMBERS {
        let invite = format!("/v1/rooms/{ROOM}/invites/invite-{n:016}");
        send(&app, host(Method::PUT, &invite, json!({ "ttl": 60 }))).await;
        let claim = call(Method::POST, &format!("{invite}/claim"), None, json!({ "pub": "k" }));
        let expect = if n < MAX_MEMBERS {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        };
        assert_eq!(send(&app, claim).await.0, expect, "guest {n}");
    }
}
