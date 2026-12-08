// The phone's player bar (the mini player above the tab bar, every screen but Now Playing), in every design, at the two
// narrowest phones. A listener on an iPhone (390 px, the web app, 2026-11): the cover sat too far left, there was no way
// to go back a song (only play and next), and a design's progress line could not be dragged. So, in every design: the
// cover has the room at the bar's left that the last key has at its right; previous, play and next are keys (each at
// least --hit), previous and next never give way; a part that gave way (play on another device) leaves its row and
// never overlaps another; the progress line seeks by touch, with a touch area --hit tall; a swipe on the bar still skips
// a song, and a drag along the line seeks without skipping. docs/context/quality.md#ui-gates.

import { expect, test } from '@playwright/test';
import { arrived, designs, ids, openScreen } from './lib.mjs';

const widths = [360, 390];

// the playing song on the bar, in a queue of the album's songs, the second one playing (so there is a song before it)
async function playOnBar(page, design, width) {
  await page.setViewportSize({ width, height: width === 360 ? 780 : 844 });
  await openScreen(page, `/album/${ids.album}`, { design, theme: 'day' });
  await page.waitForSelector('#view .trow[data-track-id]');
  const queue = await page.evaluate(() => {
    const list = [...document.querySelectorAll('#view .trow[data-track-id]')].map((r) => r.getAttribute('data-track-id'));
    App.player.playTrack(list[1], list);
    location.hash = '#/home';
    return list;
  });
  await page.waitForFunction(() => App.player.current() && App.player.state.playing && App.player.duration() > 0);
  await page.evaluate(() => App.player.pause());
  await page.waitForSelector('#mini [data-act="next"]', { state: 'visible' });
  await arrived(page);
  return queue;
}

const current = (page) => page.evaluate(() => App.player.current().id);
const frac = (page) => page.evaluate(() => App.player.state.pos / App.player.duration());

// a one-finger drag, as the phone sends it (pointer events with touch)
async function drag(page, from, to, steps = 12) {
  const cdp = await page.context().newCDPSession(page);
  const touch = (type, x, y) => cdp.send('Input.dispatchTouchEvent', { type, touchPoints: type === 'touchEnd' ? [] : [{ x, y, id: 1 }] });
  await touch('touchStart', from.x, from.y);
  for (let i = 1; i <= steps; i++) await touch('touchMove', from.x + ((to.x - from.x) * i) / steps, from.y + ((to.y - from.y) * i) / steps);
  await touch('touchEnd', to.x, to.y);
  await cdp.detach();
}

for (const design of designs) {
  for (const width of widths) {
    test.describe(`${design} / ${width}`, () => {
      test.use({ viewport: { width, height: 844 }, isMobile: true, hasTouch: true });

      test('previous, play and next are keys, and the cover has the room the last key has', async ({ page }) => {
        const queue = await playOnBar(page, design, width);
        const bar = await page.evaluate(() => {
          const box = (el) => { const r = el.getBoundingClientRect(); return { left: r.left, right: r.right, top: r.top, bottom: r.bottom, width: r.width, height: r.height }; };
          const hit = parseFloat(getComputedStyle(document.documentElement).getPropertyValue('--hit'));
          const mini = document.getElementById('mini');
          const keys = {};
          for (const act of ['prev', 'play', 'next']) {
            const el = mini.querySelector(`[data-act="${act}"]`);
            keys[act] = el && { ...box(el), out: el.hasAttribute('data-fit-out'), shown: el.getClientRects().length > 0 };
          }
          // every part laid out in the bar, the progress line (drawn over its edge) apart
          const parts = [...mini.children].filter((el) => !el.classList.contains('seek') && getComputedStyle(el).display !== 'none' && el.getClientRects().length)
            .map((el) => ({ name: (el.getAttribute('data-act') || el.id || el.className).toString().split(' ')[0], ...box(el) }));
          return { hit, mini: box(mini), keys, thumb: box(document.getElementById('mini-thumb')), nextIcon: box(mini.querySelector('[data-act="next"] .ic')), parts, scroll: [document.documentElement.scrollWidth, innerWidth],
            miniScroll: [mini.scrollWidth, mini.clientWidth] };
        });
        for (const act of ['prev', 'play', 'next']) {
          const k = bar.keys[act];
          expect(k, `${act} is on the bar`).toBeTruthy();
          expect(k.shown && !k.out, `${act} stays on the bar`).toBe(true);
          expect(k.width, `${act} is at least as wide as --hit`).toBeGreaterThanOrEqual(bar.hit - 0.5);
          expect(k.height, `${act} is at least as tall as --hit`).toBeGreaterThanOrEqual(bar.hit - 0.5);
        }
        // the cover's room at the left is the room at the right of the last key's icon (its box has room of its own round it)
        const left = bar.thumb.left - bar.mini.left, right = bar.mini.right - bar.nextIcon.right;
        expect(left, 'the cover is well inside the bar').toBeGreaterThanOrEqual(12);
        expect(Math.abs(left - right), `the cover's room at the left (${left}) is the last key's icon's at the right (${right})`).toBeLessThanOrEqual(2);
        // nothing overlaps, nothing leaves the bar or the page
        for (const p of bar.parts) {
          expect(p.left, `${p.name} inside the bar's left edge`).toBeGreaterThanOrEqual(bar.mini.left - 0.5);
          expect(p.right, `${p.name} inside the bar's right edge`).toBeLessThanOrEqual(bar.mini.right + 0.5);
        }
        const sorted = [...bar.parts].sort((a, b) => a.left - b.left);
        for (let i = 1; i < sorted.length; i++) expect(sorted[i].left, `${sorted[i - 1].name} and ${sorted[i].name} overlap`).toBeGreaterThanOrEqual(sorted[i - 1].right - 0.5);
        expect(bar.scroll[0], 'the page does not scroll sideways').toBeLessThanOrEqual(bar.scroll[1]);
        expect(bar.miniScroll[0], 'the bar holds its parts').toBeLessThanOrEqual(bar.miniScroll[1] + 1);

        // they work: previous goes back a song, next on again
        await page.tap('#mini [data-act="prev"]');
        await expect.poll(() => current(page)).toBe(queue[0]);
        await page.tap('#mini [data-act="next"]');
        await expect.poll(() => current(page)).toBe(queue[1]);
      });

      /* the playing bar's link lines take room for a 24px target and its words sit lower (components.css, at no
         specificity): a theme's own rule, or its own --mini-words-drop, replaces each */
      test('a theme can take back the room the link lines of the bar take and the drop of its words', async ({ page }) => {
        await playOnBar(page, design, width);
        const read = () => page.evaluate(() => { const t = document.querySelector('#mini-title'), w = document.querySelector('#mini .mini__text'); return { title: t.getBoundingClientRect().height, drop: parseFloat(getComputedStyle(w).top) }; });
        const own = await read();
        expect(own.title, 'the title line is a 24px target').toBeGreaterThanOrEqual(24);
        await page.addStyleTag({ content: ':root { --mini-words-drop: 0px; } .mini__title { padding-block: 0; }' });
        const taken = await read();
        expect(taken.drop, "a theme's own drop replaces lull's").toBe(0);
        expect(taken.title, "a theme's own padding replaces lull's").toBeLessThan(own.title);
      });

      test('the progress line seeks by touch, and a swipe still skips', async ({ page }) => {
        const queue = await playOnBar(page, design, width);
        const line = await page.evaluate(() => {
          const seek = document.querySelector('#mini .seek[data-seek="player"]'), track = seek.querySelector('.seek__track').getBoundingClientRect();
          const zone = seek.getBoundingClientRect();   // its touch area is its own box
          // where on the bar a touch lands on the line (any key or the song's words in front of it take theirs)
          const x = track.left + track.width * 0.2, ys = [];
          for (let y = 0; y < innerHeight; y++) if (document.elementFromPoint(x, y)?.closest('[data-seek="player"]') === seek) ys.push(y);
          const own = (sel) => { const e = document.querySelector(sel); if (!e) return false; const r = e.getBoundingClientRect(); return document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2)?.closest(sel) === e; };
          return { role: seek.getAttribute('role'), label: seek.getAttribute('aria-label'), hidden: !!seek.closest('[aria-hidden="true"]'),
            hit: parseFloat(getComputedStyle(document.documentElement).getPropertyValue('--hit')), zoneHeight: parseFloat(zone.height),
            ys, track: { left: track.left, width: track.width }, keysOwnTheirTaps: ['#mini [data-act="prev"]', '#mini [data-act="play"]', '#mini [data-act="next"]', '#mini-thumb', '#mini .mini__text'].map(own) };
        });
        expect(line.role, 'the line is a slider').toBe('slider');
        expect(line.hidden, 'the line is not hidden from a screen reader').toBe(false);
        expect(line.zoneHeight, `its touch area is at least --hit (${line.hit}) tall`).toBeGreaterThanOrEqual(line.hit - 0.5);
        expect(line.keysOwnTheirTaps, 'the keys, the cover and the words keep their taps').toEqual([true, true, true, true, true]);
        expect(line.ys.length, 'room to touch the line in').toBeGreaterThanOrEqual(10);
        const y = line.ys[Math.floor(line.ys.length / 2)];
        const at = (f) => ({ x: line.track.left + line.track.width * f, y });
        await drag(page, at(0.2), at(0.7));
        await expect.poll(() => frac(page), 'a drag along the line moves the song').toBeGreaterThan(0.6);
        expect(await frac(page)).toBeLessThan(0.8);
        expect(await current(page), 'a drag along the line is not a swipe').toBe(queue[1]);
        await drag(page, at(0.7), at(0.3));
        await expect.poll(() => frac(page), 'and back').toBeLessThan(0.4);
        expect(await current(page)).toBe(queue[1]);

        // a swipe on the bar's words skips, as before
        const words = await page.evaluate(() => { const r = document.querySelector('#mini .mini__text').getBoundingClientRect(); return { x: r.left + r.width / 2, y: r.top + r.height / 2 }; });
        await drag(page, words, { x: words.x - 110, y: words.y }, 8);
        await expect.poll(() => current(page), 'a swipe left goes on').toBe(queue[2]);
        await drag(page, words, { x: words.x + 110, y: words.y }, 8);
        await expect.poll(() => current(page), 'a swipe right goes back').toBe(queue[1]);
      });
    });
  }
}
