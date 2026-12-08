// Search's song groups (ADR-0037, the `song-groups` switch): one ordinary row per song, and when it plays the sources of
// every copy folded into it are looked up and listed in the player's source list. "The Distant Forest" has songs on two
// releases at different lengths ("Turning" 399 s and 309 s). Off, nothing here exists (the flag-off test).

import { expect, test } from '@playwright/test';
import { ownHub, settle } from './lib.mjs';

let hub, off;
test.beforeAll(async () => { hub = await ownHub({ LULL_FLAGS: 'song-groups' }); off = await ownHub(); });
test.afterAll(async () => { await hub?.close(); await off?.close(); });

async function search(page, url = hub.url, q = 'the%20distant%20forest') {
  await page.goto(`${url}/#/search?q=${q}`);
  await page.waitForFunction(() => window.App && App.server && App.server.checked);
  await settle(page);
}
const turning = (page) => page.locator('.disc-songs .trow', { hasText: 'Turning' });
const sourceRequests = (page) => {
  const asked = [];
  page.on('request', (r) => { const m = r.url().match(/\/api\/tracks\/([^/]+)\/sources/); if (m) asked.push(m[1]); });
  return asked;
};

test('a song on two releases is one ordinary row, with no control or element of its own', async ({ page }) => {
  await search(page);
  await page.locator('[data-act="disc-show-all"]').first().click();
  await expect(turning(page)).toHaveCount(1);
  const titles = await page.locator('.disc-songs .trow .trow__title').allInnerTexts();
  await expect(page.locator('.disc-songs [class*="sg-"], .disc-songs [data-song-group]')).toHaveCount(0);
  const ids = (await page.locator('.disc-songs ol').getAttribute('data-ids')).split(',');
  expect(ids.length).toBe(titles.length);
});

test('with the switch off the page asks for no groups and draws a row per release', async ({ page }) => {
  const groups = [];
  page.on('request', (r) => { if (r.url().includes('/api/search/groups')) groups.push(r.url()); });
  await search(page, off.url);
  expect(groups).toEqual([]);
  await page.locator('[data-act="disc-show-all"]').first().click();
  await expect(page.locator('.disc-songs .trow', { hasText: 'Turning' })).toHaveCount(2);
});

test('playing a grouped row plays the track shown and looks up every other copy\'s sources', async ({ page }) => {
  await search(page);
  const row = turning(page);
  const shown = await row.getAttribute('data-track-id');
  const asked = sourceRequests(page);
  await row.hover();
  await row.locator('[data-act="play-track"]').first().click();
  await expect.poll(() => page.evaluate(() => App.player.currentId())).toBe(shown);
  await expect.poll(() => new Set(asked.filter((id) => id !== shown)).size).toBe(1);
});

test('the player\'s source list for a grouped song lists the files of every copy, the other copy\'s marked', async ({ page }) => {
  await search(page);
  const row = turning(page);
  const shown = await row.getAttribute('data-track-id');
  await row.click({ button: 'right' });
  await page.getByRole('menuitem', { name: /show sources/i }).click();
  const peers = page.locator('.disc-picker .src-row__peer');
  await expect(peers).toHaveCount(2);
  const labels = await peers.evaluateAll((els) => els.map((e) => e.getAttribute('aria-label')));
  expect(labels.filter((l) => l.includes('peer-' + shown))).toHaveLength(1);
  const note = page.locator('.disc-picker .src-row', { has: page.locator('.src-row__peer:not([aria-label*="peer-' + shown + '"])') }).locator('.disc-src__note');
  await expect(note).toHaveText(/\S/);
});

test('picking a file of another version plays that version\'s own track, which the hub accepts it for', async ({ page }) => {
  await search(page);
  const row = turning(page);
  const shown = await row.getAttribute('data-track-id');
  await row.click({ button: 'right' });
  await page.getByRole('menuitem', { name: /show sources/i }).click();
  const other = page.locator(`.disc-picker .src-row__peer:not([aria-label*="peer-${shown}"])`).first();
  await expect(other).toBeVisible();
  const peer = (await other.getAttribute('aria-label')).match(/peer-(t-[0-9a-f]+)/)[1];
  await other.click();
  await expect.poll(() => page.evaluate(() => App.player.currentId())).toBe(peer);
  expect(peer).not.toBe(shown);
});

test('the same song played from its album looks up no other copy', async ({ page }) => {
  await search(page);
  const shown = await turning(page).getAttribute('data-track-id');
  const album = await page.evaluate((id) => App.data.track(id).albumId, shown);
  await page.evaluate((al) => { location.hash = '#/album/' + al; }, album);
  await expect(page).toHaveURL(/#\/album\//);
  await settle(page);
  const asked = sourceRequests(page);
  const row = page.locator(`.trow[data-track-id="${shown}"]`).first();
  await row.hover();
  await row.locator('[data-act="play-track"]').first().click();
  await expect.poll(() => page.evaluate(() => App.player.currentId())).toBe(shown);
  await expect.poll(() => page.evaluate(() => App.player.playingFrom().kind)).toBe('album');
  await page.waitForFunction(() => App.player.state.playing && App.player.state.pos > 0.2);
  expect(asked.filter((id) => id !== shown)).toEqual([]);
});

test('right-click on a grouped row opens the track menu with Go to artist, as on any row', async ({ page }) => {
  await search(page);
  await turning(page).click({ button: 'right' });
  const goTo = page.getByRole('menuitem', { name: /go to artist/i });
  await expect(goTo).toBeVisible();
  await goTo.click();
  await expect(page).toHaveURL(/#\/artist\//);
});

test('Go to album from a grouped row, and Back shows the song once again', async ({ page }) => {
  await search(page);
  await turning(page).click({ button: 'right' });
  await page.getByRole('menuitem', { name: /go to album/i }).click();
  await expect(page).toHaveURL(/#\/album\//);
  await page.goBack();
  await settle(page);
  await expect(turning(page)).toHaveCount(1);
});

test('Add to queue on a grouped row queues the track shown', async ({ page }) => {
  await search(page);
  const row = turning(page);
  const shown = await row.getAttribute('data-track-id');
  await row.click({ button: 'right' });
  await page.getByRole('menuitem', { name: /add to queue/i }).click();
  await expect.poll(() => page.evaluate(() => App.player.state.queue.map((q) => q.trackId))).toEqual([shown]);
});

test('a right-click on a grouped song as the top result acts on the track shown', async ({ page }) => {
  await search(page, hub.url, 'turning%20the%20distant%20forest');
  const top = page.locator('.disc-top');
  await expect(top.locator('.disc-top__kind')).toHaveText('song');
  const shown = await top.locator('[data-act="play-track"]').getAttribute('data-id');
  await top.click({ button: 'right' });
  await expect(page.getByRole('menuitem', { name: /go to artist/i })).toBeVisible();
  await page.getByRole('menuitem', { name: /add to queue/i }).click();
  await expect.poll(() => page.evaluate(() => App.player.state.queue.map((q) => q.trackId))).toEqual([shown]);
});

test('Enter on a grouped row plays the track shown', async ({ page }) => {
  await search(page);
  const row = turning(page);
  const shown = await row.getAttribute('data-track-id');
  await row.focus();
  await page.keyboard.press('Enter');
  await expect.poll(() => page.evaluate(() => App.player.currentId())).toBe(shown);
});

test('a touch held on a grouped row opens the ordinary track menu', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await search(page);
  const row = turning(page);
  await row.evaluate((el) => el.scrollIntoView({ block: 'center' }));
  const b = await row.boundingBox();
  await page.evaluate(({ x, y }) => {
    const t = document.elementFromPoint(x, y);
    t.dispatchEvent(new PointerEvent('pointerdown', { pointerType: 'touch', pointerId: 7, isPrimary: true, clientX: x, clientY: y, bubbles: true, cancelable: true, composed: true }));
  }, { x: b.x + b.width * 0.45, y: b.y + b.height / 2 });
  await expect(page.getByRole('menuitem', { name: /go to artist/i })).toBeVisible({ timeout: 3000 });
});
