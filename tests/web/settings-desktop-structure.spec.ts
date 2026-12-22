import { MODULES } from '../../src/modules';
import { expect, FULLSTACK, STUB_USER, test } from './fixtures/auth';
import { json } from './fixtures/api-stubs';

test.describe('desktop settings and administration', () => {
  test.skip(!!FULLSTACK, 'Exercises role, module and plugin combinations with browser fixtures');

  test('browses one category at a time and searches directly to a scoped setting', async ({ authenticatedPage: page }) => {
    await page.goto('/settings');
    const body = page.locator('.settings-workspace');
    const categories = body.getByRole('navigation', { name: 'Categories' });
    await expect(categories.getByRole('link')).toHaveCount(6);
    await expect(body.getByRole('link', { name: /^Mailboxes/ })).toHaveCount(0);
    await categories.getByRole('link', { name: /^Connections/ }).click();
    await expect(page).toHaveURL(/\/settings\?group=connections$/);
    await expect(body.getByRole('heading', { name: 'Connections' })).toBeVisible();
    await expect(body.getByRole('link', { name: /^Mailboxes/ })).toBeVisible();
    await expect(body.getByRole('link', { name: /^Appearance/ })).toHaveCount(0);

    await body.getByRole('searchbox').fill('theme');
    await body.getByRole('link', { name: /^Appearance/ }).click();
    await expect(page).toHaveURL(/\/settings\?tab=appearance$/);
    await expect(body.getByText('Device', { exact: true })).toBeVisible();
    await expect(body.getByLabel('Session list density')).toHaveValue('comfortable');
    await expect(body.getByLabel('Workspace layout')).toHaveCount(0);
    await page.goBack();
    await expect(page).toHaveURL(/\/settings\?group=connections$/);
  });

  test('an admin can reach the live session limit from Settings search', async ({ authenticatedPage: page }) => {
    await page.route('**/api/settings', route => json(route, 200, { settings: { agent: [
      { key: 'agent.maxTokenBudget', category: 'agent', valueType: 'number', value: 0, defaultValue: 10000000, isSecret: false, description: 'Session limit' },
    ] } }));
    await page.goto('/settings');
    await page.getByRole('searchbox', { name: 'Find a setting' }).fill('session token budget');
    await page.getByRole('link', { name: /^Session token budget/ }).click();
    await expect(page.getByRole('spinbutton')).toHaveValue('0');
    await expect(page.getByText(/Zero means unlimited/)).toBeVisible();
    await page.getByRole('link', { name: 'Usage & features', exact: true }).click();
    await expect(page).toHaveURL(/settings\?group=usage$/);
  });

  test('searches nested administration and legacy settings URLs', async ({ authenticatedPage: page }) => {
    await page.route('**/api/admin/orgs', route => json(route, 200, { orgs: [{ id: 'org-1', name: 'Research' }] }));
    await page.route('**/api/admin/orgs/org-1/sso', route => json(route, 200, {
      orgId: 'org-1', samlEnabled: false, samlEntityId: null, samlSsoUrl: null, samlX509Cert: null,
      samlAttributeMap: {}, scimEnabled: false, scimTokenVaultRef: null,
    }));
    await page.goto('/admin?group=people');
    const body = page.locator('.admin-workspace');
    await body.getByRole('link', { name: /^Single sign-on/ }).click();
    await body.getByRole('link', { name: 'Research', exact: true }).click();
    await expect(page).toHaveURL(/\/admin\/orgs\/sso\?id=org-1$/);
    await expect(body.getByRole('heading', { name: 'sso + scim' })).toBeVisible();
    await page.goto('/admin?group=people');
    await expect(body.getByRole('link', { name: /^Plugin updates/ })).toHaveCount(0);
    await body.getByRole('searchbox').fill('advanced configuration');
    await body.getByRole('link', { name: /^Advanced configuration/ }).click();
    await expect(page).toHaveURL(/\/settings\?tab=configuration$/);
    await page.getByRole('link', { name: 'System administration', exact: true }).click();
    await expect(page).toHaveURL(/\/admin\?group=system$/);

    await body.getByRole('searchbox').fill('compare results');
    await body.getByRole('link', { name: /^Compare results/ }).click();
    await expect(page).toHaveURL(/\/eval\/compare$/);
    await expect(page.getByRole('heading', { name: 'Compare results', exact: true })).toBeVisible();
  });

  test('keeps installation controls and disabled modules out of member search', async ({ authenticatedPage: page }) => {
    await page.route('**/api/auth/me', route => json(route, 200, { ...STUB_USER, isAdmin: false }));
    const modules = MODULES.map(module => ({ ...module, requiredBy: [], on: module.id !== 'mail' }));
    await page.route('**/api/modules', route => json(route, 200, {
      modules, enabled: modules.filter(module => module.on).map(module => module.id), capabilities: [],
    }));
    await page.route('**/api/email/index', route => json(route, 200, { enabled: true, mailboxes: [] }));
    const reads: string[] = [];
    page.on('request', request => {
      const { pathname } = new URL(request.url());
      if (pathname.startsWith('/api/mcp') || pathname === '/api/settings/cli-tools') reads.push(pathname);
    });

    await page.goto('/settings?group=connections');
    const body = page.locator('.settings-workspace');
    await expect(body.getByRole('link', { name: 'Administration' })).toHaveCount(0);
    for (const search of ['smtp', 'MCP servers', 'CLI tools']) {
      await body.getByRole('searchbox').fill(search);
      await expect(body.getByText('No matches found.')).toBeVisible();
    }
    await body.getByRole('searchbox').fill('accounts services');
    await body.getByRole('link', { name: /^Accounts & services/ }).click();
    await expect(page.getByRole('region', { name: 'Local mail index' })).toBeVisible();

    await page.goto('/settings?tab=cli-tools');
    await expect(body.getByText(/This section is unavailable/)).toBeVisible();
    await page.goto('/mcp');
    await expect(page.getByText('Only installation administrators can manage external tool servers.')).toBeVisible();
    expect(reads).toEqual([]);
  });

  test('lists plugin-managed and standalone MCP servers with their own controls', async ({ authenticatedPage: page }) => {
    await page.route('**/api/plugin-packages', route => json(route, 200, [{
      name: 'calendar-plugin', version: '1.2.0', enabled: true, connected: false,
      problem: 'Connection unavailable', manifest: { title: 'Calendar plugin', server: { command: 'calendar' } },
    }, {
      name: 'web-only-plugin', version: '1.2.0', enabled: true, connected: false,
      problem: null, manifest: { title: 'Page extension' },
    }]));
    await page.goto('/mcp');
    await expect(page.getByRole('heading', { name: 'MCP servers' })).toBeVisible();
    await expect(page.getByRole('heading', { name: 'filesystem' })).toBeVisible();
    const plugin = page.locator('article').filter({ has: page.getByRole('heading', { name: 'Calendar plugin' }) });
    await expect(plugin.getByText('Needs attention')).toBeVisible();
    await expect(plugin.getByRole('link', { name: 'Manage plugin packages' })).toHaveAttribute('href', '/admin/plugins');
    await expect(plugin.getByRole('button')).toHaveCount(0);
    await expect(page.getByRole('heading', { name: 'Page extension' })).toHaveCount(0);
  });
});
