# ADR-0105: Back on a phone takes the wordmark's place

- Status: accepted (the owner's call on a listener's report, 2026-11-28: build it, and update the Fuji Poster theme to show it)
- Date: 2026-11-28

## Context

On a phone, a page reached from another (an artist from a playlist row) had no way back on screen: the tab bar opens a section fresh, and an iPhone's installed web app has no back control at all. The router already returns a page to where it was on Back (web.md), so only the button was missing. The phone's header is full at 360 px (the wordmark, the status tray, two keys), and listener themes size and lay out that row themselves (docs/themes.md), so a new header part risks pushing their parts out or landing where a theme's grid never planned for it.

## Decision

- **A page that is one thing in a section has Back:** a route with a `nav` and a required `:param` (album, artist, playlist, tag, an outside playlist, artists by name). Section pages, the More sheet's pages and Settings' sections (which have "All settings") don't.
- **On a phone only** (under 640 px, the tab bar's width): a wider window has the rail or the top navigation, and a browser's own back.
- **The arrow stands in the wordmark's place, inside `.header__brand`, beside the brand link** (a theme's `brand` slot replaces what is inside the link). The header keeps its width, and the parts after it keep their order. It is a `.btn-icon`, so each theme's header keys dress it.
- **The wordmark leaves with `display: none !important`**, as the header's other giving-way rules do: the lull design itself shows the brand link with `display: block`, and a design or theme layer beats lull's components layer.
- **`App.back()` goes back only within lull** (`history.state.lullAt > 0`); with nothing of lull's behind (lull opened on the page by a shared link) it opens the page's section in place of the entry. `history.length` also counts pages from before lull, so Back could leave the app.

## Rejected

- **Back as a header part of its own:** every theme would show it, but it adds a part to a row themes have sized, and a theme laying the header out as a grid of named areas (Fuji Poster) would place it unplanned.
- **Showing Back whenever there is history:** the theme checks and goldens open pages cold, so they would never see it, and Home would show it after any visit.
- **Back at every width:** the desktop already has its own ways back; the request and the missing control are the phone's.

## Consequences

- A theme that hides `.header__brand` hides Back with it; docs/themes.md says to show `.header__back` where its header has room. Fuji Poster does, in its search bar.
- `.app[data-back]` and `.header__back` are stable theme hooks.
