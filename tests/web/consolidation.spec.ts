import { expect, test } from './fixtures/auth';

test('settings search finds the canonical CLI destination and back navigation restores overview', async ({ authenticatedPage: page }) => {
  await page.route('**/api/settings/execution-environments', route => route.fulfill({ json: { environments: [], credentials: [], userId: 'test', machine: 'workstation', account: 'owner', legacy: { sandbox: 'required' } } }));
  await page.goto('/settings');
  await page.getByRole('searchbox', { name: 'Find a setting' }).fill('gh');
  await page.getByRole('link', { name: /Environments/ }).filter({ hasNotText: 'CLI tools' }).click();
  await expect(page).toHaveURL(/tab=environments/);
  await page.goBack();
  await page.getByRole('searchbox', { name: 'Find a setting' }).fill('');
  await page.getByRole('link', { name: /^Access / }).click();
  await page.getByRole('link', { name: /^Environments/ }).click();
  await page.getByRole('link', { name: 'Access', exact: true }).click();
  await page.getByRole('link', { name: 'All settings', exact: true }).click();
  await expect(page.getByRole('searchbox', { name: 'Find a setting' })).toHaveValue('');
});
test('mobile Settings selection closes the menu overlay', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto('/');
  await page.getByRole('button', { name: 'Open Octipus launcher' }).click();
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  await launcher.getByRole('searchbox').fill('all settings');
  await launcher.getByRole('link', { name: 'All settings', exact: true }).click();
  await expect(page).toHaveURL(/\/settings$/);
  await expect(launcher).toBeHidden();
  await expect(page.getByRole('searchbox', { name: 'Find a setting' })).toBeVisible();
});
test('settings exposes advanced destinations and preserves direct links', async ({ authenticatedPage: page }) => {
  await page.goto('/settings');
  await page.getByRole('searchbox', { name: 'Find a setting' }).fill('permissions');
  await page.locator('.settings-workspace').getByRole('link', { name: /^Permissions/ }).click();
  await expect(page).toHaveURL(/\/permissions$/);
  await expect(page.getByLabel('Permission action', { exact: true })).toBeVisible();
  await page.goto('/topics');
  await expect(page.getByRole('heading', { name: 'Topic assignments', exact: true })).toBeVisible();
});

test('project discovery keeps partial results and exposes a retry', async ({ authenticatedPage: page }) => {
  await page.route('**/api/workspace', route => route.fulfill({ json: { rootPath: '/projects', additionalPaths: ['/denied'] } }));
  await page.route('**/api/tools/filesystem/tools/list_directory/execute', route => {
    const args = route.request().postDataJSON().args;
    return args.path === '/denied'
      ? route.fulfill({ status: 403, json: { error: 'Directory access denied' } })
      : route.fulfill({ json: { result: { entries: [{ name: 'good-project', isDirectory: true }] } } });
  });
  await page.goto('/chat?new=1');
  await page.getByRole('button', { name: /Development/ }).click();
  await expect(page.getByText('Project list may be incomplete.')).toBeVisible();
  await expect(page.getByRole('button', { name: 'Retry loading projects' })).toBeEnabled();
  await page.getByPlaceholder('Some projects could not be loaded').focus();
  await expect(page.getByText('good-project', { exact: true })).toBeVisible();
});
