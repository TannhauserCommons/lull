//! The room endpoint: a relay of encrypted listen-along state (ADR-0106, docs/context/listen-along.md).
//!
//! It is neutral by construction. It stores what a room's members hand it and never reads it: the room's state,
//! guests' song requests and the key grants are ciphertext the members' players seal and open (`web/room.js`).
//! It sees a room id, ciphertext, sizes, times and network addresses, and it logs none of them. It has no
//! accounts: a room's host proves itself by a random token whose hash it keeps, a guest by the token the
//! endpoint hands it when it claims an invitation. Everything is in memory and bounded; a room that its host
//! stops calling is dropped.
//!
//! Every JSON answer carries `t`, the endpoint's clock in ms, which the players use to line their clocks up.
//! Reading calls wait (`wait` seconds, at most `MAX_WAIT_S`) until there is something newer than `after`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;

/// Rooms the endpoint holds at once.
const MAX_ROOMS: usize = 256;
/// Guests per room, admitted or waiting: a listen-along is friends, not a stage.
const MAX_MEMBERS: usize = 12;
const MAX_INVITES: usize = 24;
/// A room whose host has not called for this long is gone.
const HOST_SILENCE: Duration = Duration::from_secs(15 * 60);
const MAX_INVITE_TTL_S: u64 = 3600;
const MAX_WAIT_S: u64 = 25;
/// A sealed snapshot of a 300-song queue is about 100 KiB; a request, a grant or a claim a few hundred bytes.
const MAX_STATE_BYTES: usize = 256 * 1024;
const MAX_SMALL_BYTES: usize = 8 * 1024;
const MAX_REQUESTS: usize = 64;

pub struct Relay {
    rooms: Mutex<HashMap<String, Room>>,
}

struct Room {
    host: [u8; 32],
    touched: Instant,
    ended: bool,
    invites: HashMap<String, Invite>,
    members: HashMap<String, Member>,
    /// Counts every change to `members`, so the host's wait knows what it has seen.
    members_version: u64,
    state: Option<Sealed>,
    requests: VecDeque<(u64, String, String)>,
    next_request: u64,
    wake: Arc<Notify>,
}

struct Invite {
    expires: Instant,
    claimed: bool,
}

struct Member {
    token: [u8; 32],
    public: String,
    /// The invitation it claimed: the host's phrase for the guest is made from it.
    invite: String,
    grant: Option<Sealed>,
}

#[derive(Clone)]
struct Sealed {
    rev: u64,
    epoch: u64,
    sealed: String,
}

impl Default for Relay {
    fn default() -> Self {
        Relay {
            rooms: Mutex::new(HashMap::new()),
        }
    }
}

impl Relay {
    fn rooms(&self) -> std::sync::MutexGuard<'_, HashMap<String, Room>> {
        self.rooms.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Drops the rooms whose host went quiet, and ended rooms once their members had time to hear it.
    pub fn sweep(&self) {
        let now = Instant::now();
        let mut rooms = self.rooms();
        rooms.retain(|_, room| {
            let keep = now.duration_since(room.touched)
                < if room.ended {
                    Duration::from_secs(60)
                } else {
                    HOST_SILENCE
                };
            if !keep {
                room.ended = true;
                room.wake.notify_waiters();
            }
            keep
        });
    }
}

/// The endpoint's routes, and the task that sweeps its rooms every half minute (ends with the router's last clone).
pub fn router(relay: Arc<Relay>) -> Router {
    let sweeper = Arc::downgrade(&relay);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        loop {
            tick.tick().await;
            let Some(relay) = sweeper.upgrade() else { return };
            relay.sweep();
        }
    });
    Router::new()
        .route("/v1/rooms/{room}", put(create).delete(end))
        .route("/v1/rooms/{room}/invites/{invite}", put(add_invite).delete(drop_invite))
        .route("/v1/rooms/{room}/invites/{invite}/claim", post(claim))
        .route("/v1/rooms/{room}/members", get(members))
        .route("/v1/rooms/{room}/members/{member}", axum::routing::delete(remove))
        .route("/v1/rooms/{room}/members/{member}/grant", put(give).get(grant))
        .route(
            "/v1/rooms/{room}/state",
            put(publish).get(read).layer(DefaultBodyLimit::max(MAX_STATE_BYTES)),
        )
        .route("/v1/rooms/{room}/requests", post(ask).get(requests))
        .layer(DefaultBodyLimit::max(MAX_SMALL_BYTES))
        .with_state(relay)
}

// ---------- answers ----------

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0))
}

fn ok(mut body: Value) -> Response {
    body["t"] = json!(now_ms());
    (StatusCode::OK, Json(body)).into_response()
}

fn fail(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({ "error": error, "t": now_ms() }))).into_response()
}

/// A refusal carried up through the room's helpers: small, so the `Err` side stays cheap, and made into the answer last.
struct Refusal(StatusCode, &'static str);

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        fail(self.0, self.1)
    }
}

fn deny(status: StatusCode, error: &'static str) -> Refusal {
    Refusal(status, error)
}

/// A wait that ended with nothing new.
fn nothing() -> Response {
    (StatusCode::NO_CONTENT, [("x-room-time", now_ms().to_string())]).into_response()
}

// ---------- who is asking ----------

fn sha(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

fn token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("x-room-token")?
        .to_str()
        .ok()
        .filter(|t| (16..=128).contains(&t.len()))
}

fn is_host(room: &Room, headers: &HeaderMap) -> bool {
    token(headers).is_some_and(|t| sha(t) == room.host)
}

/// The member a token names: `<member id>.<secret>`.
fn member_of<'a>(room: &'a Room, headers: &HeaderMap) -> Option<(&'a str, &'a Member)> {
    let t = token(headers)?;
    let (id, _) = t.split_once('.')?;
    let (id, member) = room.members.get_key_value(id)?;
    (sha(t) == member.token).then_some((id.as_str(), member))
}

/// An id a client chose (a room, an invitation): base64url, 16 to 64 characters.
fn id_ok(id: &str) -> bool {
    (16..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn random_id() -> String {
    let mut bytes = [0u8; 16];
    // A failing system random source leaves no safe token to hand out: a fixed one would be guessable.
    if getrandom::fill(&mut bytes).is_err() {
        return String::new();
    }
    B64.encode(bytes)
}

/// The answer to a caller that is no member: the room ended, the guest was removed (its token's id is no longer a
/// member), or the token is simply wrong.
fn refuse(room: &Room, headers: &HeaderMap) -> Refusal {
    let known = token(headers)
        .and_then(|t| t.split_once('.'))
        .is_some_and(|(id, _)| room.members.contains_key(id));
    match (room.ended, token(headers).is_some_and(|t| t.contains('.')), known) {
        (true, ..) => deny(StatusCode::GONE, "ended"),
        (false, true, false) => deny(StatusCode::GONE, "removed"),
        _ => deny(StatusCode::FORBIDDEN, "member"),
    }
}

/// `body` read as the JSON object an endpoint wants, or the answer that says it is not.
fn read_body<T: for<'de> Deserialize<'de>>(body: &Bytes) -> Result<T, Refusal> {
    serde_json::from_slice(body).map_err(|_| deny(StatusCode::BAD_REQUEST, "bad_body"))
}

/// Locks the room, refuses a stranger, and hands the room to `f` with the lock held. The room's own `wake`
/// is returned too, to tell waiters something changed.
fn with_room<T>(relay: &Relay, id: &str, f: impl FnOnce(&mut Room) -> Result<T, Refusal>) -> Result<T, Refusal> {
    let mut rooms = relay.rooms();
    let room = rooms.get_mut(id).ok_or_else(|| deny(StatusCode::NOT_FOUND, "room"))?;
    let out = f(room);
    room.wake.notify_waiters();
    out
}

// ---------- the host ----------

async fn create(State(relay): State<Arc<Relay>>, Path(room): Path<String>, headers: HeaderMap) -> Response {
    let Some(host) = token(&headers) else {
        return fail(StatusCode::UNAUTHORIZED, "token");
    };
    if !id_ok(&room) {
        return fail(StatusCode::BAD_REQUEST, "id");
    }
    let mut rooms = relay.rooms();
    if rooms.contains_key(&room) {
        return fail(StatusCode::CONFLICT, "exists");
    }
    if rooms.len() >= MAX_ROOMS {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "full");
    }
    rooms.insert(
        room,
        Room {
            host: sha(host),
            touched: Instant::now(),
            ended: false,
            invites: HashMap::new(),
            members: HashMap::new(),
            members_version: 0,
            state: None,
            requests: VecDeque::new(),
            next_request: 1,
            wake: Arc::new(Notify::new()),
        },
    );
    ok(json!({}))
}

async fn end(State(relay): State<Arc<Relay>>, Path(room): Path<String>, headers: HeaderMap) -> Response {
    let result = with_room(&relay, &room, |r| {
        if !is_host(r, &headers) {
            return Err(deny(StatusCode::FORBIDDEN, "host"));
        }
        r.ended = true;
        r.touched = Instant::now();
        r.state = None;
        r.members.clear();
        r.invites.clear();
        r.requests.clear();
        Ok(())
    });
    result.map_or_else(|e| e.into_response(), |()| ok(json!({})))
}

#[derive(Deserialize)]
struct InviteBody {
    ttl: u64,
}

async fn add_invite(
    State(relay): State<Arc<Relay>>,
    Path((room, invite)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let body: InviteBody = match read_body(&body) {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    if !id_ok(&invite) || body.ttl == 0 || body.ttl > MAX_INVITE_TTL_S {
        return fail(StatusCode::BAD_REQUEST, "invite");
    }
    let result = with_room(&relay, &room, |r| {
        if !is_host(r, &headers) {
            return Err(deny(StatusCode::FORBIDDEN, "host"));
        }
        r.touched = Instant::now();
        let now = Instant::now();
        r.invites.retain(|_, i| i.expires > now);
        if r.invites.len() >= MAX_INVITES {
            return Err(deny(StatusCode::TOO_MANY_REQUESTS, "invites"));
        }
        r.invites.insert(
            invite,
            Invite {
                expires: now + Duration::from_secs(body.ttl),
                claimed: false,
            },
        );
        Ok(())
    });
    result.map_or_else(|e| e.into_response(), |()| ok(json!({})))
}

async fn drop_invite(
    State(relay): State<Arc<Relay>>,
    Path((room, invite)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let result = with_room(&relay, &room, |r| {
        if !is_host(r, &headers) {
            return Err(deny(StatusCode::FORBIDDEN, "host"));
        }
        r.touched = Instant::now();
        r.invites.remove(&invite);
        Ok(())
    });
    result.map_or_else(|e| e.into_response(), |()| ok(json!({})))
}

#[derive(Deserialize)]
struct Poll {
    #[serde(default)]
    after: u64,
    #[serde(default)]
    wait: u64,
}

/// Waits up to `wait` seconds for `look` to find something, waking whenever the room changes.
async fn waiting<T>(
    relay: &Relay,
    id: &str,
    wait: u64,
    mut look: impl FnMut(&mut Room) -> Result<Option<T>, Refusal>,
) -> Result<Option<T>, Refusal> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(wait.min(MAX_WAIT_S));
    loop {
        // Subscribe before looking, so a change between the look and the wait is not missed.
        let wake = relay
            .rooms()
            .get(id)
            .map(|r| r.wake.clone())
            .ok_or_else(|| deny(StatusCode::NOT_FOUND, "room"))?;
        let notified = wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let found = {
            let mut rooms = relay.rooms();
            let room = rooms.get_mut(id).ok_or_else(|| deny(StatusCode::NOT_FOUND, "room"))?;
            look(room)?
        };
        if found.is_some() {
            return Ok(found);
        }
        if tokio::time::timeout_at(deadline, notified).await.is_err() {
            return Ok(None);
        }
    }
}

/// The guests so far: who waits, who is in. `v` counts changes; ask again `after` it to wait for the next.
async fn members(
    State(relay): State<Arc<Relay>>,
    Path(room): Path<String>,
    Query(poll): Query<Poll>,
    headers: HeaderMap,
) -> Response {
    let found = waiting(&relay, &room, poll.wait, |r| {
        if !is_host(r, &headers) {
            return Err(deny(StatusCode::FORBIDDEN, "host"));
        }
        r.touched = Instant::now();
        if r.members_version <= poll.after {
            return Ok(None);
        }
        let mut list: Vec<_> = r
            .members
            .iter()
            .map(|(id, m)| json!({ "id": id, "pub": m.public, "invite": m.invite, "admitted": m.grant.is_some() }))
            .collect();
        list.sort_by_key(|m| m["id"].as_str().map(str::to_owned));
        Ok(Some(json!({ "members": list, "v": r.members_version })))
    })
    .await;
    match found {
        Ok(Some(body)) => ok(body),
        Ok(None) => nothing(),
        Err(e) => e.into_response(),
    }
}

async fn give(
    State(relay): State<Arc<Relay>>,
    Path((room, member)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    #[derive(Deserialize)]
    struct Grant {
        epoch: u64,
        sealed: String,
    }
    let grant: Grant = match read_body(&body) {
        Ok(g) => g,
        Err(e) => return e.into_response(),
    };
    let result = with_room(&relay, &room, |r| {
        if !is_host(r, &headers) {
            return Err(deny(StatusCode::FORBIDDEN, "host"));
        }
        r.touched = Instant::now();
        let m = r
            .members
            .get_mut(&member)
            .ok_or_else(|| deny(StatusCode::NOT_FOUND, "member"))?;
        m.grant = Some(Sealed {
            rev: 0,
            epoch: grant.epoch,
            sealed: grant.sealed,
        });
        r.members_version += 1;
        Ok(())
    });
    result.map_or_else(|e| e.into_response(), |()| ok(json!({})))
}

/// A guest's wait for the room key the host seals to it.
async fn grant(
    State(relay): State<Arc<Relay>>,
    Path((room, member)): Path<(String, String)>,
    Query(poll): Query<Poll>,
    headers: HeaderMap,
) -> Response {
    let found = waiting(&relay, &room, poll.wait, |r| {
        let Some((id, m)) = member_of(r, &headers) else {
            return Err(refuse(r, &headers));
        };
        if id != member {
            return Err(deny(StatusCode::FORBIDDEN, "member"));
        }
        Ok(m.grant
            .clone()
            .filter(|g| g.epoch > poll.after)
            .map(|g| json!({ "epoch": g.epoch, "sealed": g.sealed })))
    })
    .await;
    match found {
        Ok(Some(body)) => ok(body),
        Ok(None) => nothing(),
        Err(e) => e.into_response(),
    }
}

/// The host removes a guest (and every later grant is for the others); a guest leaves by removing itself.
async fn remove(
    State(relay): State<Arc<Relay>>,
    Path((room, member)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let result = with_room(&relay, &room, |r| {
        let host = is_host(r, &headers);
        let own = member_of(r, &headers).is_some_and(|(id, _)| id == member);
        if !host && !own {
            return Err(deny(StatusCode::FORBIDDEN, "member"));
        }
        if host {
            r.touched = Instant::now();
        }
        if r.members.remove(&member).is_some() {
            r.members_version += 1;
        }
        Ok(())
    });
    result.map_or_else(|e| e.into_response(), |()| ok(json!({})))
}

// ---------- a guest joins ----------

#[derive(Deserialize)]
struct Claim {
    #[serde(rename = "pub")]
    public: String,
}

/// A guest's claim of an invitation: the first claim wins, and every refusal reads the same (an unknown, expired
/// or used invitation is indistinguishable), so the endpoint is no oracle for which invitations exist.
async fn claim(State(relay): State<Arc<Relay>>, Path((room, invite)): Path<(String, String)>, body: Bytes) -> Response {
    let claim: Claim = match read_body(&body) {
        Ok(c) => c,
        Err(e) => return e.into_response(),
    };
    if claim.public.is_empty() || claim.public.len() > 256 {
        return fail(StatusCode::BAD_REQUEST, "pub");
    }
    let secret = random_id();
    let member = random_id();
    if secret.is_empty() || member.is_empty() {
        return fail(StatusCode::INTERNAL_SERVER_ERROR, "random");
    }
    let result = with_room(&relay, &room, |r| {
        let no = || deny(StatusCode::NOT_FOUND, "invite");
        if r.ended {
            return Err(no());
        }
        let now = Instant::now();
        let i = r.invites.get_mut(&invite).ok_or_else(no)?;
        if i.claimed || i.expires <= now {
            return Err(no());
        }
        if r.members.len() >= MAX_MEMBERS {
            return Err(deny(StatusCode::SERVICE_UNAVAILABLE, "full"));
        }
        i.claimed = true;
        let token = format!("{member}.{secret}");
        r.members.insert(
            member.clone(),
            Member {
                token: sha(&token),
                public: claim.public,
                invite,
                grant: None,
            },
        );
        r.members_version += 1;
        Ok(token)
    });
    result.map_or_else(
        |e| e.into_response(),
        |token| ok(json!({ "member": token.split('.').next().unwrap_or_default(), "token": token })),
    )
}

// ---------- the room's state ----------

#[derive(Deserialize)]
struct Publish {
    rev: u64,
    epoch: u64,
    sealed: String,
}

async fn publish(
    State(relay): State<Arc<Relay>>,
    Path(room): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let p: Publish = match read_body(&body) {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };
    let result = with_room(&relay, &room, |r| {
        if !is_host(r, &headers) {
            return Err(deny(StatusCode::FORBIDDEN, "host"));
        }
        r.touched = Instant::now();
        // A revision at or below the newest is a stale or replayed write, never a newer state.
        if r.state.as_ref().is_some_and(|s| (s.epoch, s.rev) >= (p.epoch, p.rev)) {
            return Err(deny(StatusCode::CONFLICT, "stale"));
        }
        r.state = Some(Sealed {
            rev: p.rev,
            epoch: p.epoch,
            sealed: p.sealed,
        });
        Ok(())
    });
    result.map_or_else(|e| e.into_response(), |()| ok(json!({ "rev": p.rev })))
}

/// The newest state, once there is one newer than `after` (a revision). Members and the host may read.
async fn read(
    State(relay): State<Arc<Relay>>,
    Path(room): Path<String>,
    Query(poll): Query<Poll>,
    headers: HeaderMap,
) -> Response {
    let found = waiting(&relay, &room, poll.wait, |r| {
        if is_host(r, &headers) {
            r.touched = Instant::now();
        } else if member_of(r, &headers).is_none_or(|(_, m)| m.grant.is_none()) {
            return Err(refuse(r, &headers));
        }
        if r.ended {
            return Err(refuse(r, &headers));
        }
        Ok(r.state
            .clone()
            .filter(|s| s.rev > poll.after)
            .map(|s| json!({ "rev": s.rev, "epoch": s.epoch, "sealed": s.sealed })))
    })
    .await;
    match found {
        Ok(Some(body)) => ok(body),
        Ok(None) => nothing(),
        Err(e) => e.into_response(),
    }
}

// ---------- a guest asks for a song ----------

#[derive(Deserialize)]
struct Ask {
    sealed: String,
}

async fn ask(State(relay): State<Arc<Relay>>, Path(room): Path<String>, headers: HeaderMap, body: Bytes) -> Response {
    let ask: Ask = match read_body(&body) {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let result = with_room(&relay, &room, |r| {
        if member_of(r, &headers).is_none_or(|(_, m)| m.grant.is_none()) {
            return Err(refuse(r, &headers));
        }
        if r.requests.len() >= MAX_REQUESTS {
            return Err(deny(StatusCode::TOO_MANY_REQUESTS, "requests"));
        }
        let n = r.next_request;
        r.next_request += 1;
        let from = member_of(r, &headers).map(|(id, _)| id.to_owned()).unwrap_or_default();
        r.requests.push_back((n, from, ask.sealed));
        Ok(n)
    });
    result.map_or_else(|e| e.into_response(), |n| ok(json!({ "n": n })))
}

/// The host's wait for guests' requests newer than `after`; it also lets the endpoint drop what the host has read.
async fn requests(
    State(relay): State<Arc<Relay>>,
    Path(room): Path<String>,
    Query(poll): Query<Poll>,
    headers: HeaderMap,
) -> Response {
    let found = waiting(&relay, &room, poll.wait, |r| {
        if !is_host(r, &headers) {
            return Err(deny(StatusCode::FORBIDDEN, "host"));
        }
        r.touched = Instant::now();
        while r.requests.front().is_some_and(|(n, ..)| *n <= poll.after) {
            r.requests.pop_front();
        }
        if r.requests.is_empty() {
            return Ok(None);
        }
        let items: Vec<_> = r
            .requests
            .iter()
            .map(|(n, from, sealed)| json!({ "n": n, "member": from, "sealed": sealed }))
            .collect();
        Ok(Some(json!({ "items": items })))
    })
    .await;
    match found {
        Ok(Some(body)) => ok(body),
        Ok(None) => nothing(),
        Err(e) => e.into_response(),
    }
}

#[cfg(test)]
mod tests;
