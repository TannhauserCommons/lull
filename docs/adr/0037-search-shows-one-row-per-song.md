# ADR-0037: Search shows one row per song, over recordings

- Status: accepted; behind the `song-groups` switch (ADR-0096) until the build is finished
- Date: 2026-12-08

## Context

A song such as "I Can't Go for That (No Can Do)" is on dozens of releases, credited two ways, at lengths seconds apart, and search listed every one as a row. The listener wants to search, press Play and hear the song; finding the best copy among ten near-identical rows was work lull should do. Songs also live in albums, singles, playlists and mixes, where the exact release, track order, repeats and chapter boundaries matter, so a fix that merged recordings everywhere would break them.

## Decision

- **A group is a view over recordings, in search only.** `search::groups::group` puts rows together by artist and base title: a placed namesake by its artist id, any other artist by its loose credit and confirmed whole-credit aliases (`ids::artist_aliases`). Similar spelling never groups. A group id (`sg-…`) is stable for the artist and song and is held by nothing but the search page: libraries, likes, history, playlists, queues and the cache keep their track ids, and every action on a row names a concrete track.
- **A version is a recording.** The same version tags with lengths within `merge::SAME_LENGTH_S` are one recording on several releases (they share a version; their own track ids stay in `releases`). A missing length is not evidence, so such a row is a version of its own. An edit, a remix or another length is a version. A live take is a group by itself, and a cover by another artist is another artist's group.
- **The hub groups what the page shows** (`POST /api/search/groups`), for Songs, the top result and Only on Soulseek alike, so the rule is one place and both providers' rows use it. A group stands at its first row, so late rows join a group or end the list and nothing moves. The page's limit counts songs after grouping.
- **Versions and Sources.** A row with several versions has one "N versions" control that opens a sheet (no extra rows, so the page's counts and lazy rows stay as they are). Play best copy picks, among the studio versions, the best copy search already found (no lookup), else the shown track. A version's own Play and Sources stay on its recording. The pooled Sources list asks each studio version's sources on demand, three at a time, through the existing per-track lookups (each already bounded and coalesced by the hub), lists distinct copies (a peer's file once; a YouTube upload once per section and format) with quality first and an optional version filter, and tells waiting, no match and service failure apart. A picked copy plays through the version's track, so the recording is validated as ever and never changes by itself.

## Consequences

- With the switch off nothing changes: no request, no element.
- Not yet built (why the switch stays): the plain Play of the row's own button choosing across versions (today the versions sheet's Play best copy does, the row's Play plays its shown track), a quality upgrade before audio starts across versions, and a catalog-side recording identity for lengths that differ between releases of the same recording.
