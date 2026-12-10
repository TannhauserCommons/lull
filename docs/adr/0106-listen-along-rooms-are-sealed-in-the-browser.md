# ADR-0106: Listen-along rooms are sealed in the browser

- Status: accepted (the owner approved the plan: a Spotify-style listen along, joined by an invitation link or a private message, that syncs a host's queue and position, with nothing personal leaking)
- Date: 2026-12-10

## Context

lull has no accounts, and devices pair only with the listener's own hub (PROJECT.md). Listening along means two hubs, owned by two people, exchanging a queue and a position as they change, and the owner's first requirement is that nothing personal leaks. Anything in the middle sees who talks to whom and when, so the middle must learn as little as possible, and the people must be able to check that the person joining is the person invited.

## Decision

- **A neutral relay carries sealed state.** `lull-room-relay` (`crates/room`) keeps encrypted snapshots in memory, bounded, and logs nothing. The listener or a friend runs it behind HTTPS; lull does not operate one and Discord is never given room state, only a pasted invitation.
- **Everything cryptographic is in the browser** (WebCrypto, `web/room.js`), so the hub's own code, its logs and the endpoint never hold a key. The hub only proxies, through a bridge that sends the configured origin and nothing of the player.
- **Admission is checked by a person.** Each invitation has its own key pair and a secret in the link's fragment; both sides show a four-word phrase and the host admits only a matching one, read out over another channel. The room key is sealed to each admitted guest and replaced when one leaves.
- **A room follows the host's player queue**, shared as verified public recordings (share paths) or unnamed places, and nothing else. The host keeps transport; an optional switch, off by default, lets guests append verified public recordings.
- **The feature lands switched off** (`listen-along`) and changes no theme or design: the screen uses semantic tokens and the shared components.

## Alternatives not taken

- **An open relay run by lull, or Discord as the channel.** It would see room membership and timing for every user, and puts a third party in a privacy-first feature.
- **The hubs talking to each other directly.** Hubs are on private networks, sit behind NAT and would have to publish addresses to friends, which is itself personal.
- **Sealing in the hub (Rust).** The endpoint's operator is usually a friend running the same hub software; keeping keys in the browser keeps them out of the hub's logs and API.
- **Sharing saved playlists.** The ask is the queue as it plays; playlists would leak the listener's library.
- **A `lull://` scheme and changes to the apps.** A GitHub Pages landing page plus a paste field works in every browser and app with no app-shell change; a scheme can follow.

## Consequences

- Someone has to run the endpoint, and every hub in a room must use the same one (`LULL_ROOM_RELAY`). It ships in the hub's binary and image as `lull room-relay`, so no source build is needed, and nothing starts it unasked.
- The endpoint learns a room's size and when things change, not what is in it. A guest who learns the invitation and the phrase is a guest the host admitted, which is why the phrase is compared elsewhere.
- Songs without a public identity appear to guests as unavailable places.
- Mobile browsers may suspend a backgrounded page; a guest then pauses and catches up on return. Android background playback in the app's webview is untested.
