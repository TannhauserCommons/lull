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
  await page.locator('.disc-songs .trow').first().click({ button: 'right' });
  const goTo = page.getByRole('menuitem', { name: /go to artist/i });
  await expect(goTo).toBeVisible();
  await goTo.click();
  await expect(page).toHaveURL(/#\/artist\//);
});

test('the song\'s menu offers its versions where the row\'s own control is hidden, and the menu keeps its other items', async ({ page }) => {
  await search(page);
  await page.locator('.disc-songs .trow', { hasText: 'Turning' }).click({ button: 'right' });
  await expect(page.getByRole('menuitem', { name: /go to album/i })).toBeVisible();
  await page.getByRole('menuitem', { name: '2 versions' }).click();
  await expect(page.locator('.sg-version')).toHaveCount(2);
});
