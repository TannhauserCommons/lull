// The approved metadata navigation plan keeps artist destinations exact in Stats, Following, Settings and the command palette.
import { expect, test } from '@playwright/test';
import { ids, openScreen } from './lib.mjs';

test('approved metadata navigation opens the top artist from Stats', async ({ page, request }) => {
  const stats = await (await request.get('/api/stats?period=7d&tz=0')).json();
  const id = stats.topArtists[0][0], name = stats.entities.artists[id].name;
  await openScreen(page, '/stats', { clock: false });
  const link = page.locator('[aria-labelledby="sys-h-artists"] .sys-bars__name').first();
  await expect(link).toHaveText(name);
  await expect(link).toHaveAttribute('href', `#/artist/${encodeURIComponent(id)}`);
  await link.click();
  await expect(page).toHaveURL(new RegExp(`#/artist/${encodeURIComponent(id)}$`));
});

test('approved metadata navigation opens a followed artist from Following and Settings', async ({ page, request }) => {
  const follows = await (await request.get('/api/follows')).json();
  const id = follows.artists[0], name = follows.entities.artists[id].name;
  await openScreen(page, '/following', { clock: false });
  const link = page.locator('.lib-flist .lib-frow__name').filter({ hasText: name }).first();
  await expect(link).toHaveAttribute('href', `#/artist/${encodeURIComponent(id)}`);
  await link.click();
  await expect(page).toHaveURL(new RegExp(`#/artist/${encodeURIComponent(id)}$`));
  await page.evaluate(() => { location.hash = '#/settings/discovery'; });
  const settingsLink = page.locator('.sys-follows a').filter({ hasText: name }).first();
  await expect(settingsLink).toHaveAttribute('href', `#/artist/${encodeURIComponent(id)}`);
  await settingsLink.click();
  await expect(page).toHaveURL(new RegExp(`#/artist/${encodeURIComponent(id)}$`));
});

test('approved metadata navigation omits an album menu artist when its identity is missing', async ({ page }) => {
  await openScreen(page, `/album/${ids.album}`, { clock: false });
  const artistId = await page.evaluate((id) => App.data.album(id).artistId, ids.album);
  const button = page.getByRole('button', { name: 'More album actions' });
  await button.click();
  await page.getByRole('menuitem', { name: 'Go to artist' }).click();
  await expect(page).toHaveURL(new RegExp(`#/artist/${encodeURIComponent(artistId)}$`));
  await page.evaluate((id) => { location.hash = '#/album/' + id; }, ids.album);
  await expect(button).toBeVisible();
  await page.evaluate((id) => App.data.absorb({ albums: { [id]: { id, artistId: '' } } }), ids.album);
  await button.click();
  await expect(page.getByRole('menuitem', { name: 'Go to artist' })).toHaveCount(0);
});

test('approved metadata navigation opens a followed artist from the command palette', async ({ page, request }) => {
  const follows = await (await request.get('/api/follows')).json();
  const id = follows.artists[0], name = follows.entities.artists[id].name;
  await openScreen(page, '/following', { clock: false });
  await page.keyboard.press('Control+k');
  await page.getByRole('combobox', { name: 'Search or run a command' }).fill(name);
  await page.getByRole('option').filter({ hasText: name }).filter({ hasText: 'Artist' }).first().click();
  await expect(page).toHaveURL(new RegExp(`#/artist/${encodeURIComponent(id)}$`));
});
