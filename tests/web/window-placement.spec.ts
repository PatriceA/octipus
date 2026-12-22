import { expect, test } from './fixtures/auth';

test('a full desktop previews which window will move off screen and can cancel the replacement', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.route('**/api/notes/daily?**', route => route.fulfill({ json: { note: null, template: '' } }));
  await page.goto('/today');
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  const launch = page.getByRole('button', { name: 'Open Octipus launcher' });
  await launch.click();
  const search = launcher.getByRole('searchbox');
  await search.fill('appearance');
  await search.press('Enter');
  await expect(page).toHaveURL(/\/settings\?tab=appearance$/);
  async function openBeside(title: string, search = title) {
    await launch.click();
    await launcher.getByRole('searchbox').fill(search);
    await launcher.getByRole('button', { name: `Open ${title} beside`, exact: true }).click();
  }

  for (const title of ['Today', 'To-dos', 'Notes']) await openBeside(title);
  const desks = page.locator('[data-desktop-pane]:visible');
  await expect(desks).toHaveCount(4);
  const undisturbed = await desks.evaluateAll(elements => elements.map(element => element.getBoundingClientRect().toJSON()));

  await openBeside('Mail');
  const placement = page.getByRole('dialog', { name: 'Place Mail' });
  await expect(placement.getByText('Notes will stay open in the window switcher.')).toBeVisible();
  const slot = placement.getByRole('button', { name: 'Row 1, position 1' });
  await slot.focus();
  await expect(page.getByTestId('desktop-snap-preview')).toContainText('Mail');
  await page.keyboard.press('Escape');
  await expect(placement).toBeHidden();
  expect(await desks.evaluateAll(elements => elements.map(element => element.getBoundingClientRect().toJSON()))).toEqual(undisturbed);

  await openBeside('Mail');
  await slot.focus();
  await page.setViewportSize({ width: 390, height: 844 });
  await expect(placement).toBeHidden();
  await page.setViewportSize({ width: 1440, height: 900 });
  await expect(desks).toHaveCount(4);
  await expect(placement).toBeHidden();
  await expect(page.getByTestId('desktop-snap-preview')).toHaveCount(0);

  await openBeside('Mail');
  await slot.focus();
  await page.goBack();
  await expect(page).toHaveURL(/\/today$/);
  await expect(placement).toBeHidden();
  await page.goForward();
  await expect(page).toHaveURL(/\/settings\?tab=appearance$/);
  await expect(placement).toBeHidden();
  await expect(page.getByTestId('desktop-snap-preview')).toHaveCount(0);

  await openBeside('Mail');
  await slot.click();
  await expect(placement).toBeHidden();
  await expect(desks).toHaveCount(4);
  await expect(page.getByRole('region', { name: 'Mail pane' })).toBeVisible();
  await expect(page.getByRole('region', { name: 'Notes pane' })).toBeHidden();
  await page.reload();
  await expect(page.getByRole('region', { name: 'Mail pane' })).toBeVisible();
  await expect(page.getByRole('region', { name: 'Notes pane' })).toBeHidden();

  await page.setViewportSize({ width: 390, height: 844 });
  await page.reload();
  await expect(page.locator('[data-desktop-pane="primary"]')).toBeVisible();
  await expect(desks).toHaveCount(1);
  await expect(page.getByRole('region', { name: 'Mail pane' })).toBeHidden();
});
