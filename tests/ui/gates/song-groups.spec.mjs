// Search's song groups (ADR-0037, the `song-groups` switch): one row per song with an "N versions" control, a sheet
// with a version's own Play and Sources and the pooled Sources, and the everyday row actions still naming the track
// shown. "The Distant Forest" has songs on two releases at different lengths ("Turning" 399 s and 309 s).

import { expect, test } from '@playwright/test';
import { ownHub, settle } from './lib.mjs';

let hub;
test.beforeAll(async () => { hub = await ownHub({ LULL_FLAGS: 'song-groups' }); });
test.afterAll(() => hub?.close());

async function search(page) {
  await page.goto(`${hub.url}/#/search?q=the%20distant%20forest`);
  await page.waitForFunction(() => window.App && App.server && App.server.checked);
  await settle(page);
  await expect(page.locator('.disc-songs .sg-open').first()).toBeVisible();
}

test('a song on two releases is one row with a versions control, and a hidden version is never a row', async ({ page }) => {
  await search(page);
  const titles = await page.locator('.disc-songs .trow .trow__title').allInnerTexts();
  expect(new Set(titles).size, 'each song once').toBe(titles.length);
  const control = page.locator('.disc-songs .sg-open').first();
  await expect(control).toHaveText('2 versions');
  await control.click();
  const versions = page.locator('.sg-version');
  await expect(versions).toHaveCount(2);
  // only the shown track is in the list's ids, so selection and drag never meet a hidden version
  const ids = (await page.locator('.disc-songs ol').getAttribute('data-ids')).split(',');
  expect(ids).not.toContain(await versions.nth(1).getAttribute('data-version'));
});

test('a version\'s Sources stay on that recording, and the pooled Sources ask every version', async ({ page }) => {
  await search(page);
  await page.locator('.disc-songs .sg-open').first().click();
  const second = page.locator('.sg-version').nth(1);
  const version = await second.getAttribute('data-version');
  const asked = page.waitForRequest((r) => r.url().includes(`/api/tracks/${version}/sources`));
  await second.locator('[data-act="sg-version-sources"]').click();
  await asked;
  await page.keyboard.press('Escape');
  await expect(page.locator('.disc-picker')).toHaveCount(0);

  const pooled = [];
  page.on('request', (r) => { const m = r.url().match(/\/api\/tracks\/([^/]+)\/sources/); if (m) pooled.push(m[1]); });
  await page.locator('.disc-songs .sg-open').first().click();
  await page.locator('[data-act="sg-sources"]').click();
  const filters = page.locator('.disc-picker [data-act="sg-filter"]');
  await expect(filters).toHaveCount(3);
  await expect.poll(() => new Set(pooled).size).toBe(2);
  await filters.nth(1).click();
  await expect(filters.nth(1)).toHaveAttribute('aria-pressed', 'true');
});

test('right-click on a grouped row opens the track menu with Go to artist, as on any row', async ({ page }) => {
  await search(page);
  await page.locator('.disc-songs .trow', { hasText: 'Turning' }).click({ button: 'right' });
  const goTo = page.getByRole('menuitem', { name: /go to artist/i });
  await expect(goTo).toBeVisible();
  await goTo.click();
  await expect(page).toHaveURL(/#\/artist\//);
});

test('Go to album from a grouped row, and Back shows the group again', async ({ page }) => {
  await search(page);
  await page.locator('.disc-songs .trow', { hasText: 'Turning' }).click({ button: 'right' });
  await page.getByRole('menuitem', { name: /go to album/i }).click();
  await expect(page).toHaveURL(/#\/album\//);
  await page.goBack();
  await settle(page);
  await expect(page.locator('.disc-songs .trow', { hasText: 'Turning' }).locator('.sg-open')).toHaveText('2 versions');
});

test('Add to queue on a grouped row queues the track shown, not a version', async ({ page }) => {
  await search(page);
  const row = page.locator('.disc-songs .trow', { hasText: 'Turning' });
  const shown = await row.getAttribute('data-track-id');
  await row.click({ button: 'right' });
  await page.getByRole('menuitem', { name: /add to queue/i }).click();
  await expect.poll(() => page.evaluate(() => App.player.state.queue.map((q) => q.trackId))).toEqual([shown]);
});

test('Show sources on a grouped row opens the pooled list of every version', async ({ page }) => {
  await search(page);
  const pooled = [];
  page.on('request', (r) => { const m = r.url().match(/\/api\/tracks\/([^/]+)\/sources/); if (m) pooled.push(m[1]); });
  await page.locator('.disc-songs .trow', { hasText: 'Turning' }).click({ button: 'right' });
  await page.getByRole('menuitem', { name: /show sources/i }).click();
  await expect(page.locator('.disc-picker [data-act="sg-filter"]')).toHaveCount(3);
  await expect.poll(() => new Set(pooled).size).toBe(2);
});

test('a song menu on a page that is not search offers no versions', async ({ page }) => {
  await search(page);
  await page.locator('.disc-songs .trow', { hasText: 'Turning' }).click({ button: 'right' });
  await page.getByRole('menuitem', { name: /go to album/i }).click();
  await expect(page).toHaveURL(/#\/album\//);
  await page.locator('.trow[data-track-id]').first().click({ button: 'right' });
  await expect(page.getByRole('menuitem', { name: /go to artist/i })).toBeVisible();
  await expect(page.getByRole('menuitem', { name: /\d+ versions/ })).toHaveCount(0);
});

test('on a phone the row control is hidden and the menu offers the versions', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto(`${hub.url}/#/search?q=the%20distant%20forest`);
  await page.waitForFunction(() => window.App && App.server && App.server.checked);
  await settle(page);
  const row = page.locator('.disc-songs .trow', { hasText: 'Turning' });
  await expect(row).toBeVisible();
  await expect(row.locator('.sg-open')).toBeHidden();
  await row.click({ button: 'right' });
  await page.getByRole('menuitem', { name: '2 versions' }).click();
  await expect(page.locator('.sg-version')).toHaveCount(2);
});

test('the song\'s menu offers its versions where the row\'s own control is hidden, and the menu keeps its other items', async ({ page }) => {
  await search(page);
  await page.locator('.disc-songs .trow', { hasText: 'Turning' }).click({ button: 'right' });
  await expect(page.getByRole('menuitem', { name: /go to album/i })).toBeVisible();
  await page.getByRole('menuitem', { name: '2 versions' }).click();
  await expect(page.locator('.sg-version')).toHaveCount(2);
});

test('a right-click on a grouped song as the top result offers its versions and acts on the track shown', async ({ page }) => {
  await page.goto(`${hub.url}/#/search?q=turning%20the%20distant%20forest`);
  await page.waitForFunction(() => window.App && App.server && App.server.checked);
  await settle(page);
  const top = page.locator('.disc-top');
  await expect(top.locator('.disc-top__kind')).toHaveText('song');
  const shown = await top.locator('[data-act="play-track"]').getAttribute('data-id');
  await top.click({ button: 'right' });
  await expect(page.getByRole('menuitem', { name: '2 versions' })).toBeVisible();
  await page.getByRole('menuitem', { name: /add to queue/i }).click();
  await expect.poll(() => page.evaluate(() => App.player.state.queue.map((q) => q.trackId))).toEqual([shown]);
});

test('the keyboard reaches the versions control, and Enter on a grouped row plays the track shown', async ({ page }) => {
  await search(page);
  const row = page.locator('.disc-songs .trow', { hasText: 'Turning' });
  const shown = await row.getAttribute('data-track-id');
  await row.locator('.sg-open').focus();
  await page.keyboard.press('Enter');
  await expect(page.locator('.sg-version')).toHaveCount(2);
  await page.keyboard.press('Escape');
  await row.focus();
  await page.keyboard.press('Enter');
  await expect.poll(() => page.evaluate(() => App.player.currentId())).toBe(shown);
});

test('one tap of Play on a grouped row plays the track shown and asks for no other version\'s sources', async ({ page }) => {
  await search(page);
  const row = page.locator('.disc-songs .trow', { hasText: 'Turning' });
  const shown = await row.getAttribute('data-track-id');
  const asked = [];
  page.on('request', (r) => { const m = r.url().match(/\/api\/tracks\/([^/]+)\/sources/); if (m) asked.push(m[1]); });
  await row.hover();
  await row.locator('[data-act="play-track"]').first().click();
  await expect.poll(() => page.evaluate(() => App.player.currentId())).toBe(shown);
  expect(asked.filter((id) => id !== shown)).toEqual([]);
});

test('a touch held on a grouped row opens the menu with its versions', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto(`${hub.url}/#/search?q=the%20distant%20forest`);
  await page.waitForFunction(() => window.App && App.server && App.server.checked);
  await settle(page);
  const row = page.locator('.disc-songs .trow', { hasText: 'Turning' });
  await row.evaluate((el) => el.scrollIntoView({ block: 'center' }));
  const b = await row.boundingBox();
  await page.evaluate(({ x, y }) => {
    const t = document.elementFromPoint(x, y);
    t.dispatchEvent(new PointerEvent('pointerdown', { pointerType: 'touch', pointerId: 7, isPrimary: true, clientX: x, clientY: y, bubbles: true, cancelable: true, composed: true }));
  }, { x: b.x + b.width * 0.45, y: b.y + b.height / 2 });
  await expect(page.getByRole('menuitem', { name: '2 versions' })).toBeVisible({ timeout: 3000 });
});
