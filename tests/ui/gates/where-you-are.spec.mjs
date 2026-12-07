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

// Petal fades its page's foot; Settings' list sticks to that foot wherever its container is 640 px or wider, so its last
// section must end above the fade (--pt-foot), not under it, at the widths where the list is beside its section
for (const width of [1180, 1000]) {
  test.describe(`Petal at ${width} px`, () => {
    test.use({ viewport: { width, height: 700 } });
    for (const section of ['shortcuts', 'app']) {
      test(`Settings ${section} is clear of the page fade`, async ({ page }) => {
        await openScreen(page, `/settings/${section}`, { design: 'petal' });
        const gap = await page.evaluate(() => {
          const main = document.querySelector('.main').getBoundingClientRect(), foot = parseFloat(getComputedStyle(document.querySelector('.main'), '::after').height);
          return main.bottom - foot - document.querySelector('.sys-nav [aria-current="page"]').getBoundingClientRect().bottom;
        });
        expect(gap, 'px between the current section and the fade').toBeGreaterThanOrEqual(0);
      });
    }
  });
}

// Starlight's Library tab row scrolls on a laptop. With motion allowed and scroll timelines available, a chevron is drawn at
// each edge that has tabs past it; with reduced motion (or no timelines) no chevron is drawn and the overflowing row shows
// a scrollbar instead, which a row that fits never has
test.describe('Starlight tab row', () => {
  test.use(laptop);
  const cue = (page) => page.evaluate(() => {
    const row = document.querySelector('.lib-segs'), ul = row.querySelector('ul');
    const chevron = (pseudo) => {
      const c = getComputedStyle(row, pseudo);
      return c.display !== 'none' && c.content !== 'none' && +c.opacity > 0 && parseFloat(c.width) > 0;
    };
    return {
      overflows: ul.scrollWidth > ul.clientWidth + 1, left: chevron('::before'), right: chevron('::after'),
      // headless Chromium hides scrollbars (no room taken), so what the row asks for is read, not its measured size
      scrollbar: getComputedStyle(ul).scrollbarWidth !== 'none',
      sidewaysOnly: getComputedStyle(ul).overflowY === 'hidden',
    };
  });
  test('a row scrolled to its start draws only its end chevron', async ({ page }) => {
    await openScreen(page, '/library/albums', { design: 'starlight' });
    const c = await cue(page);
    expect(c.overflows, 'the row is wider than this window').toBe(true);
    expect(c.right, 'a chevron for more tabs to the right').toBe(true);
    expect(c.left, 'none for the left').toBe(false);
    expect(c.scrollbar, 'no scrollbar beside the chevrons').toBe(false);
  });
  test('a row scrolled to the current tab at its end draws only its start chevron', async ({ page }) => {
    await openScreen(page, '/downloads', { design: 'starlight' });
    const c = await cue(page);
    expect(c.left, 'a chevron for more tabs to the left').toBe(true);
    expect(c.right, 'none for the right').toBe(false);
  });
  test('with reduced motion an overflowing row shows a scrollbar and no chevron', async ({ page }) => {
    await page.emulateMedia({ reducedMotion: 'reduce' });
    await openScreen(page, '/library/albums', { design: 'starlight' });
    const c = await cue(page);
    expect(c.overflows, 'the row is wider than this window').toBe(true);
    expect(c.scrollbar, 'the row asks for a scrollbar, drawn only while it overflows').toBe(true);
    expect([c.left, c.right], 'no chevron').toEqual([false, false]);
  });
  // a browser without scroll timelines: the same sheet with the feature test failing, motion allowed
  test('without scroll timelines an overflowing row shows a scrollbar and no chevron', async ({ page }) => {
    await page.route('**/designs/starlight/theme.css*', async (route) => {
      const res = await route.fetch(), css = await res.text();
      const cut = css.replaceAll('@supports (animation-timeline: scroll())', '@supports (animation-timeline-unsupported: scroll())');
      expect(cut, 'the sheet gates its chevrons on scroll timelines').not.toBe(css);
      await route.fulfill({ response: res, body: cut });
    });
    await openScreen(page, '/library/albums', { design: 'starlight' });
    expect(await page.evaluate(() => matchMedia('(prefers-reduced-motion: reduce)').matches), 'motion is allowed').toBe(false);
    const c = await cue(page);
    expect(c.overflows, 'the row is wider than this window').toBe(true);
    expect(c.scrollbar, 'the row asks for a scrollbar').toBe(true);
    expect(c.sidewaysOnly, 'the row scrolls sideways only, never up and down').toBe(true);
    expect([c.left, c.right], 'no chevron').toEqual([false, false]);
  });
  // the desktop app's lighter look stops animations too (web/desktop/desktop.css) and must reach the same fallback
  test('in the desktop lighter look an overflowing row shows a scrollbar and no chevron', async ({ page }) => {
    await openScreen(page, '/library/albums', { design: 'starlight' });
    await page.evaluate(() => { document.documentElement.dataset.graphics = 'light'; });
    const c = await cue(page);
    expect(c.scrollbar, 'the row asks for a scrollbar').toBe(true);
    expect([c.left, c.right], 'no chevron').toEqual([false, false]);
  });
  test('with reduced motion a row that fits has nothing to scroll and draws no chevron', async ({ page }) => {
    await page.emulateMedia({ reducedMotion: 'reduce' });
    await page.setViewportSize({ width: 2400, height: 700 });
    await openScreen(page, '/library/albums', { design: 'starlight' });
    const c = await cue(page);
    expect(c.overflows, 'the row fits').toBe(false);
    expect([c.left, c.right], 'no chevron').toEqual([false, false]);
  });

  // the view's height is measured once, a frame after the first visit; a later resize must not bring the section back
  test('a resize after arriving leaves the list where the listener scrolled it', async ({ page }) => {
    await openScreen(page, '/settings/app');
    await page.evaluate(() => { location.hash = '#/home'; });
    await page.waitForFunction(() => !document.querySelector('.sys-nav'));
    await page.evaluate(() => { location.hash = '#/settings/app'; });
    await page.waitForFunction(() => document.querySelector('.sys-nav [aria-current="page"]'));
    await page.evaluate(() => { document.querySelector('.sys-nav').scrollTop = 0; });
    const measured = await page.evaluate(() => document.querySelector('#view').style.getPropertyValue('--view-h'));
    await page.setViewportSize({ width: 1180, height: 640 });
    await page.waitForFunction((was) => document.querySelector('#view').style.getPropertyValue('--view-h') !== was, measured);
    expect(await page.evaluate(() => document.querySelector('.sys-nav').scrollTop)).toBe(0);
  });
});

// Back in the header at every width (LUL2-76): a page below a section has it on a laptop too, where only the browser's own
// button and the app's keys led back before.
test.describe('Back on a laptop', () => {
  test.use(laptop);
  for (const design of designs) {
    test(`an album opened from search returns to the search / ${design}`, async ({ page }) => {
      await openScreen(page, '/search?q=a', { design });
      await page.evaluate((id) => { location.hash = `#/album/${id}`; }, ids.album);
      await expect(page.locator('.app')).toHaveAttribute('data-back', '');
      await expect(page.locator('.header__back'), 'Back, in the header').toBeVisible();
      await page.locator('.header__back').click();
      await page.waitForFunction(() => location.hash.startsWith('#/search'));
      await expect(page.locator('.header__back'), 'no Back on the search page itself').toBeHidden();
    });

    test(`Liked songs and an open Settings section have Back, their section lists do not / ${design}`, async ({ page }) => {
      for (const [route, has] of [['/liked', true], ['/settings/privacy', true], ['/settings', false], ['/library/albums', false]]) {
        await openScreen(page, route, { design });
        await expect(page.locator('.header__back'), route).toBeVisible({ visible: has });
      }
    });
  }
});

test.describe('on a phone', () => {
  test.use(phone);
  for (const design of designs) {
    test(`an open Settings section is not covered by the section list / ${design}`, async ({ page }) => {
      await openScreen(page, '/settings/privacy', { design });
      expect(await page.evaluate(() => getComputedStyle(document.querySelector('.sys-nav')).display), 'the section list').toBe('none');
      expect(await page.locator('.sys-detail').isVisible(), 'the section').toBe(true);
    });

    test(`Back returns from a section to the section list, whose sections open / ${design}`, async ({ page }) => {
      await openScreen(page, '/settings/privacy', { design });
      await page.locator('.header__back').click();
      // the hash changes before the screen is drawn again: wait for the list, not the address
      await expect(page.locator('.sys-nav'), 'the section list').toBeVisible();
      await expect(page.locator('.sys-detail'), 'no section open').toBeHidden();
      await page.locator('.sys-nav a').first().click();
      await page.waitForFunction(() => /^#\/settings\/./.test(location.hash));
      await expect(page.locator('.sys-detail'), 'the section opened from the list').toBeVisible();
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
