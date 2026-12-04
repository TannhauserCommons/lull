// Where you are shows (the lull screen sweep, kind 1): the Settings section and the Library tab you are on are in view in
// their own list, an open Settings section on a phone is not covered by the section list, the phone's tab bar lights
// More on Playlists (which it has no tab for) and nowhere it didn't before, and Settings refreshing keeps a list the
// listener scrolled where they left it. docs/context/quality.md#ui-gates.

import { expect, test } from '@playwright/test';
import { designs, ids, openScreen } from './lib.mjs';

const phone = { viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true };
const laptop = { viewport: { width: 1180, height: 700 } };

/* how much of the current item of the list `sel` shows, 0 to 1: its box against every ancestor that clips it */
const shown = (sel) => {
  const cur = document.querySelector(`${sel} [aria-current="page"]`);
  if (!cur) return -1;
  const r = cur.getBoundingClientRect();
  let { top, bottom, left, right } = r;
  for (let el = cur.parentElement; el && el !== document.body; el = el.parentElement) {
    const o = getComputedStyle(el);
    if (!/auto|scroll|clip|hidden/.test(o.overflow + o.overflowX + o.overflowY)) continue;
    const c = el.getBoundingClientRect();
    top = Math.max(top, c.top); bottom = Math.min(bottom, c.bottom); left = Math.max(left, c.left); right = Math.min(right, c.right);
  }
  return Math.max(0, bottom - top) * Math.max(0, right - left) / (r.width * r.height);
};

test.describe('on a laptop', () => {
  test.use(laptop);
  for (const design of designs) {
    // the last Settings sections sit below the list's fold at this height: arriving brings the current one into view
    for (const section of ['shortcuts', 'app']) {
      test(`Settings ${section} is in view in its list / ${design}`, async ({ page }) => {
        await openScreen(page, `/settings/${section}`, { design });
        expect(await page.evaluate(shown, '.sys-nav')).toBeGreaterThan(0.99);
      });
    }
    // the tab row is wider than the window here (Starlight's single row): Following and Songs are both in it
    for (const route of ['/following', '/downloads']) {
      test(`the Library tab for ${route} is in view in its row / ${design}`, async ({ page }) => {
        await openScreen(page, route, { design });
        expect(await page.evaluate(shown, '.lib-segs')).toBeGreaterThan(0.99);
      });
    }
  }

  // a refresh (reads settling, an event) remounts Settings: it must not put a list the listener scrolled back on the current item
  test('Settings refreshing keeps the list where the listener scrolled it', async ({ page }) => {
    await openScreen(page, '/settings/app');
    const top = () => page.evaluate(() => document.querySelector('.sys-nav').scrollTop);
    expect(await top(), 'arrived with the current section brought into view').toBeGreaterThan(0);
    await page.evaluate(() => { document.querySelector('.sys-nav').scrollTop = 0; });
    await page.evaluate(() => App.refresh());
    expect(await top()).toBe(0);
  });
});

test.describe('on a phone', () => {
  test.use(phone);
  for (const design of designs) {
    test(`an open Settings section is not covered by the section list / ${design}`, async ({ page }) => {
      await openScreen(page, '/settings/privacy', { design });
      expect(await page.evaluate(() => getComputedStyle(document.querySelector('.sys-nav')).display), 'the section list').toBe('none');
      expect(await page.locator('.sys-detail').isVisible(), 'the section').toBe(true);
    });

    test(`the Library chip for History is in view in its row / ${design}`, async ({ page }) => {
      await openScreen(page, '/history', { design });
      expect(await page.evaluate(shown, '.lib-segs')).toBeGreaterThan(0.99);
    });

    // Playlists is under More: More is the lit tab there; Stats and Settings keep what they had (no tab lit), Library its own
    const lit = (page) => page.evaluate(() => [...document.querySelectorAll('[data-region="tabbar"] [aria-current="page"]')].map((t) => t.dataset.nav));
    for (const [route, tabs] of [['/playlists', ['more']], [`/playlist/${ids.playlist}`, ['more']], ['/library/albums', ['library']], ['/stats', []], ['/settings', []]]) {
      test(`the phone's tab bar lights ${tabs.join() || 'no tab'} on ${route} / ${design}`, async ({ page }) => {
        await openScreen(page, route, { design });
        expect(await lit(page)).toEqual(tabs);
      });
    }
  }
});
