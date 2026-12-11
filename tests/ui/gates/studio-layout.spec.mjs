// The approved Theme Studio overlap fix keeps the editor and both previews separate at constrained sizes.
import { expect, test } from '@playwright/test';
import { cpSync, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { openScreen, ownHub } from './lib.mjs';

let hub, dir;
test.beforeAll(async () => {
  dir = mkdtempSync(join(tmpdir(), 'lull-studio-layout-'));
  cpSync(new URL('../fixtures/themes/paper-moon', import.meta.url), join(dir, 'paper-moon'), { recursive: true });
  hub = await ownHub({ FIXTURE_THEMES: dir });
});
test.afterAll(() => { hub?.close(); rmSync(dir, { recursive: true, force: true }); });

for (const size of [{ name: 'phone', width: 390, height: 844 }, { name: 'windows', width: 480, height: 600 }, { name: 'wide', width: 1440, height: 900 }]) {
  for (const theme of ['built-in', 'custom']) {
    test(`${size.name} ${theme}: editor and live previews remain separate and usable`, async ({ browser }) => {
      const context = await browser.newContext({ baseURL: hub.url, viewport: { width: size.width, height: size.height }, serviceWorkers: 'block' });
      try {
        if (size.name === 'windows') {
          await context.addInitScript({ path: new URL('./desktop-bridge.js', import.meta.url).pathname.replace(/^\/(\w:)/, '$1') });
          await context.addInitScript(() => { window.__LULL_DESKTOP__ = true; });
        }
        const page = await context.newPage();
        await openScreen(page, '/settings/appearance', { theme: size.name === 'windows' ? 'night' : 'day', clock: false });
        await page.evaluate(() => App.setPref('textSize', 125));
        if (theme === 'custom') await page.locator('[data-act="theme-edit"][data-id="paper-moon"]').click();
        else await page.getByRole('button', { name: 'Open Theme Studio' }).click();
        const side = page.locator('.studio__side');
        const stage = page.locator('.studio__stage');
        await expect(side.locator('[data-studio="name"]')).toBeVisible();
        await expect(stage.locator('iframe')).toHaveCount(2);
        await expect(page.locator('.studio')).toHaveCSS('display', 'grid');
        if (process.env.STUDIO_EVIDENCE) await page.screenshot({ path: join(process.env.STUDIO_EVIDENCE, `${size.name}-${theme}.png`) });
        const { a, b } = await page.evaluate(() => {
          const box = (selector) => { const { x, y, width, height } = document.querySelector(selector).getBoundingClientRect(); return { x, y, width, height }; };
          return { a: box('.studio__side'), b: box('.studio__stage') };
        });
        expect(a && b, 'both regions have a box').toBeTruthy();
        if (size.name === 'wide') expect(a.x + a.width).toBeLessThanOrEqual(b.x);
        else expect(a.y + a.height).toBeLessThanOrEqual(b.y);
        for (const selector of ['[data-studio="name"]', '[data-studio="extends"]', '[data-studio-seg="shell"] [data-value="dock"]', '[data-studio-seg="modes"] [data-value="day,night"]', '[data-studio="description"]']) {
          const control = side.locator(selector);
          await control.scrollIntoViewIfNeeded();
          const region = await side.boundingBox(), box = await control.boundingBox();
          expect(box.x, `${selector} is not clipped on the left`).toBeGreaterThanOrEqual(region.x);
          expect(box.x + box.width, `${selector} is not clipped on the right`).toBeLessThanOrEqual(region.x + region.width);
          await control.click({ timeout: 5000 });
          if (selector === '[data-studio="description"]' && process.env.STUDIO_EVIDENCE) await page.screenshot({ path: join(process.env.STUDIO_EVIDENCE, `${size.name}-${theme}-fields.png`) });
        }
        await side.locator('[data-studio-tab="css"]').click();
        await expect(side.locator('[data-studio="css"]')).toBeVisible();
        for (const mode of ['day', 'night']) await expect(stage.locator(`[data-studio-frame="${mode}"]`)).toBeAttached();
        for (const mode of ['phone', 'desktop']) {
          await stage.locator(`[data-studio-seg="size"] [data-value="${mode}"]`).click({ timeout: 5000 });
          await expect(stage.locator(`[data-studio-seg="size"] [data-value="${mode}"]`)).toHaveAttribute('aria-checked', 'true');
        }
      } finally { await context.close(); }
    });
  }
}
