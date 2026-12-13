// Back plays one song at a time in the browser's output (web/app.js, section 8b: two <audio> decks). A listener
// (2026-12) pressed Back to hear a song again and heard two songs at once: Back past 3 s near a song's end, with a
// crossfade under way, sent the song back to 0:00 while the next one went on fading in over it. A seek left the fade
// running, where the Android app's output and Classic's end it. Each mode presses Back both ways: past 3 s near the
// end, where the next song is preloaded or fading in, it replays the song; just after a song took over from the one
// before, it goes back to that one. A song sounds while its element isn't paused. docs/context/web.md, the player engine.

import { expect, test } from '@playwright/test';
import * as L from '../fixture-hub/library.mjs';
import { openScreen } from './lib.mjs';

const album = L.tracks[L.savedIds[0]].albumId, songs = L.albums[album].trackIds.slice(0, 3);
const MODES = {
  normal: { gapless: false, crossfade: 0 },
  gapless: { gapless: true, crossfade: 0 },
  crossfade: { gapless: true, crossfade: 3 },
};

/* every <audio> the engine plays (the decks are never in the document) */
function decks() {
  const play = HTMLMediaElement.prototype.play;
  window.__played = new Set();
  HTMLMediaElement.prototype.play = function () { window.__played.add(this); return play.call(this); };
  /* the songs sounding now: a song's stream on an element that isn't paused */
  window.__sounding = () => [...window.__played].filter((el) => !el.paused && /\/api\/(library\/)?stream\//.test(el.src)).length;
}

async function start(page, mode, index) {
  await page.addInitScript(decks);
  await openScreen(page, `/album/${album}`, { clock: false });
  await page.evaluate((m) => App.setPlayback(m), MODES[mode]);
  await page.evaluate(([ids, i]) => App.player.playList(ids, i), [songs, index]);
  await page.evaluate((m) => App.setPlayback(m), MODES[mode]);   // after the hub's settings arrived, too
  await page.waitForFunction(() => App.player.heard() && App.player.state.pos > 0.3, null, { timeout: 20_000 });
}
const now = (page) => page.evaluate(() => ({ id: App.player.current().id, sounding: window.__sounding() }));
/* the song `id` plays and the clock has moved on from `from`, by the output's own word */
const playsOn = (page, id, from) => page.waitForFunction(([id, from]) => App.player.current().id === id && App.player.heard()
  && App.player.state.pos > from + 0.5, [id, from], { timeout: 20_000 });

for (const mode of Object.keys(MODES)) {
  test(`Back past 3 s near the end replays the song alone / ${mode}`, async ({ page }) => {
    await start(page, mode, 1);
    await page.evaluate(() => App.player.seek(App.player.duration() - 2));
    if (mode === 'crossfade') await page.waitForFunction(() => App.player.state.crossfade, null, { timeout: 10_000 });
    else await page.waitForFunction(() => App.player.state.pos > App.player.duration() - 1.8, null, { timeout: 10_000 });
    const pressed = await page.evaluate(() => { App.player.prev(); return { pos: App.player.state.pos, sounding: window.__sounding() }; });
    expect.soft(pressed.pos, 'Back went to the start').toBe(0);
    expect.soft(pressed.sounding, 'songs sounding as Back is pressed').toBe(1);
    await playsOn(page, songs[1], 0);
    expect(await now(page), 'the song again, alone').toEqual({ id: songs[1], sounding: 1 });
    expect(await page.evaluate(() => App.player.state.crossfade), 'no crossfade under way').toBe(false);
  });

  test(`Back just after a song took over goes to the one before, alone / ${mode}`, async ({ page }) => {
    await start(page, mode, 0);
    await page.evaluate(() => App.player.seek(App.player.duration() - 1.5));
    await page.waitForFunction((id) => App.player.current().id === id, songs[1], { timeout: 15_000 });
    const at = await page.evaluate(() => { const pos = App.player.state.pos; App.player.prev(); return pos; });
    expect(at, 'pressed within 3 s of the song').toBeLessThanOrEqual(3);
    await playsOn(page, songs[0], 0);
    expect(await now(page), 'the song before, alone').toEqual({ id: songs[0], sounding: 1 });
  });
}
