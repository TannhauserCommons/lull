// The approved metadata navigation plan links known catalog identities in playlist import review without changing choices.
import { expect, test } from '@playwright/test';
import { openScreen } from './lib.mjs';

test('approved metadata navigation opens a matched import artist and album', async ({ page, request }) => {
  const review = await (await request.get('/api/import/links/fixture')).json();
  const song = review.songs[0], track = review.entities.tracks[song.trackId];
  await openScreen(page, '/playlists', { clock: false });
  const open = () => page.evaluate(() => App.run('lib-link-review', { 'data-id': 'fixture' }));
  await open();
  const dialog = page.locator('.lib-linkrev');
  const row = dialog.locator('.lib-linkrev__row').first();
  await expect(row.getByRole('button', { name: 'Change' })).toBeVisible();
  const artist = row.locator('small a').first();
  await expect(artist).toHaveAttribute('href', `#/artist/${encodeURIComponent(track.artistId)}`);
  await artist.click();
  await expect(dialog).toHaveCount(0);
  await expect(page).toHaveURL(new RegExp(`#/artist/${encodeURIComponent(track.artistId)}$`));
  await open();
  const album = dialog.locator('.lib-linkrev__row').first().locator('small a').nth(1);
  await expect(album).toHaveAttribute('href', `#/album/${encodeURIComponent(track.albumId)}`);
  await album.click();
  await expect(dialog).toHaveCount(0);
  await expect(page).toHaveURL(new RegExp(`#/album/${encodeURIComponent(track.albumId)}$`));
  expect(await page.evaluate(() => App.player.currentId())).toBeFalsy();
});
