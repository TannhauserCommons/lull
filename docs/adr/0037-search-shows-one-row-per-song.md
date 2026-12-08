# ADR-0037: Search shows one row per song, over recordings

- Status: accepted; behind the `song-groups` switch (ADR-0096) until the build is finished
- Date: 2026-12-08

## Context

A song such as "I Can't Go for That (No Can Do)" is on dozens of releases, credited two ways, at lengths seconds apart, and search listed every one as a row. The listener wants to search, press Play and hear the song; finding the best copy among ten near-identical rows was work lull should do. Songs also live in albums, singles, playlists and mixes, where the exact release, track order, repeats and chapter boundaries matter, so a fix that merged recordings everywhere would break them.

## Decision

- **A group is a view over recordings, in search only.** `search::groups::group` puts rows together by artist and base title: a placed namesake by its artist id, any other artist by its loose credit and confirmed whole-credit aliases (`ids::artist_aliases`). Similar spelling never groups. A group id (`sg-…`) is stable for the artist and song (hashed from its parts, never one string, so two splits of the same words never share one) and is held by nothing but the search page: libraries, likes, history, playlists, queues and the cache keep their track ids, and every action on a row names a concrete track.
- **A version is a recording.** The same version tags with lengths within `merge::SAME_LENGTH_S` are one recording on several releases (they share a version; their own track ids stay in `releases`). A missing length is not evidence, so such a row is a version of its own. An edit, a remix or another length is a version. A live take is a group by itself, and a cover by another artist is another artist's group.
- **The hub groups what the page shows** (`POST /api/search/groups`), for Songs, the top result and Only on Soulseek alike, so the rule is one place and both providers' rows use it. A group stands at its first row, and that row is its shown track: search already lists the best match first (a query naming an edit lists the edit), so the song's own play target never changes when a late row arrives. The page's limit counts songs after grouping.
- **Playing a song looks at every copy.** The row is the ordinary song row: no versions tag, sheet or button, so every design and custom theme dresses it as any song and no screen is added. Pressing Play plays the shown track as a row's own Play does (the device's format, minimum, cap and fallback rules, the hub's source rules). As the song starts, the page asks the existing per-track lookup for the other copies folded into the row (three at a time, once per song per search), so Soulseek and YouTube sources of every copy are found and the hub holds their files for the song's own fallbacks. The player's source list for that song also lists those copies' files, each marked with the copy it came from, a peer's file once. A file the listener picks plays under the song that is playing, so the recording never changes by itself.

## Consequences

- With the switch off nothing changes: no request, no element.
- Not yet built (why the switch stays): groups arrive in the search answers (the catalog answer, the late catalog update and Soulseek's result event), so the page draws each song once from the start. Today the page draws one row per release, asks the hub for groups and folds the rows a round trip later, on every search and late answer, so rows disappear and the list below shifts; the hub's own automatic pick choosing across a row's copies as one pool (today it relies on its existing pooling of files held under other ids of the same song), and a catalog-side recording identity for lengths that differ between releases of the same recording.
