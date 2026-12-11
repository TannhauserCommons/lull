# Listen along

A host shares what the player is playing, a few friends follow it on their own hubs, and nothing readable passes through a third party. Behind the `listen-along` switch (`lull_core::flags`, off by default). Decision and alternatives: [ADR-0106](../adr/0106-listen-along-rooms-are-sealed-in-the-browser.md).

| Piece | Where |
|---|---|
| The room endpoint (`lull-room-relay`): a bounded, in-memory relay of sealed state | `crates/room/src/relay.rs` |
| The hub's bridge to it: `/api/room/relay/*`, `GET /api/room/endpoint` | `crates/room/src/bridge.rs` |
| Rooms, sealing, host and guest | `web/room.js` |
| What a snapshot may hold, invitations, the phrase, where a guest should be | `web/room-rules.js` (tests: `tests/web/room-rules.test.mjs`) |
| The `/listen` page | `web/screens/listen.js`, `listen.css` |
| The player's side (`P.roomEnter`, `P.follow`, `P.roomHold`, `P.roomLeave`, a guest's transport lock), loaded with the room through `P.engine` | `web/room-player.js`; the hooks that stay at start (`P.roomActive`, no recording, no radio) are in `web/app.js`, search "listen along" |
| The invitation's landing page (GitHub Pages) | `site/listen.html`, `site/listen.js` |

## What a room is

- **The host's actual player queue**, never a saved playlist. Playing a playlist fills the queue through the normal player action and so reaches the room; editing one in the Library changes nothing in it. The host keeps every control: play, pause, seek, skip, reorder, remove.
- **Several guests**, each through their own invitation: single use, 15 minutes, revocable. A link or a message in any chat (Discord included) carries it; the room's state never goes through that chat.
- **"Let guests add songs"**, off by default, per room. A guest may then only append a verified public recording; the host's hub checks the switch as each request arrives, and turning it off rejects new requests without removing songs already queued.
- Guests see how many are listening, never who.
- **Ending:** the host stays at its queue and position. A guest gets its own earlier queue back, paused.
- A room is **not** part of Connect's hand-off, Discord presence, play history, taste, Last.fm or the outbox; a guest's plays are not recorded. Private listening prevents entering a room and leaves it when switched on. Classic mode is unavailable in a room (Webamp would bypass it).

## What is shared

A snapshot is JSON, sealed before it leaves the browser:

| Field | Holds |
|---|---|
| `v`, `rev` | format version 1; revision, increasing per room |
| `entries` | up to 300 songs: an order-keeping id local to the room, and a **reference** or `null` |
| `active` | the id of the playing entry |
| `state`, `pos`, `clock` | `playing`, `paused`, `buffering` or `idle`; the position in seconds at the endpoint's clock time `clock` (ms) |
| `listeners`, `adds` | the participant count and whether guests may add |

A **reference** is a share path (`/1/song/<artist>/<title>?…public ids…&len=`), built from `GET /api/share/track/{id}` and only when its source is `songlink` (a public catalogue lists the song). A song with no public identity is a `null` place: guests see an unavailable song there and learn nothing of it. Never shared: audio, tags, file paths, peer names, device ids, hub addresses, credentials. A queue over 300 shares 300 songs around the playing one.

A guest finds each reference on its own hub (`GET /api/open?link=`) and plays that audio only when its length is within 3 s of the shared one (`len`), so another edit never stands in for the song; otherwise the entry shows "Source unavailable". That stand-in has no identity of its own: a guest has no retry, source or skip buttons on it (transport, retry and source choices are locked, and Skip is the host's), and nothing can be liked, saved or put in a playlist under it. The Listen along screen shows Join a friend first when an invitation was opened, and the host's preview counts the queue it checked while the lookups run.

## Following

The host publishes one snapshot per committed change (player events, a 1 s check for seeks and jumps). A guest takes only a revision newer than the one it holds, projects the position forward from the anchor (`pos + (now - clock)` while playing), and seeks only when more than 0.5 s off and not more than once per 3 s. Both sides estimate the endpoint's clock from the shortest round trip of recent calls, so devices with wrong clocks agree. A guest that loses the endpoint pauses (`P.roomHold`) and never plays on by itself; one that is buffering catches up without pausing the host. The target is under 500 ms of drift within 2 s.

## Cryptography and privacy

- The invitation is a link to the landing page whose `#` carries `{v, r (room), s (secret), k (host public key), u (endpoint)}`. Browsers never send a `#` to a server; the landing page removes it from the address and makes no requests (its policy allows none).
- Each invitation has its own ECDH P-256 key on the host. The guest sends its own public key when it claims the invitation. Both derive a pairwise AES-GCM key: HKDF-SHA256 over the shared secret, salted with the invitation secret the endpoint never sees.
- Both sides compute a four-word phrase from the room, the invitation id and both public keys. The host admits a guest only after the friend reads out the same phrase over another channel; someone who intercepted the invitation produces a different one.
- Admission seals the room key (32 random bytes, an `epoch`) to that guest alone. Snapshots are AES-GCM under the room key; their associated data binds room, epoch and revision, so a replay under another revision or room fails to open. Requests from guests are sealed under the room key.
- Removing an admitted guest (or its leaving) raises the epoch: a new room key is sealed to each remaining guest, and later snapshots are sealed with it.
- The endpoint stores ciphertext, public keys, hashes of the tokens and the timing of calls, and logs nothing (the binary installs no request logging). It learns a room's size and when things change.
- Hubs reach it through the bridge only: it sends the configured origin and nothing of the player (no `Origin`, `Referer`, cookies, authorisation, `User-Agent` of the browser), allows only the v1 paths and numeric `after` / `wait`, follows no redirect, and reveals no address in an error. The bridge calls only the origin set in `LULL_ROOM_RELAY`; an invitation naming another is refused with the offer to set it.
- Discord gets only the invitation text a person pastes there. lull has no Discord integration for rooms and runs no endpoint of its own.

## The room endpoint

Anyone can run one: `lull room-relay` (the hub's own binary and container image, so `docker run … ghcr.io/tannhausercommons/lull room-relay`), or the standalone `lull-room-relay` (`cargo build -p lull-room --release --bin lull-room-relay`). It serves plain HTTP (`LULL_ROOM_RELAY_LISTEN`, default `127.0.0.1:8099`) and keeps everything in memory, bounded: 256 rooms, 12 members each, 24 invitations, state 256 KiB, small bodies 8 KiB, 64 pending guest requests. A room whose host is silent for 15 minutes ends; ended rooms are swept after 60 s. Put it behind an HTTPS reverse proxy (Caddy, nginx or a tunnel) that logs no request bodies; lull only accepts an `https://` origin (or loopback `http://`).

### Hiding a hub's address (optional Tor proxy)

The endpoint sees the address its callers connect from, so a direct hub shows its own address and region. A hub can instead send room traffic through a Tor SOCKS5 proxy: **Listen along → Room endpoint → Tor proxy**, or `LULL_ROOM_PROXY=host:port`. Blank means Direct, and the screen says the endpoint can see the hub's address before a room starts or is joined.

- **Only room traffic.** The bridge's own client uses the proxy (`socks5h`: the proxy resolves the endpoint's name; the hub does not) with the usual HTTPS verification, no redirect and no environment proxy or `NO_PROXY`. Music, downloads, other services and the endpoint's protocol are untouched.
- **Per hub, host or guest.** Each hub chooses alone; a room can mix Tor and Direct hubs. The endpoint still sees room membership and timing, and Tor adds latency.
- **Never Direct by accident.** A proxy that is down fails the call (a guest holds as for any lost endpoint). A room opened on Tor sends `x-room-route: tor`; a hub restarted without the setting answers 409 instead of connecting directly.
- **Status without a probe.** `GET /api/room/endpoint` reports whether the proxy accepts a connection and how the last room call ended. Nothing asks an outside service for the hub's address.
- **Running Tor.** lull does not bundle it. Use Tor's `SocksPort` on a private listener the hub can reach: loopback for a hub on the same machine (`127.0.0.1:9050`), or a Tor container on the hub's private compose network (`tor:9050`, port not published). Never expose a SOCKS port to the internet.

Then give every hub that uses it the same origin: `LULL_ROOM_RELAY=https://rooms.example.org` (Settings, or `/listen`'s endpoint field), and turn on the switch `listen-along` (`LULL_FLAGS`). Everyone in a room uses the same endpoint.

### Endpoint API

JSON bodies; the `x-room-token` header carries the token. Every answer has `t` (ms, the endpoint's clock); a 204 has it in `x-room-time`. Reads with `wait` (at most 25 s) answer 204 when nothing is new.

| Request | Who | Does |
|---|---|---|
| `PUT /v1/rooms/{room}` / `DELETE` | host token | create (stores its hash) / end |
| `PUT /v1/rooms/{room}/invites/{id}` `{ttl}` / `DELETE` | host | open (ttl at most 3600 s) / withdraw |
| `POST …/invites/{id}/claim` `{pub}` | anyone with the id | single use; every refusal is the same 404; returns `{member, token}` |
| `GET …/members?after&wait` | host | members with their public keys and `admitted`, and the version `v` |
| `PUT …/members/{m}/grant` `{epoch, sealed}` / `GET …?after&wait` | host / that member | seal the room key to a member / wait for it |
| `DELETE …/members/{m}` | host or that member | remove / leave |
| `PUT …/state` `{rev, epoch, sealed}` | host | 409 when `rev` is not newer |
| `GET …/state?after&wait` | host, admitted members | the newest sealed snapshot; 410 `ended` or `removed` |
| `POST …/requests` `{sealed}` / `GET …?after&wait` | admitted member / host | guests' add requests |

## Doing it again, or testing it

`cargo test -p lull-room` covers the endpoint (single-use claims, identical refusals, expiry, stale revisions, long-polls, strangers, limits) and the bridge (the only headers it sends, the path and query allowlists, no address in an error). `node --test tests/web/room-rules.test.mjs` covers the rules. A flag-off hub makes no room requests and draws no Listen along control: `App.flag('listen-along')` guards the menu entry, the route and the scripts.
