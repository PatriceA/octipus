import { json } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';

test('a failed host setup check provides recovery without installation instructions', async ({ unauthenticatedPage: page }) => {
  await page.route('**/api/settings/setup-status', (route) => route.abort());
  await page.goto('/setup');
  await expect(page.getByRole('heading', { name: 'Host setup status unavailable' })).toBeVisible();
  await expect(page.getByRole('alert')).toContainText('contact the person who runs this installation');
  await expect(page.getByText('octi setup')).toHaveCount(0);
  await expect(page.getByRole('link', { name: /secrets/i })).toHaveCount(0);
  await page.route('**/api/settings/setup-status', (route) => json(route, 200, { setupComplete: false }));
  await page.getByRole('button', { name: 'Check again' }).click();
  await expect(page.getByRole('heading', { name: 'Host setup is incomplete' })).toBeVisible();
  await expect(page.getByText('octi setup')).toBeVisible();
});

test('a malformed setup status does not establish that the host needs setup', async ({ unauthenticatedPage: page }) => {
  await page.route('**/api/settings/setup-status', (route) => json(route, 200, { setupComplete: 'true' }));
  await page.goto('/setup');
  await expect(page.getByRole('heading', { name: 'Host setup status unavailable' })).toBeVisible();
  await expect(page.getByText('octi setup')).toHaveCount(0);
});

test('a configured host sends signed-in users to their Desktop', async ({ authenticatedPage: page }) => {
  await page.route('**/api/settings/setup-status', (route) => json(route, 200, { setupComplete: true }));
  await page.goto('/setup');
  await expect(page).toHaveURL(/\/$/);
  await expect(page.getByRole('heading', { name: /Good .*e2etest/ })).toBeVisible();
});
