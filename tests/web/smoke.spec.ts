import { expect, expectNoConsoleErrors, test } from './fixtures/auth';

test.describe('smoke — page load + nav', () => {
  test('landing / dashboard renders', async ({ authenticatedPage: page, consoleErrors }) => {
    await page.goto('/');
    await page.waitForLoadState('networkidle');
    await expect(page).toHaveTitle(/Octipus/);
    await expect(page.getByRole('button', { name: 'Open Octipus launcher' })).toBeVisible();
    expectNoConsoleErrors(consoleErrors);
  });

  for (const [title, href] of [
    ['Available models & providers', '/models'],
    ['Knowledge', '/knowledge'], ['Skills', '/skills'], ['All settings', '/settings'],
  ] as const) {
    test(`launcher opens ${title}`, async ({ authenticatedPage: page }) => {
      await page.goto('/');
      await page.getByRole('button', { name: 'Open Octipus launcher' }).click();
      const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
      await launcher.getByRole('searchbox').fill(title);
      await launcher.getByRole('link', { name: title, exact: true }).click();
      await expect(page).toHaveURL(url => url.pathname === href);
    });
  }

  test('launcher opens a saved session as a conversation pane', async ({ authenticatedPage: page }) => {
    await page.goto('/');
    await page.getByRole('button', { name: 'Open Octipus launcher' }).click();
    const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
    await launcher.getByRole('searchbox').fill('Sessions');
    await launcher.getByRole('link', { name: 'Sessions', exact: true }).click();
    await launcher.getByRole('button', { name: /^Open conversation First chat/ }).click();
    await expect(page.getByRole('region', { name: 'First chat pane' }).getByRole('heading', { name: 'First chat' })).toBeVisible();
  });

  test('direct route: /mcp loads', async ({ authenticatedPage: page, consoleErrors }) => {
    await page.goto('/mcp');
    await page.waitForLoadState('networkidle');
    await expect(page).toHaveURL(/\/mcp/);
    expectNoConsoleErrors(consoleErrors);
  });

  test('direct route: /pipelines loads', async ({ authenticatedPage: page, consoleErrors }) => {
    await page.goto('/pipelines');
    await page.waitForLoadState('networkidle');
    await expect(page).toHaveURL(/\/pipelines/);
    expectNoConsoleErrors(consoleErrors);
  });
});
