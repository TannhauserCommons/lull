// A share page's Add to queue (docs/adr/0034; screens/open.js, #/open?link=…&do=queue), whichever way it reaches lull (the
// Android app, the desktop app, lull in the browser): the song, or the album's songs, join "next up" without playing or
// interrupting anything, of the listener's device playing now (Connect's enqueue) or else of this one, and lull goes
// back to the screen it showed, or Home when it opened on the link. Back before the hub answers ends that visit: a late
// answer, failure or album read then opens, plays and adds nothing.

import { expect, test } from '@playwright/test';
import { ids, openScreen, screens } from './lib.mjs';

// Fixture names (fixture-hub/library.mjs): lib.mjs's ids.album, and its first song.
const HOST = 'https://lull.share-host.invalid';
const ALBUM = `${HOST}/1/album/The%20Distant%20Forest/Signal%20Circuit`;
const SONG = `${HOST}/1/song/The%20Distant%20Forest/Static%20Circuit`;
const queueing = (link) => `/open?link=${encodeURIComponent(link)}&do=queue`;
const opening = (link) => `/open?link=${encodeURIComponent(link)}`;
// The reads screens/open.js makes, as data.js keys them.
const openRead = (link) => `/api/open?link=${encodeURIComponent(link)}`;
const albumRead = (id) => `/api/albums/${encodeURIComponent(id)}`;

const player = (page) => page.evaluate(() => ({
  path: App.current.path,
  queue: App.player.state.queue.map((q) => q.trackId),
  playing: App.player.state.playing,
}));
// Where a link to queue left lull: the screen, whether it plays, and how many songs joined. Waited on whole, since the
// screen and "not playing" are also how it was before (screens/open.js loads on the first link, after the hash changed).
const landed = async (page) => {
  const { path, playing, queue } = await player(page);
  return { path, playing, queued: queue.length };
};

test('a song joins next up without playing, and lull goes back to the screen it showed', async ({ page }) => {
  await openScreen(page, screens.settings);
  await page.evaluate((route) => { location.hash = route; }, queueing(SONG));
  await expect.poll(() => landed(page)).toEqual({ path: screens.settings, playing: false, queued: 1 });
  expect(await page.evaluate(() => App.player.current().title)).toBe('Static Circuit');
  await expect(page.locator('.toast')).toContainText('Added to queue: Static Circuit');
});

test('while another of the listener\'s devices plays, the song joins that device\'s queue', async ({ page, request }) => {
  // This test's own events on the fixture hub (server.mjs, X-Fixture-Client): its page alone hears them.
  const headers = { 'x-fixture-client': `${test.info().testId}:${test.info().repeatEachIndex}` };
  await page.context().setExtraHTTPHeaders(headers);
  await openScreen(page, screens.settings);
  // The phone opens its event stream (the hub's word that it is online), then reports; a state alone doesn't make it so.
  await request.post('/__fixture/emit', { headers, data: { topic: 'device.online', data: { deviceId: 'd-phone', online: true } } });
  await request.post('/__fixture/emit', { headers, data: { topic: 'device.state', data: { deviceId: 'd-phone', trackId: null, position: 0, playing: true } } });
  await expect.poll(() => page.evaluate(() => App.connect.byId('d-phone')?.state?.playing ?? false)).toBe(true);

  const sent = page.waitForRequest((r) => r.method() === 'POST' && r.url().endsWith('/api/devices/d-phone/command'));
  await page.evaluate((route) => { location.hash = route; }, queueing(SONG));
  const body = (await sent).postDataJSON();
  expect(body.action).toBe('enqueue');
  expect(body.tracks).toHaveLength(1);
  await expect(page.locator('.toast')).toContainText('Added to Phone\'s queue: Static Circuit');
  expect(await player(page)).toMatchObject({ path: screens.settings, queue: [] });
});

test('the device playing adds what another device sends it to next up, without interrupting', async ({ page, request }) => {
  const headers = { 'x-fixture-client': `${test.info().testId}:${test.info().repeatEachIndex}` };
  await page.context().setExtraHTTPHeaders(headers);
  await openScreen(page, `/album/${ids.album}`);
  const album = await page.evaluate((id) => App.data.album(id).trackIds, ids.album);
  await page.evaluate((list) => App.player.playList(list, 0), album.slice(0, 2));
  await expect.poll(() => player(page)).toMatchObject({ playing: true });
  const playing = await page.evaluate(() => App.player.currentId());

  const command = { deviceId: 'd-fixture', from: 'd-phone', action: 'enqueue', tracks: [album[5]] };
  await request.post('/__fixture/emit', { headers, data: { topic: 'device.command', data: command } });
  await expect.poll(async () => (await player(page)).queue).toEqual([album[0], album[5], album[1]]);
  expect(await page.evaluate(() => App.player.currentId())).toBe(playing);
  expect((await player(page)).playing).toBe(true);
});

test('an album joins whole, and lull opened on the link goes Home', async ({ page }) => {
  await openScreen(page, queueing(ALBUM));
  await expect.poll(() => landed(page)).toEqual({ path: '/home', playing: false, queued: 14 });
});

// The hub's answer to `read`, held until the test lets it go, as a slow hub or network holds it. let() hands it on and
// resolves once lull has had it: the page joins lull's own read on its way (data.js shares one), and that promise settles
// only after the handlers lull registered first have run.
async function holdAnswer(page, read) {
  let go;
  const gate = new Promise((resolve) => { go = resolve; });
  await page.route((url) => url.pathname + url.search === read, async (route) => { await gate; await route.continue(); });
  return {
    async let() {
      await page.evaluate((r) => { window.heldRead = App.data.api(r).then(() => 'answered', (e) => e.kind); }, read);
      go();
      return page.evaluate(() => window.heldRead);
    },
  };
}
// Back in the header from Opening a link, once its read is on the way, to the screen lull showed before.
async function backWhileOpening(page, read) {
  await page.waitForRequest((r) => { const u = new URL(r.url()); return u.pathname + u.search === read; });
  await page.locator('.header__back').click();
  await expect.poll(() => page.evaluate(() => App.current.path)).toBe(screens.settings);
}
const errorToast = (page) => page.locator('.toast', { hasText: 'Couldn\'t open that link' });

test('Back before a song\'s link answers stays where it went: the late answer opens no album and plays nothing', async ({ page }) => {
  await openScreen(page, screens.settings);
  const held = await holdAnswer(page, openRead(SONG));
  await page.evaluate((route) => { location.hash = route; }, opening(SONG));
  await backWhileOpening(page, openRead(SONG));
  expect(await held.let()).toBe('answered');
  expect(await player(page)).toEqual({ path: screens.settings, queue: [], playing: false });
  await expect(page.locator('.toast', { hasText: 'Static Circuit' })).toHaveCount(0);
});

test('Back before a failing link answers stays where it went: no Search and no error', async ({ page }) => {
  const gone = `${HOST}/1/album/Nobody/Nothing%20Here`;
  await openScreen(page, screens.settings);
  const held = await holdAnswer(page, openRead(gone));
  await page.evaluate((route) => { location.hash = route; }, opening(gone));
  await backWhileOpening(page, openRead(gone));
  expect(await held.let()).toBe('not_found');
  expect((await player(page)).path).toBe(screens.settings);
  await expect(errorToast(page)).toHaveCount(0);
});

test('Back before an album to queue has its songs stays where it went, and adds none of them', async ({ page }) => {
  await openScreen(page, screens.settings);
  const held = await holdAnswer(page, albumRead(ids.album));
  await page.evaluate((route) => { location.hash = route; }, queueing(ALBUM));
  await backWhileOpening(page, albumRead(ids.album));
  expect(await held.let()).toBe('answered');
  expect(await landed(page)).toEqual({ path: screens.settings, playing: false, queued: 0 });
  await expect(page.locator('.toast', { hasText: 'Added to' })).toHaveCount(0);
});

test('the same link opened again after Back opens, from the answer both visits waited on', async ({ page }) => {
  await openScreen(page, screens.settings);
  const held = await holdAnswer(page, openRead(ALBUM));
  await page.evaluate((route) => { location.hash = route; }, opening(ALBUM));
  await backWhileOpening(page, openRead(ALBUM));
  await page.evaluate((route) => { location.hash = route; }, opening(ALBUM));
  await expect.poll(() => page.evaluate(() => App.current.path)).toBe('/open');
  expect(await held.let()).toBe('answered');
  await expect.poll(() => page.evaluate(() => App.current.path)).toBe(`/album/${ids.album}`);
  await page.locator('.header__back').click();
  await expect.poll(() => page.evaluate(() => App.current.path)).toBe(screens.settings);
});
