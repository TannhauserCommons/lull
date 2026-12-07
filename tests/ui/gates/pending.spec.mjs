// A page part still coming shows its skeleton until the hub's push says it has arrived or failed (`artist.updated`,
// api.md), and the page must not hang on that one push: live, an artist's discography stayed a skeleton for good.
// - The push missed (the stream dropped, the app asleep): a reconnect, or the page being seen again, reads it again.
// - A part that failed says so with its retry, never an endless skeleton.

import { expect, test } from '@playwright/test';
import { ids, openScreen } from './lib.mjs';

/** This test's own scope on the fixture hub (X-Fixture-Client): its late pages and events are its own. */
async function own(page, request) {
  const headers = { 'x-fixture-client': `${test.info().testId}:${test.info().repeatEachIndex}` };
  await page.context().setExtraHTTPHeaders(headers);
  return {
    late: (data) => request.post('/__fixture/artist-late', { data: { id: ids.artist, ...data }, headers }),
    arrived: () => request.post('/__fixture/artist-in', { data: { id: ids.artist }, headers }),
    dropEvents: () => request.post('/__fixture/drop-events', { headers }),
  };
}

const disco = (page) => page.locator('.lib-disco');

test('a discography whose push was missed comes in when the event stream connects again', async ({ page, request }) => {
  const hub = await own(page, request);
  await hub.late({ pending: ['albums'] });
  await openScreen(page, `/artist/${ids.artist}`);
  await expect(disco(page).locator('.lib-skel-shelf')).toBeVisible();
  await hub.arrived();   // in on the hub, and the push lost
  await hub.dropEvents();
  await expect(disco(page).locator('[data-album-id]').first()).toBeVisible({ timeout: 15_000 });
  await expect(disco(page).locator('.lib-skel-shelf')).toHaveCount(0);
});

test('a discography whose push was missed comes in when the page is seen again', async ({ page, request }) => {
  const hub = await own(page, request);
  await hub.late({ pending: ['albums'] });
  await openScreen(page, `/artist/${ids.artist}`);
  await expect(disco(page).locator('.lib-skel-shelf')).toBeVisible();
  await hub.arrived();
  await page.evaluate(() => document.dispatchEvent(new Event('visibilitychange')));   // back from the background
  await expect(disco(page).locator('[data-album-id]').first()).toBeVisible();
});

test('a discography that failed says so with a retry, never a skeleton', async ({ page, request }) => {
  const hub = await own(page, request);
  await hub.late({ errors: { albums: "iTunes didn't answer within 90 s" } });
  await openScreen(page, `/artist/${ids.artist}`);
  await expect(disco(page).locator('.lib-skel-shelf')).toHaveCount(0);
  await expect(disco(page)).toContainText("Couldn't load this part");
  await expect(disco(page)).toContainText("iTunes didn't answer within 90 s");
  await expect(disco(page).getByRole('button', { name: 'Try again' })).toBeVisible();
});
test('the approved artist plan expands and restores the release shelf in place', async ({ page }) => {
  await openScreen(page, `/artist/${ids.artist}`);
  const shelf = page.locator('.lib-disco');
  const toggle = shelf.getByRole('button', { name: 'See all releases' });
  await expect(toggle).toHaveAttribute('aria-expanded', 'false');
  await toggle.click();
  await expect(shelf.getByRole('button', { name: 'Show less' })).toHaveAttribute('aria-expanded', 'true');
  await expect(shelf.locator('.disc-shelf--grid')).toBeVisible();
  const release = shelf.locator('.tile__title a').first();
  const title = await release.textContent();
  await release.click();
  await expect(page.locator('#app')).toHaveAttribute('data-screen', 'album');   // the artist page has been left, and its place kept
  await page.goBack();
  await expect(shelf.getByRole('button', { name: 'Show less' })).toBeVisible();
  await expect(shelf.locator('.tile__title a').first()).toHaveText(title);
  await shelf.getByRole('button', { name: 'Show less' }).click();
  await expect(shelf.getByRole('button', { name: 'See all releases' })).toBeVisible();
});

// The approved discography plan: a catalog source that stopped says so beside the releases already found, and reading
// the page again resumes it; a scan still running says it is still finding releases.
test('a discography with a stopped source keeps its releases and offers to try again', async ({ page, request }) => {
  const hub = await own(page, request);
  await hub.late({ coverage: [{ source: 'musicbrainz-groups', state: 'resumable', detail: 'timed out' }] });
  await openScreen(page, `/artist/${ids.artist}`);
  await expect(disco(page).locator('[data-album-id]').first()).toBeVisible();
  await expect(disco(page)).toContainText("Some releases couldn't be read yet");
  await hub.arrived();
  await disco(page).getByRole('button', { name: 'Try again' }).click();
  await expect(disco(page)).not.toContainText("Some releases couldn't be read yet");
});

test('a discography still being read says it is finding more releases', async ({ page, request }) => {
  const hub = await own(page, request);
  await hub.late({ coverage: [{ source: 'musicbrainz-groups', state: 'running' }] });
  await openScreen(page, `/artist/${ids.artist}`);
  await expect(disco(page).locator('[data-album-id]').first()).toBeVisible();
  await expect(disco(page)).toContainText('Still finding more releases…');
});

// The page carries the details of the first releases of each group only; the rest are read as they are shown.
test('releases the page named by id only are read from the hub when the shelf expands', async ({ page, request }) => {
  const hub = await own(page, request);
  await hub.late({ window: 1 });
  await openScreen(page, `/artist/${ids.artist}`);
  const shelf = disco(page);
  await shelf.getByRole('button', { name: 'See all releases' }).click();
  await expect(shelf.locator('.disc-shelf--grid [data-album-id]').nth(1)).toBeVisible();
  await expect(shelf.locator('.skel-tile')).toHaveCount(0);
});

test('a source that closed its catalog leaves no notice beside the releases', async ({ page, request }) => {
  const hub = await own(page, request);
  await hub.late({ coverage: [{ source: 'deezer', state: 'closed' }] });
  await openScreen(page, `/artist/${ids.artist}`);
  await expect(disco(page).locator('[data-album-id]').first()).toBeVisible();
  await expect(disco(page)).not.toContainText("couldn't be read");
  await expect(disco(page)).not.toContainText('Still finding');
});

// The approved plan: a long discography pages, and leaving for a release and coming Back finds the group, the
// expansion and the place in the list as they were. 40 extra releases make the Singles and EPs group longer than the
// 24 whose details the page carries, so a tile past them is one the hub's releases route supplied.
test('a long discography keeps its group, expansion and place when a later release is opened and Back pressed', async ({ page, request }) => {
  const hub = await own(page, request);
  await hub.late({ more: 40, window: 24 });
  await openScreen(page, `/artist/${ids.artist}`);
  const shelf = disco(page);
  await shelf.getByRole('button', { name: /^Singles and EPs/ }).click();
  await shelf.getByRole('button', { name: 'See all releases' }).click();
  for (let i = 0; i < 2; i++) await shelf.getByRole('button', { name: 'Load more' }).click();
  const tiles = shelf.locator('.disc-shelf--grid [data-album-id]');
  await expect(tiles).toHaveCount(36);
  await expect(shelf.locator('.skel-tile')).toHaveCount(0);
  const later = tiles.nth(30).locator('.tile__title a');
  const title = await later.textContent();
  await later.click();
  await expect(page.locator('#app')).toHaveAttribute('data-screen', 'album');   // the artist page has been left, and its place kept
  await page.goBack();
  await expect(shelf.getByRole('button', { name: /^Singles and EPs/ })).toHaveAttribute('aria-pressed', 'true');
  await expect(shelf.getByRole('button', { name: 'Show less' })).toBeVisible();
  await expect(tiles.nth(30).locator('.tile__title a')).toHaveText(title);
  await expect(tiles.nth(30).locator('.tile__title a')).toBeInViewport();
  await expect(tiles.nth(30).locator('.tile__title a')).toBeFocused();
});

test('a long appearances list opens a release past the first window and keeps its place on Back', async ({ page, request }) => {
  const hub = await own(page, request);
  await hub.late({ more: 40, window: 24 });
  await openScreen(page, `/artist/${ids.artist}`);
  const appears = page.locator('section', { has: page.getByRole('heading', { name: /appears on/i }) });
  await appears.getByRole('button', { name: 'See all appearances' }).click();
  for (let i = 0; i < 2; i++) await appears.getByRole('button', { name: 'Load more' }).click();
  const tiles = appears.locator('.disc-shelf--grid [data-album-id]');
  await expect(tiles).toHaveCount(36);
  await expect(appears.locator('.skel-tile')).toHaveCount(0);
  const later = tiles.nth(30).locator('.tile__title a');
  const title = await later.textContent();
  await later.click();
  await expect(page.locator('#app')).toHaveAttribute('data-screen', 'album');   // the artist page has been left, and its place kept
  await page.goBack();
  await expect(appears.getByRole('button', { name: 'Show less' })).toBeVisible();
  await expect(tiles.nth(30).locator('.tile__title a')).toHaveText(title);
  await expect(tiles.nth(30).locator('.tile__title a')).toBeInViewport();
  await expect(tiles.nth(30).locator('.tile__title a')).toBeFocused();
});
