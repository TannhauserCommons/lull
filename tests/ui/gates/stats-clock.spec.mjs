import { expect, test } from '@playwright/test';
import { openScreen } from './lib.mjs';

test('approved Listening Clock breakdown exposes the chart values by keyboard for each period', async ({ page }) => {
  await openScreen(page, '/stats', { design: 'skydeck' });
  for (const [period, label, phrase] of [['7d', '7 days', 'in the last 7 days'], ['30d', '30 days', 'in the last 30 days']]) {
    if (period !== '7d') await page.getByRole('tab', { name: label }).click();
    const response = await page.request.get(`/api/stats?period=${period}&tz=0`);
    const { clock } = await response.json();
    const summary = page.locator('summary').filter({ hasText: 'Hourly breakdown' });
    await summary.focus();
    await page.keyboard.press('Shift+Tab');
    await page.keyboard.press('Tab');
    await expect(summary).toBeFocused();
    await page.keyboard.press('Enter');
    const table = page.getByRole('table', { name: `Listening by local hour ${phrase}` });
    await expect(table).toBeVisible();
    const cells = page.locator('.sys-heat > .sys-heat__cell');
    const rows = table.locator('tbody tr');
    await expect(rows).toHaveCount(24);
    const total = clock.reduce((sum, value) => sum + value, 0);
    for (let h = 0; h < 24; h++) {
      const hour = `${String(h).padStart(2, '0')}:00`;
      const fraction = total ? clock[h] / total : 0;
      const value = fraction && fraction < .005 ? 'under 1%' : `${Math.round(fraction * 100)}%`;
      await expect(rows.nth(h).getByRole('rowheader', { name: hour })).toBeVisible();
      await expect(rows.nth(h).getByRole('cell', { name: value, exact: true })).toBeVisible();
      await expect(cells.nth(h)).toHaveAttribute('data-tip', `${hour}: ${value} of your plays`);
    }
    await page.keyboard.press('Enter');
    await expect(table).toBeHidden();
  }
});
