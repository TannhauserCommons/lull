// A song list's columns line up down the page in every design. Every row is its own grid, so a column that sizes itself
// to its row's content (the badge cell was `auto` below 1,240 px) starts each row's album, Saved pill and scrobble tick
// wherever the row's badges ended, and the list zig-zags: a FLAC row and an MP3 row differ by 20 to 45 px. Liked and
// History hold both kinds of file, in the fixture library as in a real one.

import { expect, test } from '@playwright/test';
import { designs, openScreen } from './lib.mjs';

// the cells whose left edge must be one x on every row of a list
const COLUMNS = ['.trow__album', '.trow__badges', '.badge-saved', '.scrobble'];
const WIDTHS = [640, 1000, 1440]; // all below the 1,240 px list width where the badge cell is fixed on its own

const spread = (page) => page.evaluate((columns) => {
  const rows = [...document.querySelectorAll('#view .tlist > .trow')].slice(0, 12);
  const spreadOf = (sel) => {
    const xs = rows.map((r) => r.querySelector(sel)).filter((el) => el && el.getBoundingClientRect().width)
      .map((el) => Math.round(el.getBoundingClientRect().left));
    return xs.length > 1 ? Math.max(...xs) - Math.min(...xs) : 0;
  };
  return { rows: rows.length, spread: Object.fromEntries(columns.map((c) => [c, spreadOf(c)])) };
}, COLUMNS);

for (const width of WIDTHS) {
  test.describe(`${width} px wide`, () => {
    test.use({ viewport: { width, height: 900 } });
    for (const design of designs) {
      for (const route of ['/liked', '/history']) {
        test(`${design}: ${route} columns start at one x on every row`, async ({ page }) => {
          await openScreen(page, route, { design });
          const { rows, spread: s } = await spread(page);
          expect(rows, 'rows').toBeGreaterThan(3);
          expect(s, 'column drift').toEqual(Object.fromEntries(COLUMNS.map((c) => [c, 0])));
        });
      }
    }
  });
}
