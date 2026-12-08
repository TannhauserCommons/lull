// The approved metadata navigation plan requires the detached device and strip to hand the exact artist to the main
// window, and to keep plain text with an older or disconnected main window.
import { fileURLToPath } from 'node:url';
import { expect, test } from '@playwright/test';
import { ids, openScreen } from './lib.mjs';

const bridge = fileURLToPath(new URL('./desktop-bridge.js', import.meta.url));

for (const view of ['mini', 'strip']) {
  test(`approved metadata navigation hands the ${view} artist to the main window`, async ({ page, context }) => {
    await page.addInitScript({ path: bridge });
    await page.addInitScript(() => { window.__LULL_DESKTOP__ = { os: 'win', titlebar: 'win' }; });
    await openScreen(page, `/album/${ids.album}`, { clock: false });
    await page.locator('.tlist .trow .trow__title').first().click();
    await page.waitForFunction(() => App.player.current() && App.player.state.playing);
    const playing = await page.evaluate(() => App.player.currentId());

    const mini = await context.newPage();
    await mini.addInitScript({ path: bridge });
    await mini.goto(`/desktop/wrapper.html#view=${view}&design=lull&theme=day&opaque=1`);
    await mini.waitForSelector('[data-dk-player]');
    await mini.waitForFunction(() => window.__bridge.last.mini?.action === 'hello');
    const hello = await mini.evaluate(() => window.__bridge.last.mini);
    await page.evaluate((payload) => window.__bridge.fire('mini', payload), hello);
    await page.waitForFunction(() => window.__bridge.last.player && window.__bridge.last['player-metadata']);
    const messages = await page.evaluate(() => ({ player: window.__bridge.last.player, metadata: window.__bridge.last['player-metadata'] }));
    await mini.evaluate((m) => window.__bridge.fire('player', m), messages.player);
    await expect(mini.locator('[data-dk-artist-link]')).toHaveCount(0);
    await mini.evaluate((m) => window.__bridge.fire('player-metadata', m), messages.metadata);
    const artist = mini.locator('[data-dk-artist-link]');
    await expect(artist).toBeVisible();
    const feed = await (await page.request.get('/api/feed')).json();
    const otherArtist = Object.keys(feed.entities.artists).find((id) => id !== ids.artist);
    expect(otherArtist).toBeTruthy();
    await artist.focus();
    await mini.evaluate(({ metadata, id }) => window.__bridge.fire('player-metadata', { ...metadata, artist: { kind: 'artist', id } }),
      { metadata: messages.metadata, id: otherArtist });
    await expect(artist).toBeFocused();
    await mini.evaluate((m) => window.__bridge.fire('player-metadata', m), messages.metadata);
    await expect(artist).toBeFocused();
    await artist.click();
    const request = await mini.evaluate(() => window.__bridge.last.mini);
    await page.evaluate((m) => window.__bridge.fire('mini', { ...m, trackId: m.trackId + '-stale' }), request);
    await expect(page).toHaveURL(new RegExp(`#/album/${ids.album}$`));
    await page.evaluate((m) => window.__bridge.fire('mini', m), request);
    await expect(page).toHaveURL(new RegExp(`#/artist/${ids.artist}$`));
    expect(await page.evaluate(() => App.player.currentId())).toBe(playing);
    expect(await page.evaluate(() => window.__bridge.last.window_action.request.action)).toBe('full');
    await mini.evaluate(() => window.__bridge.fire('main-bye', {}));
    await expect(artist).toHaveCount(0);
    await mini.evaluate((m) => window.__bridge.fire('player-metadata', m), messages.metadata);
    await expect(artist).toHaveCount(0);
    await mini.close();
  });
}
