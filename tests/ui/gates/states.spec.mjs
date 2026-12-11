// The screens a list or page shows while it waits, when it has nothing, and when its read failed, in the designs that
// drew them wrongly (the screen sweep, kind 6): each state keeps its panel's name, says things once, and keeps its way
// out where a hand reaches it. The hub answers as a state needs: a read held (loading), failed (500) or empty.

import { expect, test } from '@playwright/test';
import { designs, openScreen } from './lib.mjs';

const PHONE = { viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true };

/** The reads whose path matches `read` answer as `how`: 'hold' never, 'fail' with the hub's sentence, or a body. */
async function answering(page, read, how) {
  await page.route('**/api/**', (route) => {
    const url = new URL(route.request().url());
    if (route.request().method() !== 'GET' || !read.test(url.pathname)) return route.fallback();
    if (how === 'hold') return undefined;
    if (how === 'fail') return route.fulfill({ status: 500, contentType: 'application/json', body: JSON.stringify({ error: 'boom', message: 'The hub could not read this just now.' }) });
    return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(how) });
  });
}
/** Where the page window's content may rest: its foot less the room each design keeps there for a fade (as page-evaluated source). */
const restingFoot = () => {
  const v = document.querySelector('#view');
  return v.getBoundingClientRect().bottom - parseFloat(getComputedStyle(v).paddingBottom);
};
const view = (page) => page.locator('#view');
const words = (page, selector) => view(page).locator(selector).allInnerTexts().then((t) => t.map((s) => s.trim().toLowerCase()));

test.describe('a list that loads or fails keeps its panel\'s name', () => {
  // the names the loaded panels carry (library.js): a design that draws a panel's title (Glasshouse's window bar) shows
  // them in every state, so the title never changes under the listener
  const lists = [
    { route: '/library/liked', read: /^\/api\/likes$/, names: ['liked songs'] },
    { route: '/history', read: /^\/api\/history$/, names: ['history'] },
    { route: '/following', read: /^\/api\/follows$/, names: ['artists you follow', 'tags you follow'] },
  ];
  for (const { route, read, names } of lists) {
    for (const how of ['hold', 'fail']) {
      test(`${route} ${how === 'hold' ? 'loading' : 'failed'} / glasshouse`, async ({ page }) => {
        await answering(page, read, how);
        await openScreen(page, route, { design: 'glasshouse' });
        expect(await words(page, '.card-head__title')).toEqual(names);
      });
    }
  }
});

test.describe('stats', () => {
  test.use({ viewport: { width: 1440, height: 900 } });
  for (const design of designs.filter((d) => d !== 'glasshouse')) {
    test(`loading fills the grid across / ${design}`, async ({ page }) => {
      await answering(page, /^\/api\/stats$/, 'hold');
      await openScreen(page, '/stats', { design });
      const { grid, right } = await page.evaluate(() => {
        const g = document.querySelector('.sys-grid').getBoundingClientRect();
        return { grid: g.right, right: Math.max(...[...document.querySelectorAll('.sys-grid .card')].map((c) => c.getBoundingClientRect().right)) };
      });
      expect(right, 'the placeholders reach the grid\'s right edge').toBeGreaterThan(grid - 4);
    });
  }

  test('a failed read is told once', async ({ page }) => {
    await answering(page, /^\/api\/stats$/, 'fail');
    await openScreen(page, '/stats');
    expect((await view(page).innerText()).match(/couldn.t/gi)).toHaveLength(1);
  });
});

test.describe('search finds nothing', () => {
  test.use({ viewport: { width: 1440, height: 900 } });

  // Approved search audit: completed zero searches and partial failures must not suggest sources are still searching.
  test('completed zero search reports both sources and keeps retry', async ({ page }) => {
    await openScreen(page, '/search?q=xqzzp9');
    await expect(view(page)).toContainText('Soulseek found nothing');
    await expect(view(page)).toContainText('Nothing in the catalogs matches xqzzp9');
    await expect(view(page)).toContainText('Soulseek has finished searching too');
    await expect(view(page)).not.toContainText('peers may still share it');
    await expect(view(page).getByRole('button', { name: 'Search again' })).toBeVisible();
  });

  test('partial catalog failure remains visible with zero matches and with results', async ({ page }) => {
    await page.route('**/api/search?*', async (route) => {
      const response = await route.fetch();
      const body = await response.json();
      body.errors = { musicbrainz: 'unavailable' };
      await route.fulfill({ response, json: body });
    });
    await openScreen(page, '/search?q=xqzzp9');
    await expect(view(page)).toContainText('Soulseek found nothing');
    await expect(view(page)).toContainText('Catalog search incomplete');
    await expect(view(page)).toContainText("MusicBrainz didn't answer");
    await expect(view(page).getByRole('button', { name: 'Try again' })).toBeVisible();
    await openScreen(page, '/search?q=velvet');
    await expect(view(page)).toContainText("MusicBrainz didn't answer");
    await expect(view(page).locator('.disc-top, .disc-songs').first()).toBeVisible();
  });

  test('lull draws the centred card, and Soulseek\'s nothing is said once', async ({ page }) => {
    await openScreen(page, '/search?q=zzzqq', { design: 'lull' });
    const card = page.locator('.disc-card > .empty').first();
    const [art, title, box] = await Promise.all(['.empty__art', '.empty__title', null].map((s) => (s ? card.locator(s) : card).boundingBox()));
    expect(art.y + art.height, 'the picture stands above the words').toBeLessThanOrEqual(title.y + 1);
    expect(Math.abs(title.x + title.width / 2 - (box.x + box.width / 2)), 'the words are centred in the card').toBeLessThan(8);
    await expect(view(page)).toContainText('Soulseek found nothing');
    const text = await view(page).innerText();
    expect(text.match(/found nothing/gi)).toHaveLength(1);
    expect(text).not.toMatch(/0 songs and 0 folders/);
  });
});

test.describe('playlists with none', () => {
  test.use({ viewport: { width: 1440, height: 900 } });
  test('New playlist is offered once', async ({ page }) => {
    await answering(page, /^\/api\/playlists$/, { items: [], total: 0, entities: {} });
    await openScreen(page, '/playlists');
    await expect(view(page)).toContainText('No playlists yet');
    await expect(view(page).getByRole('button', { name: 'New playlist' })).toHaveCount(1);
  });
});

test.describe('genres with none', () => {
  test.use({ viewport: { width: 1440, height: 900 } });
  test('lull leaves no caption standing alone', async ({ page }) => {
    await answering(page, /^\/api\/library\/genres$/, { items: [], total: 0, entities: {}, stale: false });
    await openScreen(page, '/library/genres', { design: 'lull' });
    await expect(view(page)).toContainText('No tags yet');
    await expect(view(page).locator('.lib-rule .t-micro')).toHaveCount(0);
  });
});

test.describe('a failed library list on a phone', () => {
  test.use(PHONE);
  for (const design of designs) {
    test(`Try again is on the first screen, uncovered / ${design}`, async ({ page }) => {
      await answering(page, /^\/api\/library\/albums$/, 'fail');
      await openScreen(page, '/library/albums', { design });
      const button = view(page).getByRole('button', { name: 'Try again' });
      await expect(button).toBeVisible();
      const bottom = await button.evaluate((el) => el.getBoundingClientRect().bottom);
      const floor = await page.evaluate(restingFoot);
      expect(bottom, 'the button ends above where the page rests (the fade and the mini player begin there)').toBeLessThanOrEqual(floor);
    });
  }
});

test.describe('a first run on a laptop', () => {
  test.use({ viewport: { width: 1440, height: 900 } });
  for (const design of designs) {
    test(`Build my feed is on the first screen / ${design}`, async ({ page, request }) => {
      const headers = { 'x-fixture-client': `${test.info().testId}:${test.info().repeatEachIndex}` };
      await page.context().setExtraHTTPHeaders(headers);
      await request.post('/__fixture/feed-shape', { data: { shape: 'cold' }, headers });
      await openScreen(page, '/home', { design });
      const build = page.getByRole('button', { name: 'Build my feed' });
      await expect(build).toBeVisible();
      const bottom = await build.evaluate((el) => el.getBoundingClientRect().bottom);
      const floor = await page.evaluate(restingFoot);
      expect(bottom, 'the button ends above where the page rests (the fade begins there)').toBeLessThanOrEqual(floor);
    });
  }
});
