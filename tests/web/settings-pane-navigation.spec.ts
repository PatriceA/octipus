import { test, expect } from './fixtures/auth';
import { json } from './fixtures/api-stubs';

test('links between Settings sections stay in the floating window', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.route('**/api/settings/execution-environments', route => json(route, 200, {
    userId: 'e2e-user-id', machine: 'test', account: 'test', environments: [], credentials: [], legacy: { sandbox: 'off' },
  }));
  await page.goto('/');
  const dock = page.getByRole('navigation', { name: 'Workspace dock' });
  await dock.getByLabel('Pane layout').selectOption('floating');
  await dock.getByRole('button', { name: 'Open Octipus launcher' }).click();
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  await launcher.getByRole('searchbox').fill('Accounts & services');
  await launcher.getByRole('link', { name: 'Accounts & services', exact: true }).click();

  const settings = page.locator('[data-desktop-pane="side"]');
  await expect(settings.getByRole('heading', { name: 'Integrations', exact: true })).toBeVisible();
  const documentStart = await page.evaluate(() => performance.timeOrigin);
  await settings.getByRole('link', { name: 'Environments & Access', exact: true }).click();
  await expect(settings.getByRole('heading', { name: 'Environments & Access', exact: true })).toBeVisible();
  await expect(settings).toHaveAttribute('data-floating', 'true');
  await expect(page).toHaveURL(/\/$/);
  expect(await page.evaluate(() => performance.timeOrigin)).toBe(documentStart);

  await settings.getByRole('button', { name: /^Go back in .* pane$/ }).click();
  await expect(settings.getByRole('heading', { name: 'Integrations', exact: true })).toBeVisible();
  await settings.getByRole('link', { name: 'Workspace folders', exact: true }).click();
  await expect(settings.getByRole('heading', { name: 'Workspace Folders', exact: true })).toBeVisible();
  await expect(page).toHaveURL(/\/$/);
});
