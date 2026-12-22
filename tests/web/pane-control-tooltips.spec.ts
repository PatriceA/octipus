import { expect, FULLSTACK, test } from './fixtures/auth';

test('pane control descriptions appear on hover and can be dismissed', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto('/settings?tab=appearance');
  await page.getByRole('button', { name: 'Open Octipus launcher' }).click();
  await page.getByRole('button', { name: 'Open To-dos beside', exact: true }).click();

  const pane = page.getByRole('region', { name: 'To-dos pane' });
  const control = pane.getByRole('button', { name: 'Open To-dos as full page', exact: true });
  const tooltip = page.getByRole('tooltip');
  await control.hover();
  await expect(tooltip).toBeVisible();
  await expect(tooltip).toHaveText(/open .*full page/i);
  const position = await tooltip.boundingBox();
  expect(position && position.x + position.width).toBeLessThanOrEqual(1440);
  await tooltip.hover();
  await expect(tooltip).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(tooltip).toBeHidden();
  await expect(pane).toBeVisible();
});

test('the Session tools tooltip supports keyboard focus and Escape', async ({ authenticatedPage: page }) => {
  test.skip(!!FULLSTACK, 'Opens a named session from the browser fixture');
  await page.goto('/chat?session=sess-1');
  const control = page.getByRole('button', { name: 'Session tools', exact: true });
  await expect(control).toBeVisible();

  await page.keyboard.press('Tab');
  await control.focus();
  const tooltip = page.getByRole('tooltip');
  await expect(tooltip).toHaveText('Session tools');
  await page.keyboard.press('Escape');
  await expect(tooltip).toBeHidden();
  await expect(control).toBeFocused();
  await page.keyboard.press('Enter');
  await expect(page.getByRole('dialog', { name: 'Session tools' })).toBeVisible();
  await expect(tooltip).toBeHidden();
});
