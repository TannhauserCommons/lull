// Now Playing says the same in every design, so pages from different designs can be mixed: with a song playing and
// its lyrics asked for in the side panel, Now Playing (at a phone, a laptop, a short and a wide window) and the Now
// column show its title, artist, album, quality and where it plays from, and its lyrics in one place only: the page
// when it is Now Playing, else the Now column, else the panel (docs/context/web.md, Layout, "One place shows the lyrics").
// docs/context/quality.md#ui-gates.

import { expect, test } from '@playwright/test';
import { chromeNow } from '../checks.mjs';
import { designs, ids, openScreen, pageTimers, spareSong } from './lib.mjs';

test('approved metadata navigation resolves identities and playback origins without guessing', async ({ page }) => {
  await openScreen(page, `/album/${ids.album}`, { clock: false });
  const destinations = await page.evaluate(({ artist, album, playlist }) => [
    App.destination({ kind: 'artist', id: artist }),
    App.destination({ kind: 'album', id: album }),
    App.destination({ kind: 'album', id: '' }),
    App.destination({ kind: 'playing-from', place: { kind: 'playlist', id: playlist, name: 'Playlist' } }),
    App.destination({ kind: 'playing-from', place: { kind: 'queue', id: '', name: 'Queue' } }),
    App.destination({ kind: 'playing-from', place: { kind: 'radio', id: '', name: 'Radio' } }),
    App.destination({ kind: 'playing-from', place: { kind: 'album', id: '', name: 'Album' } }),
  ], ids);
  expect(destinations).toEqual([
    { type: 'link', path: `/artist/${ids.artist}` },
    { type: 'link', path: `/album/${ids.album}` },
    null,
    { type: 'link', path: `/playlist/${ids.playlist}`, action: 'go-playing' },
    { type: 'action', action: 'go-playing' },
    { type: 'action', action: 'go-playing' },
    null,
  ]);
});

test('approved metadata navigation makes shared row links keyboard reachable without starting playback', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await openScreen(page, `/playlist/${ids.playlist}`, { clock: false });
  const row = page.locator('#view .trow[data-track-id]').first();
  await expect(row.locator('.trow__artist a')).toBeVisible();
  const artist = row.locator('.trow__artist a');
  const album = row.locator('.trow__album a');
  await expect(album).toBeVisible();
  const artistPath = await artist.getAttribute('href');
  await row.focus();
  await page.keyboard.press('Tab');
  await expect(artist).toBeFocused();
  await page.keyboard.press('Tab');
  await expect(album).toBeFocused();
  await page.keyboard.press('Shift+Tab');
  await page.keyboard.press('Enter');
  await expect(page).toHaveURL(new RegExp(artistPath.replace(/[.*+?^${}()|[\]\\]/g, '\\$&') + '$'));
  expect(await page.evaluate(() => App.player.currentId())).toBeFalsy();
});

test('approved metadata navigation opens Starlight hero artist and album without changing the playing song', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await openScreen(page, `/album/${ids.album}`, { design: 'starlight', clock: false });
  await page.locator('.tlist .trow .trow__title').first().click();
  await page.waitForFunction(() => App.player.current() && App.player.state.playing);
  const playing = await page.evaluate(() => App.player.currentId());
  await page.evaluate(() => { location.hash = '#/now'; });
  const hero = page.locator('#view .sl-hero.now-dev');
  const artist = hero.locator('.device__artist a');
  const album = hero.locator('[data-now="album"] a');
  await expect(artist).toBeVisible();
  await expect(album).toBeVisible();
  await artist.click();
  await expect(page).toHaveURL(new RegExp(`#/artist/${ids.artist}$`));
  expect(await page.evaluate(() => App.player.currentId())).toBe(playing);
  await page.goBack();
  await expect(album).toBeVisible();
  await album.click();
  await expect(page).toHaveURL(new RegExp(`#/album/${ids.album}$`));
  expect(await page.evaluate(() => App.player.currentId())).toBe(playing);
});

test('approved metadata navigation opens exact destinations from the cover viewer', async ({ page }) => {
  await openScreen(page, `/album/${ids.album}`, { clock: false });
  await page.locator('.tlist .trow .trow__title').first().click();
  await page.waitForFunction(() => App.player.current() && App.player.state.playing);
  const playing = await page.evaluate(() => App.player.currentId());
  await page.evaluate((id) => App.viewCover({ kind: 'track', id }), playing);
  const view = page.locator('.cover-view');
  await expect(view.locator('.cover-view__title')).toHaveAttribute('href', `#/album/${ids.album}`);
  const artist = view.locator('.cover-view__by a').first();
  await expect(artist).toHaveAttribute('href', `#/artist/${ids.artist}`);
  await artist.click();
  await expect(page).toHaveURL(new RegExp(`#/artist/${ids.artist}$`));
  await expect(view).toHaveCount(0);
  expect(await page.evaluate(() => App.player.currentId())).toBe(playing);
});

test('approved metadata navigation opens the playing copy details without changing playback', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await openScreen(page, `/album/${ids.album}`, { design: 'starlight', clock: false });
  await page.locator('.tlist .trow .trow__title').first().click();
  await page.waitForFunction(() => App.player.current() && App.player.state.playing);
  const playing = await page.evaluate(() => App.player.currentId());
  await page.evaluate(() => { location.hash = '#/now'; });
  const source = page.locator('#view .sl-hero .device__facts button[data-act="source-details"]');
  await expect(source).toBeVisible();
  await source.click();
  await expect(page.getByRole('dialog', { name: 'source details' })).toBeVisible();
  expect(await page.evaluate(() => App.player.currentId())).toBe(playing);
});

test('approved metadata navigation keeps album and artist destinations in a playlist row menu', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await openScreen(page, `/playlist/${ids.playlist}`, { clock: false });
  const row = page.locator('#view .trow[data-track-id]').first();
  const id = await row.getAttribute('data-track-id');
  const track = await page.evaluate((id) => App.data.track(id), id);
  await row.locator('.trow__more button').click();
  await page.getByRole('menuitem', { name: 'Go to album' }).click();
  await expect(page).toHaveURL(new RegExp(`#/album/${encodeURIComponent(track.albumId)}$`));
  await page.goBack();
  await row.locator('.trow__more button').click();
  await page.getByRole('menuitem', { name: 'Go to artist' }).click();
  await expect(page).toHaveURL(new RegExp(`#/artist/${encodeURIComponent(track.artistId)}$`));
  expect(await page.evaluate(() => App.player.currentId())).toBeFalsy();
});

test('approved metadata navigation opens an Activity song artist without starting playback', async ({ page }) => {
  await openScreen(page, '/home', { clock: false });
  const id = await spareSong(page);
  const track = await page.evaluate((id) => App.data.track(id), id);
  await page.evaluate((id) => App.saves.start([id], { mode: 'separate' }), id);
  await page.locator('header [data-act="open-activity"]').click();
  const row = page.locator('.now-act__row').filter({ hasText: track.title });
  const artist = row.locator('.now-act__title a').first();
  await expect(artist).toHaveAttribute('href', `#/artist/${encodeURIComponent(track.artistId)}`);
  const album = row.locator('.now-act__title a').nth(1);
  await expect(album).toHaveAttribute('href', `#/album/${encodeURIComponent(track.albumId)}`);
  const bounds = await album.evaluate((el) => {
    const link = el.getBoundingClientRect(), line = el.parentElement.getBoundingClientRect();
    return { linkRight: link.right, lineRight: line.right, linkBottom: link.bottom, lineBottom: line.bottom };
  });
  expect(bounds.linkRight).toBeLessThanOrEqual(bounds.lineRight);
  expect(bounds.linkBottom).toBeLessThanOrEqual(bounds.lineBottom);
  await artist.click();
  await expect(page).toHaveURL(new RegExp(`#/artist/${encodeURIComponent(track.artistId)}$`));
  expect(await page.evaluate(() => App.player.currentId())).toBeFalsy();
});

test('approved metadata navigation preserves modified clicks on the playing origin', async ({ page, context }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await openScreen(page, `/album/${ids.album}`, { clock: false });
  await page.locator('.tlist .trow .trow__title').first().click();
  await page.waitForFunction(() => App.player.current() && App.player.state.playing);
  const playing = await page.evaluate(() => App.player.currentId());
  const opened = context.waitForEvent('page', { timeout: 5000 });
  await page.locator('#mini-sub .mini__from a').click({ modifiers: ['Control'] });
  const newPage = await opened;
  await newPage.waitForLoadState();
  expect(newPage.url()).toMatch(new RegExp(`#/album/${ids.album}$`));
  expect(await page.evaluate(() => App.player.currentId())).toBe(playing);
  await newPage.close();
});

test('approved metadata navigation separates the phone player artist and origin from Now Playing', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await openScreen(page, `/album/${ids.album}`, { clock: false });
  await page.locator('.tlist .trow .trow__title').first().click();
  await page.waitForFunction(() => App.player.current() && App.player.state.playing);
  const playing = await page.evaluate(() => App.player.currentId());
  await expect(page.locator('#mini-title')).toHaveAttribute('href', '#/now');
  const artist = page.locator('#mini-sub .mini__artist a');
  await expect(artist).toHaveAttribute('href', `#/artist/${ids.artist}`);
  await expect(page.locator('#mini-sub .mini__from a')).toHaveAttribute('href', `#/album/${ids.album}`);
  await artist.click();
  await expect(page).toHaveURL(new RegExp(`#/artist/${ids.artist}$`));
  expect(await page.evaluate(() => App.player.currentId())).toBe(playing);
});

const sizes = {
  wide: { viewport: { width: 1920, height: 1080 } },
  laptop: { viewport: { width: 1366, height: 768 } },
  short: { viewport: { width: 1440, height: 700 } },
  phone: { viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true },
};

/* what the surface shows, read in the page: each fact is visible text somewhere inside it */
function facts(where) {
  const shown = (el) => el.getClientRects().length > 0 && getComputedStyle(el).visibility !== 'hidden' && !el.closest('[hidden], .vh');
  const root = document.querySelector(where);
  const t = App.player.current();
  const says = (text) => [...root.querySelectorAll('*')].some((e) => shown(e) && [...e.childNodes].some((n) => n.nodeType === 3 && n.textContent.includes(text)));
  return {
    title: says(t.title), artist: says(t.artist), album: says(t.album),
    quality: [...root.querySelectorAll('.q-chip')].some(shown),
    'playing from': [...root.querySelectorAll('[class*="__from"]')].some((e) => shown(e) && /playing from/i.test(e.textContent)),
    lyrics: [...document.querySelectorAll('.now-ly')].filter(shown).map((e) => /now-ly--(\w+)/.exec(e.className)[1]),
  };
}

async function playWithLyricsAsked(page, phone) {
  if (phone) await page.click('.tlist .trow:nth-child(1) .trow__title');
  else await page.dblclick('.tlist .trow:nth-child(1) .trow__dur');
  await page.waitForFunction(() => App.player.current() && App.player.state.playing);
  await page.evaluate(() => { App.player.pause(); if (window.innerWidth >= 1360) App.openPanel('lyrics'); });
}

for (const [size, use] of Object.entries(sizes)) {
  test.describe(size, () => {
    test.use(use);
    for (const design of designs) {
      test(`now playing / ${design}`, async ({ page }) => {
        await openScreen(page, `/album/${ids.album}`, { design, clock: false });
        await playWithLyricsAsked(page, size === 'phone');
        await page.evaluate(() => { location.hash = '#/now'; });
        await page.waitForFunction(() => document.querySelector('.now-ly--page .now-ly__line, .now-ly--page [data-state="none"]'));
        const f = await page.evaluate(facts, '.main');
        const missing = Object.entries(f).filter(([, v]) => v === false).map(([k]) => k);
        expect(missing, 'facts Now Playing leaves out').toEqual([]);
        expect(f.lyrics, 'where the lyrics show').toEqual(size === 'phone' ? [] : ['page']);
      });
    }
  });
}

/* what doesn't work on Now Playing, judged by what it does and never by its shape (ADR-0083; checks.mjs chromeNow): a
   control nothing can click, text something else covers, text on other text, text cut without an ellipsis; and a
   clamped line drawn past its clamp. Its panels may stand over each other, and its title over its art, as a design
   draws them; what it scrolls out of sight is not off the screen. Judged once the page has arrived: a phone slides a
   page in, and mid-way it is still below the screen (every animation that ends has ended; loops never do) */
async function overlaps(page) {
  await page.evaluate(() => Promise.race([
    Promise.all(document.getAnimations().filter((a) => Number.isFinite(a.effect?.getComputedTiming().endTime)).map((a) => a.finished.catch(() => {}))),
    new Promise((r) => setTimeout(r, 3000)),
  ]));
  const found = await page.evaluate(chromeNow, [['now', '#view', { scrolls: true }]]);
  return [...found, ...await page.evaluate(() => [...document.querySelectorAll('#view *')].filter((e) => {
    const s = getComputedStyle(e);
    return s.webkitLineClamp !== 'none' && s.overflowY === 'visible' && e.getClientRects().length && s.visibility !== 'hidden' && e.scrollHeight > e.clientHeight + 2;
  }).map((e) => '.' + [...e.classList].join('.') + ' draws past its clamp'))];
}
const LONG_TITLE = "Part III-Sampson & Shane-Fisher's Legend-The Big Idea";

for (const [size, use] of Object.entries(sizes)) {
  test.describe(size, () => {
    test.use(use);
    for (const design of designs) {
      test(`a long title overlaps nothing / ${design}`, async ({ page }) => {
        await openScreen(page, `/album/${ids.album}`, { design, clock: false });
        await playWithLyricsAsked(page, size === 'phone');
        await page.evaluate((t) => { App.player.current().title = t; location.hash = '#/now'; }, LONG_TITLE);
        await page.waitForFunction(() => document.querySelector('.now-ly--page .now-ly__line, .now-ly--page [data-state="none"], .now-head__title'));
        await page.evaluate(() => document.fonts.ready);
        expect(await overlaps(page), 'overlaps with the source details shut').toEqual([]);
        const open = page.locator('#view .now-srccard .now-src__toggle:visible');
        if (await open.count()) {
          await open.first().click();
          await page.waitForFunction(() => document.querySelector('#view .now-src__details:not([hidden])'));
          expect(await overlaps(page), 'overlaps with the source details open').toEqual([]);
        }
      });
    }
  });
}

test.describe('now column', () => {
  test.use(sizes.wide);
  for (const design of designs) {
    test(`now column / ${design}`, async ({ page }) => {
      await openScreen(page, `/album/${ids.album}`, { design, clock: false });
      await playWithLyricsAsked(page, false);
      await page.evaluate(() => App.layout.set({ nowColumn: 'open' }));
      await page.waitForFunction(() => document.querySelector('.now-ly--col .now-ly__line'));
      const f = await page.evaluate(facts, '.nowcol');
      // the quality is in its source card, which the fixture's songs leave loading while paused; Now Playing has it
      const missing = Object.entries(f).filter(([k, v]) => v === false && k !== 'quality').map(([k]) => k);
      expect(missing, 'facts the Now column leaves out').toEqual([]);
      expect(f.lyrics, 'where the lyrics show').toEqual(['col']);
    });
  }
});

// Why a song stopped is its job's, the hub's one record (docs/context/streaming.md, A song's outcome): the bar shows the
// hub's reason, a copy this browser can't decode as the hub recorded it, and only an unreachable hub in the player's words.
const fixtureClient = () => `${test.info().testId}:${test.info().repeatEachIndex}`;
const playAlbum = async (page, album) => {
  // its own client on the fixture hub: a test playing the same song at the same time doesn't reopen this one's
  await page.context().setExtraHTTPHeaders({ 'x-fixture-client': fixtureClient() });
  await openScreen(page, `/album/${album}`, { clock: false });
  // its first song alone: every song of the failing album fails, so a whole album skips on through them, and between two
  // the player shows "Finding a source" (whole, with no tip to show); one song stays stopped with its reason
  await page.evaluate(() => App.player.playList([...document.querySelectorAll('#view .trow[data-track-id]')].map((r) => r.getAttribute('data-track-id')).slice(0, 1), 0));
  await page.waitForFunction(() => document.querySelector('#pbar').dataset.status === 'failed', null, { timeout: 15_000 });
  return page.evaluate(() => document.querySelector('#pbar').dataset.statusText);
};

test('a song the hub failed shows the hub\'s own reason, YouTube\'s part included', async ({ page }) => {
  const { failingAlbum } = await import('../fixture-hub/library.mjs');
  const text = await playAlbum(page, failingAlbum);
  expect(text).toBe('No peer shares this song right now, and no YouTube upload matches this song');
});

// The job's opening event comes on the event stream, its outcome on the play's own request: the event can arrive last.
test('a song that stopped stays stopped when its job\'s opening event comes late', async ({ page, request }) => {
  const { failingAlbum } = await import('../fixture-hub/library.mjs');
  await playAlbum(page, failingAlbum);
  const id = await page.evaluate(() => {
    const bar = document.querySelector('#pbar'); window.seenStatus = [];
    new MutationObserver(() => window.seenStatus.push(bar.dataset.status)).observe(bar, { attributes: true, attributeFilter: ['data-status'] });
    return App.player.current().id;
  });
  const emit = (data) => request.post('/__fixture/emit', { headers: { 'x-fixture-client': fixtureClient() },
    data: { topic: 'stream', data: { trackId: id, jobId: 'fixture-fail-' + id, attempt: 0, ...data } } });
  await emit({ status: 'finding', peersFound: 0, received: 0, size: 0 });
  await emit({ status: 'failed', error: 'the same job, failed again' });   // one stream, in order: the late event came first
  await expect.poll(() => page.evaluate(() => document.querySelector('#pbar').dataset.statusText)).toBe('The same job, failed again');
  expect(await page.evaluate(() => window.seenStatus)).not.toContain('finding');
});

// A design's hero (the nowHero slot) reads the song and the player as it is drawn: Starlight's facts row is hidden while
// its data-track is empty, and its failure line says the reason. Drawn again as they change, with Now Playing open: a
// song started there shows its facts, the next song's are its own, and a failure's reason is that song's, not gone stale
test.describe('Starlight\'s hero, with Now Playing open', () => {
  test.use(sizes.laptop);
  test('follows the song and its failure', async ({ page }) => {
    const { albums, failingAlbum } = await import('../fixture-hub/library.mjs');
    await page.context().setExtraHTTPHeaders({ 'x-fixture-client': fixtureClient() });
    await openScreen(page, `/album/${ids.album}`, { design: 'starlight', clock: false });   // its songs known to the page
    await openScreen(page, `/album/${failingAlbum}`, { design: 'starlight', clock: false });
    await page.evaluate(() => App.go('/now'));
    const hero = () => page.evaluate(() => ({ track: document.querySelector('#view .sl-hero__facts').dataset.track,
      error: document.querySelector('#view .sl-hero__err').textContent, playing: App.player.current()?.id ?? '' }));
    await expect.poll(hero).toEqual({ track: '', error: 'Couldn\'t play this song', playing: '' });
    const play = (list) => page.evaluate((list) => App.player.playList(list, 0), list);
    await play(albums[ids.album].trackIds);
    await page.waitForFunction(() => App.player.state.playing);
    const first = await hero();
    expect(first.track, 'a song started on Now Playing: its facts').toBe(first.playing);
    await page.evaluate(() => App.player.next());
    await page.waitForFunction((was) => App.player.current().id !== was, first.playing);
    const next = await hero();
    expect(next.track, 'the next song\'s facts').toBe(next.playing);
    await play(albums[failingAlbum].trackIds.slice(0, 1));
    await page.waitForFunction(() => document.querySelector('#pbar').dataset.status === 'failed', null, { timeout: 15_000 });
    const reason = await page.evaluate(() => document.querySelector('#pbar').dataset.statusText);
    expect((await hero()).error, 'the failure line says why').toBe(reason);
    await play(albums[ids.album].trackIds);
    await page.waitForFunction(() => App.player.state.playing);
    expect((await hero()).error, 'a song that plays leaves no reason behind').toBe('Couldn\'t play this song');
  });
});

test('a copy this browser can\'t decode shows what the hub recorded for its job', async ({ page }) => {
  const { brokenAlbum } = await import('../fixture-hub/library.mjs');
  const text = await playAlbum(page, brokenAlbum);
  expect(text).toBe('This copy can\'t be played in this player (WAV 8 kHz)');
});

test('with the hub out of reach, the bar says only that', async ({ page }) => {
  const { failingAlbum } = await import('../fixture-hub/library.mjs');
  await page.route('**/api/stream/*/output-error', (route) => route.abort('internetdisconnected'));
  const text = await playAlbum(page, failingAlbum);
  expect(text).toBe('Can\'t reach the lull server. Check your connection.');
});

// The reason is cut off where the bar is narrow (the state tab on a laptop, the mini player on a phone): its tooltip has it
// whole, on hover, on keyboard focus and on a tap, in a design that hides tooltips on phones too.
const tipText = (page) => page.evaluate(() => { const t = document.getElementById('tooltip');
  return t && t.classList.contains('is-on') && t.getBoundingClientRect().width > 0 ? t.textContent : null; });

test.describe('the reason a song stopped, cut off in the bar', () => {
  test.use(sizes.laptop);
  test('is whole in its tooltip on hover and on keyboard focus', async ({ page }) => {
    const { failingAlbum } = await import('../fixture-hub/library.mjs');
    const text = await playAlbum(page, failingAlbum);
    const line = page.locator('#pbar-state .pbar__state-line');
    expect(await line.evaluate((el) => el.scrollWidth > el.clientWidth), 'the fixture\'s reason is cut off in the tab').toBe(true);
    await line.hover(); await expect.poll(() => tipText(page)).toBe(text);
    await page.mouse.move(5, 5); await page.mouse.down(); await page.mouse.up();
    await page.keyboard.press('Shift'); await line.focus(); await expect.poll(() => tipText(page)).toBe(text);
  });
});

test.describe('the reason a song stopped, cut off in the mini player', () => {
  test.use(sizes.phone);
  test('is whole on a tap, and the title still opens Now Playing', async ({ page }) => {
    const { failingAlbum } = await import('../fixture-hub/library.mjs');
    const text = await playAlbum(page, failingAlbum);
    await page.tap('#mini-sub'); await expect.poll(() => tipText(page)).toBe(text);
    // a tap's compatibility mouseover comes between its pointerdown and its click, or doesn't, as the page's timing has it;
    // when it does, its hover timer must not show the tip again unasked (hidden on a phone) a moment later. And after the
    // tap the pointer rests where the finger was, so the browser sends mouseovers as the page changes under it (seen in
    // CI: one to the app's background as the tip appears); they must not close the tip the tap asked for. Send both
    await page.evaluate(() => { const el = document.getElementById('mini-sub');
      for (const e of [new PointerEvent('pointerdown', { bubbles: true, pointerType: 'touch' }), new MouseEvent('mouseover', { bubbles: true }), new MouseEvent('click', { bubbles: true, cancelable: true })]) el.dispatchEvent(e);
      document.getElementById('app').dispatchEvent(new MouseEvent('mouseover', { bubbles: true })); });
    await pageTimers(page, 700); expect(await tipText(page), 'the tap\'s tip, still shown after the hover delay').toBe(text);
    expect(await page.evaluate(() => location.hash)).not.toContain('/now');
    await page.tap('#mini-title'); await expect.poll(() => page.evaluate(() => location.hash)).toContain('/now');
  });
});
