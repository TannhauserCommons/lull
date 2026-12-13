// The UI gates: performance budgets, key screens against their goldens, and accessibility, all on the fixture hub
// (../fixture-hub), so they need only Node, Chromium and WebKit: `mise run check:ui`. docs/context/quality.md#ui-gates.
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { defineConfig, devices } from '@playwright/test';

const here = dirname(fileURLToPath(import.meta.url));
const port = +(process.env.FIXTURE_PORT || 8790);
// Goldens are per platform: fonts and anti-aliasing differ between systems, so the committed ones are Linux's (CI)
// and a run elsewhere compares against pictures it made itself the first time (gitignored).
const capture = process.env.UI_CAPTURE === '1';
// GATES picks the projects a run takes: `perf` alone (its task lengths must not share the CPU with screenshots), `fit`
// (the chrome at every width), `mobile` (the phone gates as Android and as an iPhone: few tests, but long ones, which
// `--shard` cuts by count, so a group of their own keeps one machine from getting all of them), `rest` (every other
// project, so a new gate runs in CI and in run.sh without being listed there), or, unset, all of them.
const group = process.env.GATES;
const GROUPS = { perf: ['perf'], fit: ['fit'], mobile: ['mobile', 'mobile-webkit'] };
// a phone (iPhone 14/15 in CSS px): touch and the viewport meta read. No service worker unless a gate asks for one:
// WebKit reports its first install as an update, and the note that brings would stand over what the gates measure (M14)
const phone = { viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true, serviceWorkers: 'block' };
const inGroup = (p) =>
  !group ? true : group === 'rest' ? !Object.values(GROUPS).flat().includes(p.name) : (GROUPS[group] ?? []).includes(p.name);

export default defineConfig({
  testDir: here,
  outputDir: join(here, '..', 'test-results', 'gates'),
  snapshotPathTemplate: '{testDir}/goldens/{platform}/{arg}{ext}',
  // Linux without goldens is CI before the first capture: fail rather than pass on pictures nobody approved.
  updateSnapshots: capture ? 'all' : process.platform === 'linux' ? 'none' : 'missing',
  // results.json: which tests were flaky (failed, then passed on the retry), for scripts/playwright-flakes.mjs.
  reporter: [
    ['list'],
    ['html', { outputFolder: join(here, '..', 'report', 'gates'), open: 'never' }],
    ['json', { outputFile: join(here, '..', 'report', 'gates', 'results.json') }],
  ],
  workers: process.env.CI ? 2 : 3,
  // In CI a failing test runs once more on the same code; failing then passing makes it flaky, which doesn't hold the
  // landing and is reported to its owner (ADR-0095). Failing twice fails.
  retries: process.env.CI ? 1 : 0,
  timeout: 90_000,
  expect: {
    toHaveScreenshot: { animations: 'disabled', caret: 'hide', maxDiffPixelRatio: 0.002 },
  },
  webServer: {
    command: `node ${JSON.stringify(join(here, '..', 'fixture-hub', 'server.mjs'))} ${port}`,
    url: `http://127.0.0.1:${port}/health`,
    reuseExistingServer: !process.env.CI,
  },
  use: {
    baseURL: `http://127.0.0.1:${port}`,
    browserName: 'chromium',
    deviceScaleFactor: 1,
    locale: 'en-GB',
    timezoneId: 'UTC',
    launchOptions: { args: ['--autoplay-policy=no-user-gesture-required'] },
  },
  projects: [
    // run alone (run.sh): a gate that reads task lengths must not share the CPU with screenshots
    // no service worker under the perf traces: its install and caching would land in the startup numbers
    // fullyParallel so CI can split its tests across machines (--shard); each machine still runs them one at a time.
    { name: 'perf', testMatch: 'perf.spec.mjs', fullyParallel: true, use: { viewport: { width: 1440, height: 900 }, serviceWorkers: 'block' } },
    { name: 'screens', testMatch: 'screens.spec.mjs', fullyParallel: true },
    { name: 'a11y', testMatch: 'a11y.spec.mjs', fullyParallel: true, use: { viewport: { width: 1440, height: 900 } } },
    { name: 'context-menu', testMatch: 'context-menu.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    { name: 'covers', testMatch: 'covers.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    { name: 'fit', testMatch: 'fit.spec.mjs', fullyParallel: true },
    // what loading Classic mode on first use must keep (a browser) and not change (the desktop app)
    { name: 'on-use', testMatch: 'on-use.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    { name: 'open', testMatch: 'open.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    // one tab of a browser acts as its device (Web Locks)
    { name: 'connect-tabs', testMatch: 'connect-tabs.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    { name: 'now', testMatch: 'now.spec.mjs', fullyParallel: true },
    // the source details of a stream no peer has answered for say Soulseek, not the library, and draw no empty chip
    { name: 'source-details', testMatch: 'source-details.spec.mjs', fullyParallel: true, use: { viewport: { width: 1440, height: 900 } } },
    // a switch to a better copy shows on every surface at once, and the next song's offer survives a gapless hand-over
    { name: 'better-copy', testMatch: 'better-copy.spec.mjs', fullyParallel: true, use: { viewport: { width: 1440, height: 900 } } },
    // a restored queue entry streams with its saved pick under a new play id
    { name: 'restored-pick', testMatch: 'restored-pick.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    // a kept seek is over once the song has played up to it
    { name: 'kept-seek', testMatch: 'kept-seek.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    // seeking holds through the better-copy race, the losers' cancels and the switch (ADR-0018, S3-S9)
    { name: 'race-seek', testMatch: 'race-seek.spec.mjs', fullyParallel: true, use: { viewport: { width: 1440, height: 900 } } },
    // the mini player's position moves while the song plays, with the main window hidden
    { name: 'mini-seek', testMatch: 'mini-seek.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    { name: 'player-surfaces', testMatch: 'player-surfaces.spec.mjs', fullyParallel: true, use: { viewport: { width: 1440, height: 900 } } },
    // what the painter and the mini player windows draw of the player view: status words, a theme's own parts, the link
    { name: 'player-paint', testMatch: 'player-paint.spec.mjs', fullyParallel: true, use: { viewport: { width: 1440, height: 900 } } },
    // a tooltip never shows away from its control: a sheet's Close takes focus while the sheet still slides up
    { name: 'sheet-tip', testMatch: 'sheet-tip.spec.mjs', fullyParallel: true },
    // loading, empty and failed screens: each state keeps its panel's name, says things once, and keeps its way out in reach
    { name: 'states', testMatch: 'states.spec.mjs', fullyParallel: true },
    { name: 'stats-clock', testMatch: 'stats-clock.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    // Settings, the Library's tabs and the phone's tab bar show where you are
    { name: 'where-you-are', testMatch: 'where-you-are.spec.mjs', fullyParallel: true },
    // Esc on search goes back to the page before it, where it was
    { name: 'search-esc', testMatch: 'search-esc.spec.mjs', fullyParallel: true, use: { viewport: { width: 1440, height: 900 } } },
    // source presets (ADR-0017): made, edited, chosen per device and deleted in Settings › Sources; a phone uses Phone
    { name: 'source-presets', testMatch: 'source-presets.spec.mjs' },
    // Settings › Sources signs a hub's own slskd in to Soulseek from nothing, both keys in one request
    { name: 'settings-soulseek', testMatch: 'settings-soulseek.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    // a part still coming never hangs on one push: a missed one is read again, a failed one says so
    { name: 'pending', testMatch: 'pending.spec.mjs', fullyParallel: true, use: { viewport: { width: 1440, height: 900 } } },
    // "Save songs you like": a single like saves on the hub, a batch asks first, turning it on asks about earlier likes
    { name: 'like-saves', testMatch: 'like-saves.spec.mjs', fullyParallel: true, use: { viewport: { width: 1440, height: 900 } } },
    // a song moved to the catalog's album shows its cover in the queue panel and the player bar, not only on the page
    { name: 'queue-moved', testMatch: 'queue-moved.spec.mjs', fullyParallel: true, use: { viewport: { width: 1440, height: 900 } } },
    // search's song rows, Soulseek's too, take their album's cover when the hub learns it, without a new search
    { name: 'search-covers', testMatch: 'search-covers.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    // the queue's rows: a double-click jumps like Enter, Shift+Enter plays next, focus survives a removal, Escape ends a drag only
    { name: 'queue-keys', testMatch: 'queue-keys.spec.mjs', fullyParallel: true },
    // the queue's radio switch stays after radio is switched off, and starts a radio on a queue that never had one
    { name: 'queue-radio', testMatch: 'queue-radio.spec.mjs', fullyParallel: true },
    // an album or playlist queued or played from a tile has its songs read first, so they load and play
    { name: 'queue-unknown', testMatch: 'queue-unknown.spec.mjs', fullyParallel: true, use: { viewport: { width: 1440, height: 900 } } },
    // after the queue ends, adding, Play and Previous act on the queue as it now is
    { name: 'queue-after-end', testMatch: 'queue-after-end.spec.mjs', fullyParallel: true, use: { viewport: { width: 1440, height: 900 } } },
    // the same song twice in the queue or a list is two entries: source pick, double-click and the playing mark tell them apart
    { name: 'queue-duplicates', testMatch: 'queue-duplicates.spec.mjs', fullyParallel: true, use: { viewport: { width: 1440, height: 900 } } },
    // Undo of Remove and Clear works on the entries they touched, and does nothing once the queue they belonged to is gone
    { name: 'queue-undo', testMatch: 'queue-undo.spec.mjs', fullyParallel: true, use: { viewport: { width: 1440, height: 900 } } },
    // Back replays a song or goes to the one before with one song sounding, without gapless, with it and with a crossfade
    { name: 'back-one-song', testMatch: 'back-one-song.spec.mjs', fullyParallel: true, use: { viewport: { width: 1440, height: 900 } } },
    // two quick Next presses while a radio queue tops up are one press
    { name: 'queue-radio-double-next', testMatch: 'queue-radio-double-next.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    // Home's parts the hub fills: the first-run screen and its artists, a followed tag's "you might like"
    { name: 'home', testMatch: 'home.spec.mjs', fullyParallel: true, use: { viewport: { width: 1440, height: 900 } } },
    // long lists: every row works, drawn or not (a fixture hub of its own: it likes, downloads and reorders)
    { name: 'lists', testMatch: 'lists.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    { name: 'list-columns', testMatch: 'list-columns.spec.mjs', fullyParallel: true, use: { viewport: { width: 1440, height: 900 } } },
    // loops at their own rate and held when asked, in Chromium and in WebKit (Linux's WebKitGTK app, Safari)
    { name: 'loops', testMatch: 'loops.spec.mjs', fullyParallel: true, use: { viewport: { width: 1440, height: 900 } } },
    // the desktop app's own pages in the listener's theme, handed over by main (no hub beside them)
    { name: 'app-pages', testMatch: 'app-pages.spec.mjs', use: { viewport: { width: 1000, height: 700 } } },
    { name: 'mini-metadata', testMatch: 'mini-metadata.spec.mjs', use: { viewport: { width: 1000, height: 700 } } },
    { name: 'metadata-views', testMatch: 'metadata-views.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    { name: 'catalog-metadata', testMatch: 'catalog-metadata.spec.mjs' },
    { name: 'import-metadata', testMatch: 'import-metadata.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    // ADR-0035's name page and the listener's word, with the namesakes switch on (its own fixture hub).
    { name: 'namesakes', testMatch: 'namesakes.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    // ADR-0037's song groups, with the song-groups switch on (its own fixture hub).
    { name: 'song-groups', testMatch: 'song-groups.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    // Theme Studio and import: a loop with no rate named, its rate added, the loop paced
    { name: 'theme-loops', testMatch: 'theme-loops.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    // a theme's card shows a picture lull drew of it (ADR-0080), in Chromium and in WebKit (the Linux app's engine)
    { name: 'theme-pictures', testMatch: 'theme-pictures.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    { name: 'theme-pictures-webkit', testMatch: 'theme-pictures.spec.mjs', use: { browserName: 'webkit', viewport: { width: 1440, height: 900 }, launchOptions: {} } },
    // Theme Studio won't save or export a name, author or description longer than the hub takes
    { name: 'theme-text', testMatch: 'theme-text.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    { name: 'studio-layout', testMatch: 'studio-layout.spec.mjs' },
    { name: 'theme-keyboard', testMatch: 'theme-keyboard.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    // a listener's theme shows its slots however it reached the hub, and a device's stale copy of its manifest catches up
    { name: 'theme-slots', testMatch: 'theme-slots.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    // a theme styling hooks lull moved, removed or keeps internal is told so, at import and in Theme Studio
    { name: 'theme-hooks', testMatch: 'theme-hooks.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    // a theme written for api 1 still styles every stable hook it names, on the screens that draw them, over every design
    { name: 'theme-api', testMatch: 'theme-api.spec.mjs' },
    // the live model a theme names values of (ADR-0101): published where named, at its pace, and nothing for the built-ins
    { name: 'live', testMatch: 'live.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    // layout switches (ADR-0101): the built-ins lay out as a person sees them now, and a theme that sets a switch gets it
    { name: 'layout-switches', testMatch: 'layout-switches.spec.mjs', fullyParallel: true },
    // a theme's markup at every region's and screen's edge, and lull's parts in it, kept and current (ADR-0101)
    { name: 'slots', testMatch: 'slots.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    // the UI sounds: once per start, never over music or on a reload, the buffering loop gone as the song sounds
    { name: 'sounds', testMatch: 'sounds.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    // a phone's lock screen: the song keeps sounding with the page out of sight or its Web Audio stopped, and the
    // controls skip songs. Chromium only: Playwright's WebKit has no Web Audio or Media Session on Windows, so iOS's side
    // is played by the gate
    { name: 'phone-background', testMatch: 'phone-background.spec.mjs', use: { viewport: { width: 390, height: 844 } } },
    // a closed service notice stays closed through a reload until its cause ends; a cache at its size has none
    { name: 'update-prompt', testMatch: 'update-prompt.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    { name: 'notices', testMatch: 'notices.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    // the phone's player bar, in every design at 360 and 390 px: the cover inset as the last key is, previous, play and next as keys,
    // the progress line seeked by touch
    { name: 'phone-bar', testMatch: 'phone-bar.spec.mjs', fullyParallel: true, use: { viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true } },
    // confirmations collapse into one note, and Quiet keeps them off the screen but not from a screen reader (ADR-0040)
    { name: 'toasts', testMatch: 'toasts.spec.mjs', use: { viewport: { width: 1440, height: 900 } } },
    { name: 'loops-webkit', testMatch: 'loops.spec.mjs', fullyParallel: true, use: { browserName: 'webkit', viewport: { width: 1440, height: 900 }, launchOptions: {} } },
    // masks draw as they should: none on an inline box in any design (computed style), and Petal's title heart in WebKit
    { name: 'masks', testMatch: 'masks.spec.mjs', fullyParallel: true, use: { viewport: { width: 1440, height: 900 } } },
    { name: 'masks-webkit', testMatch: 'masks.spec.mjs', grep: /title heart/, use: { browserName: 'webkit', viewport: { width: 1440, height: 900 }, launchOptions: {} } },
    // lull on a phone, installed or in its browser: fit, notch, touch, install and lock screen, as Android (Chromium)
    // and as an iPhone (WebKit). A test marked fixme names a known problem by its mobile audit id
    { name: 'mobile', testMatch: /[\\/]mobile-[^\\/]*\.spec\.mjs$/, fullyParallel: true, use: { ...phone, userAgent: devices['Pixel 7'].userAgent } },
    { name: 'mobile-webkit', testMatch: /[\\/]mobile-[^\\/]*\.spec\.mjs$/, fullyParallel: true, use: { ...phone, browserName: 'webkit', userAgent: devices['iPhone 14'].userAgent, launchOptions: {} } },
  ].filter(inGroup),
});

