// A queue kept across a reload keeps the pick the listener made on a song (a copy's peer, path and the Ask job that
// offered it), and the entry plays under a new play id: the hub answers that pick as the listener's own, since the play
// that asked is gone (crates/server/src/tests.rs, a_restored_ask_pick_plays_under_its_new_play). docs/context/quality.md#ui-gates.

import { expect, test } from '@playwright/test';
import { fakeOutput, openScreen } from './lib.mjs';

const pick = { peer: 'quietcanal', path: String.raw`Music\Artist\Album\01 - Song.mp3`, job: 'ask-job-1' };

test('a restored entry streams with its saved pick and a new play id', async ({ page }) => {
  await page.addInitScript(fakeOutput);
  const songs = await (await page.request.get('/__fixture/unsaved-songs?n=1')).json();
  const id = songs.items[0];
  // a kept queue holding the listener's pick, as persist() writes it; the page reads it as it opens (a page that is
  // already open writes its own queue as it leaves)
  await page.addInitScript(([id, keep, source]) => {
    localStorage.setItem('lull:player', JSON.stringify({ volume: 1, muted: false, shuffle: false, repeat: 'off', radio: null, context: null,
      index: 0, pos: 0, queue: [{ trackId: id, group: 'context', source }], tracks: keep }));
  }, [id, { [id]: songs.entities.tracks[id] }, pick]);
  await openScreen(page, '/home', { clock: false });
  await page.evaluate(() => App.player.play());
  await expect.poll(() => page.evaluate(() => window.__out.urls.length), { timeout: 15_000 }).toBeGreaterThan(0);
  const url = new URL(await page.evaluate(() => window.__out.urls[0]), 'http://hub');
  expect(decodeURIComponent(url.pathname)).toBe('/api/stream/' + id);
  const q = url.searchParams;
  expect({ peer: q.get('peer'), path: q.get('path'), job: q.get('job') }).toEqual(pick);
  expect(q.get('play'), 'a play id of this page load').toMatch(/^[a-z0-9]{6}q\d+$/);
});
