import { expect, test as base } from '@playwright/test';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { openScreen, ownHub } from './lib.mjs';

const test = base.extend({
  page: async ({ browser }, use) => {
    const dir = mkdtempSync(join(tmpdir(), 'lull-theme-keyboard-'));
    const hub = await ownHub({ FIXTURE_THEMES: dir });
    const context = await browser.newContext({ baseURL: hub.url, viewport: { width: 1440, height: 900 } });
    try { await use(await context.newPage()); }
    finally { await context.close(); hub.close(); rmSync(dir, { recursive: true, force: true }); }
  },
});

async function editor(page) {
  await openScreen(page, '/settings/appearance', { clock: false });
  await page.getByRole('button', { name: 'Open Theme Studio' }).click();
  await page.getByRole('tab', { name: 'CSS', exact: true }).click();
  return page.getByRole('textbox', { name: 'theme.css' });
}

test('approved Studio keyboard fix preserves CSS while Tab navigates or indents on request', async ({ page }) => {
  const css = await editor(page);
  const mode = page.getByRole('checkbox', { name: 'Use Tab to indent CSS' });
  const draft = ':root {\n  --accent: #663399;\n}';
  await css.fill(draft);
  await css.focus();
  await page.keyboard.press('Shift+Tab');
  await expect(mode).toBeFocused();
  await page.keyboard.press('Tab');
  await expect(css).toBeFocused();
  await page.keyboard.press('Tab');
  await expect(css).not.toBeFocused();
  await expect(css).toHaveValue(draft);

  await mode.check();
  await css.focus();
  await css.evaluate((el) => el.setSelectionRange(0, 0));
  await page.keyboard.press('Tab');
  await expect(css).toHaveValue('  ' + draft);
  await page.keyboard.press('Shift+Tab');
  await expect(css).toHaveValue(draft);
  await page.keyboard.press('Control+m');
  await expect(mode).not.toBeChecked();
  await expect(css).toBeFocused();
  await page.keyboard.press('Tab');
  await expect(css).not.toBeFocused();
  await expect(css).toHaveValue(draft);
  await expect(page.getByRole('dialog', { name: 'theme studio' })).toBeVisible();
  await expect(page).toHaveURL(/#\/settings\/appearance/);

  await css.fill(':root {');
  await css.press('End');
  await page.keyboard.press('Enter');
  await expect(css).toHaveValue(':root {\n  ');
  const saved = page.waitForRequest((r) => r.method() === 'PUT' && /\/api\/themes\/[^/]+\/theme\.css$/.test(r.url()));
  await page.keyboard.press('Control+s');
  expect((await saved).postData()).toBe(':root {\n  ');
});

test('Escape retains its separate sheet dismissal behavior', async ({ page }) => {
  const css = await editor(page);
  await css.focus();
  await page.keyboard.press('Escape');
  await expect(page.getByRole('dialog', { name: 'theme studio' })).toBeHidden();
  await expect(page).toHaveURL(/#\/settings\/appearance/);
});
