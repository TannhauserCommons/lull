# ADR-0019: A song's start asks a second peer when the first is silent

- Status: accepted (2026-11-30: the owner asked for it built, merged, released and deployed, without a switch)
- Date: 2026-11-30
- Updates: ADR-0015 ("Racing: considered, not adopted"), ADR-0018 (decision 9: "a song's start still asks one peer at a time")

## Context

A song with no cached copy starts like this (`fetch.rs` `soulseek`, `legs.rs`): one search, then one peer at a time, each given 6 s to send a first byte (`Patience::Brisk`, ADR-0018's 6 s rule, now Settings › Sources' start timeout), then the next. Measured on the hub on 2026-11-30, with slskd idle and its searches answering in about 2.3 s from 175-198 peers:

| Song | Search | First sound | What the 6 s rule did |
|---|---|---|---|
| Come as You Are | 2.3 s | 29.7 s | several silent peers in a row |
| Just Like Heaven | 2.3 s | 25.3 s | peer 1 never connected (6 s), the same peer asked again for another copy (6 s), a third silent (6 s), the fourth sent |
| Wish You Were Here | 2.4 s | 17.5 s | no Soulseek peer sent in time; YouTube played it |
| November Rain | (known) | 9.3 s | the top copy was a peer with 457 queued that claimed a free slot |

ADR-0018's 78 real fetches showed the shape of it: 47 % of requests send, a median 1.9 s after the request; the rest send nothing. One at a time, a cold start costs about 6 s for every silent peer before the one that sends, so a run of three silent peers is about 20 s of silence on every new song. Search time and slskd's search queue cost seconds; this costs tens of seconds.

ADR-0015 turned down racing a song's start because:
- it costs the peers an upload slot each, and cancelling a peer that was sending wastes its bandwidth and annoys users who ban clients that cancel a lot;
- it doubles the hub's demand on the listener's line just as the song should start.

ADR-0018 then raced the better copy with 3 lanes and capped cancels at 3 sending uploads per peer per day, but left the start alone.

## Decision

**Hedge, don't race.** The start asks its best copy as today. Only if that peer hasn't sent a byte after a short delay does it also ask the next copy, and so on, up to 3 asks in flight. The first copy whose bytes arrive starts the song; the other asks are cancelled at once.

1. **The hedge delay: 2 s**, a little over the measured median of 1.9 s from request to first byte. About half of starts send within it and never ask a second peer, so they cost exactly what they cost today. Each request keeps the start timeout (6 s by default).
2. **At most 3 asks in flight, and a distinct peer for each.** Copies are deduped per peer for the start, as for the race (ADR-0018 decision 1). A peer whose ask got no connection is not asked again during this start (fixed on its own first: Just Like Heaven above asked the same peer twice in a row, 12 s). Hedges are copies that pass the streaming minimum within its cap, in the profile's order; a hedge never searches or waits for a copy another fetch holds. Every ask counts toward the song's 5 peers, except one let go because another sent first: it didn't fail, and counting it left a song that had started nothing to fall back on (seen on the hub on 2026-11-30: a seek after a start of 3 asks, then a 2-ask fallback, ended the song at 29 %). The 2 s count from when the latest request went out, not from when lull chose the copy.
3. **Cancels cost the peers little.** An ask that hasn't sent is cancelled before the peer spends any bandwidth. An ask already sending when another copy wins is the only real cost: it counts toward ADR-0018's limit of 3 cancelled sending uploads per peer per day (`lanes.rs` `CANCELS_A_DAY`), and a peer over that limit is never asked as a hedge.
4. **It shares the hub's lanes.** Each ask in flight holds one of the hub's 4 lanes (`lanes.rs`) until its first byte: the first a start's, the others `Priority::Hedge`, after any playing song's first ask and before a better copy's race and preloads (ADR-0018 decision 7). Preloads, the listener's pick, saves and YouTube copies keep asking one at a time, and so does a copy whose first bytes an earlier fetch left in the cache (it plays them at once).
5. **What wins is the first byte.** The song starts on it, as today. How fast the winner keeps going is judged as today: a stall moves to the next copy. Using the race's speed gate before starting (3 s) would add 3 s to every start.
6. **The ranking feeds it.** The hedge asks copies in the profile's order, so it gets better as the ranking does: a copy whose peer claims a free slot but has a long queue no longer comes first (the queue-ranking fix of 2026-11-30).
7. **No switch.** The owner asked for it finished in one change rather than landed off (ADR-0096); it is checked on the hub, cold starts and seeking, before the release, and reverted if starts get worse.
8. **The mechanics are the race's** (`fetch/race/hedge.rs`, a child of `race.rs`): its lanes, claims, tending, cancels and handoff of the running leg to `legs`, with one more way to judge a lane (`Mode::Hedge`: the first byte passes). While asks are out, the fetch shows the first still asking as its source and lists them all (`Progress::asking`), so giving way to YouTube counts every peer asked.

## What it should give

Take ADR-0018's figures: 47 % of asks send, half of those within 2 s, and assume most of the rest within 4 s. Then:

| No peer has sent by | One at a time | Asks at 0, 2 and 4 s |
|---|---|---|
| 6 s | about 53 % | about 25 % |
| 8 s | about 40 % | about 17 % |
| 12 s | about 28 % | under 10 % |

Most cold songs should start in well under 10 s, instead of the 17-30 s measured above. That rests on the 2026-11-12 rates still holding: the build has to measure it.

## Considered

- **Keep one at a time with a shorter rule (3 s instead of 6 s).** It halves the cost of a silent peer but drops peers that would have sent at 3-6 s, and it still pays for silent peers one after another.
- **Race 3 lanes from the start, as the better copy does.** That's 3 requests on every start, including the half that need only one. ADR-0015's objections apply in full.
- **Check the peer before asking** (user info for slot and queue). ADR-0018 measured a median 1.07 s per peer, and the free-slot flag doesn't mean "sends now"; asking finds out in the same time.
- **Wait for the race's speed gate before starting.** It is better at picking the copy, but adds 3 s to every start; stalls are already handled after the start.

## Acceptance criteria

Against `fake_slskd`, like ADR-0018's race tests (`fetch/start_tests.rs`):
- A start whose first peer sends within 2 s asks no other peer.
- A start whose first peer is silent asks the second at 2 s and plays it when it sends; the silent ask is cancelled.
- No more than 3 asks in flight, each to a distinct peer; a peer that never connected isn't asked again in the same start.
- A peer already sending when another wins counts one cancel; over `CANCELS_A_DAY` it is never asked as a hedge.
- Hedges take hub lanes after playing songs' first asks and before preloads; preloads still ask one peer at a time.
- On the hub, cold-start times for 10 songs, before and after, published in the pull request.

## Consequences

- Cold starts should mostly fall well under 10 s; warm starts (cached, or the first peer sends) are unchanged.
- About half of starts briefly hold 2-3 of the hub's 4 lanes, so a preload may wait a few seconds longer for its lane.
- ADR-0015's objection is answered narrowly: extra asks happen only when the first is already silent, and cancelling a sending upload stays under ADR-0018's daily cap.
- This is the last number in the soulseek range (0010-0019); the next soulseek ADR needs a new range in `docs/context/workspace.md`.
