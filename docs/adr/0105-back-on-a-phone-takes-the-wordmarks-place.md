# ADR-0105: Back in the header takes the wordmark's place on a phone

- Status: accepted (the owner's call on a listener's report, 2026-11-28: build it, and update the Fuji Poster theme to show it)
- Date: 2026-11-28
- Amended (2026-12): Back now shows at every width, on more pages (below). The first decision's reasons stand for the phone.

## Context

On a phone, a page reached from another (an artist from a playlist row) had no way back on screen: the tab bar opens a section fresh, and an iPhone's installed web app has no back control at all. The router already returns a page to where it was on Back (web.md), so only the button was missing. The phone's header is full at 360 px (the wordmark, the status tray, two keys), and listener themes size and lay out that row themselves (docs/themes.md), so a new header part risks pushing their parts out or landing where a theme's grid never planned for it.

## Decision

- **A page below a section's own page has Back:** a route says so with `under` (`true`, `false` or a function of the page). The default is a `nav` and a required `:param` (album, artist, playlist, tag, an outside playlist, artists by name). Amended: Liked, History, Downloads, Following, Now Playing, Credits, `/open` and an open Settings section declare it too, and Settings' "All settings" link goes, the arrow replacing it. Section pages (Library's tabs, Search, the Settings list) don't.
- **At every width, amended:** a wider window had only the browser's back, and the Windows and Linux app, whose window has none on screen, led back only by Alt+Left or a mouse side button. The arrow is shown at every width: before the wordmark in the topnav and dock layouts, alone in the rail layout's `.header__brand`, in the wordmark's place on a phone. The rules are in the components layer without `!important` (the phone's wordmark rule keeps its own), so a design or theme's rule for `.header__back` or `.header__brand` wins and no theme file changes.
- **The arrow stands in the wordmark's place, inside `.header__brand`, beside the brand link** (a theme's `brand` slot replaces what is inside the link). The header keeps its width, and the parts after it keep their order. It is a `.btn-icon`, so each theme's header keys dress it.
- **The wordmark leaves with `display: none !important`**, as the header's other giving-way rules do: the lull design itself shows the brand link with `display: block`, and a design or theme layer beats lull's components layer.
- **`App.back()` goes back only within lull** (`history.state.lullAt > 0`); with nothing of lull's behind (lull opened on the page by a shared link) it opens the page's section in place of the entry. `history.length` also counts pages from before lull, so Back could leave the app.

## Rejected

- **Back as a header part of its own:** every theme would show it, but it adds a part to a row themes have sized, and a theme laying the header out as a grid of named areas (Fuji Poster) would place it unplanned.
- **Showing Back whenever there is history:** the theme checks and goldens open pages cold, so they would never see it, and Home would show it after any visit.
- **Back at every width (first decision, reversed):** the desktop was thought to have its own ways back. The owner's own review found that no laptop or app screen had one, so it did not.
- **A floating pill that follows the scroll, and a thumb button beside the header's Back on phones:** lull's header is already fixed while the page scrolls, a pill covers titles, and each is a surface every theme must draw in its own style.
- **A Forward arrow with Back:** nothing was asked for it, and it adds a second part to a row themes have sized.

## Consequences

- A theme that hides `.header__brand` hides Back with it; docs/themes.md says to show `.header__back` where its header has room. Fuji Poster does, in its search bar.
- `.app[data-back]` and `.header__back` are stable theme hooks.
