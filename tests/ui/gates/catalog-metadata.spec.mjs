// The approved metadata navigation plan requires corrected catalog identities to update the playing links without changing playback or focus.
import { expect, test } from '@playwright/test';
import { ids, openScreen } from './lib.mjs';

test('approved metadata navigation follows a catalog correction while the song keeps playing', async ({ page, request }) => {
  const client = test.info().testId;
  await page.context().setExtraHTTPHeaders({ 'x-fixture-client': client });
  await page.setViewportSize({ width: 390, height: 844 });
  await openScreen(page, `/album/${ids.album}`, { design: 'starlight', clock: false });
  await page.locator('.tlist .trow .trow__title').first().click();
  await page.waitForFunction(() => App.player.current() && App.player.state.playing);
  const before = await page.evaluate(() => ({ track: App.player.current(), playing: App.player.state.playing }));
  const feed = await (await request.get('/api/feed')).json();
  const album = Object.values(feed.entities.albums).find((a) => a.id !== before.track.albumId && a.artistId && a.artist);
  expect(album).toBeTruthy();
  await page.evaluate(() => { location.hash = '#/now'; });
  const link = page.locator('#view .sl-hero [data-now="album"] a');
  await expect(link).toBeVisible();
  await link.focus();
  const track = { id: before.track.id, albumId: album.id, album: album.title, artistId: album.artistId, artist: album.artist };
  await request.post('/__fixture/emit', { headers: { 'x-fixture-client': client }, data: {
    topic: 'catalog.tracks', data: { entities: { tracks: { [track.id]: track }, albums: { [album.id]: album } } },
  } });
  await expect(link).toHaveAttribute('href', `#/album/${encodeURIComponent(album.id)}`);
  await expect(link).toHaveText(album.title);
  await expect(link).toBeFocused();
  await expect(page.locator('#view .sl-hero.now-dev .device__artist a')).toHaveAttribute('href', `#/artist/${encodeURIComponent(album.artistId)}`);
  expect(await page.evaluate(() => ({ id: App.player.currentId(), playing: App.player.state.playing }))).toEqual({ id: before.track.id, playing: before.playing });
  await request.post('/__fixture/emit', { headers: { 'x-fixture-client': client }, data: {
    topic: 'catalog.tracks', data: { entities: { tracks: { [track.id]: { id: track.id, album: '', albumId: '' } } } },
  } });
  await expect(link).toHaveCount(0);
  await page.evaluate((id) => App.run('go-album', { 'data-id': id }), track.id);
  await expect(page).toHaveURL(/#\/now$/);
});
