import { MODULES } from '../../src/modules';
import { expect, FULLSTACK, test } from './fixtures/auth';
import { json, stubAllDefaults } from './fixtures/api-stubs';

test.describe('desktop page structure', () => {
  test.skip(!!FULLSTACK, 'Uses an installed dashboard and workspace records from the browser fixture');

  test.beforeEach(async ({ authenticatedPage: page }) => {
    await stubAllDefaults(page);
    const modules = MODULES.map(module => ({ ...module, on: true, requiredBy: [] }));
    await page.route('**/api/modules', route => json(route, 200, { enabled: modules.map(module => module.id), modules }));
    await page.setViewportSize({ width: 1440, height: 900 });
  });

  test('keeps installed dashboard parameters when opening beside the current page', async ({ authenticatedPage: page }) => {
    let active = true;
    await page.route('**/api/plugin-ui', route => json(route, 200, {
      pages: [], dashboards: active ? [{ plugin: 'test-plugin', id: 'monthly', title: 'Monthly report' }] : [],
    }));
    await page.route('**/api/plugins/test-plugin/dashboards/monthly', route => json(route, 200, {
      id: 'monthly', title: 'Monthly report', plugin: 'test-plugin', pluginTitle: 'Reporting', widgets: [],
    }));

    await page.goto('/settings?tab=appearance');
    await page.getByLabel('Workspace layout').selectOption('desktop');
    await page.getByRole('button', { name: 'Open Octipus launcher' }).click();
    const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
    await launcher.getByRole('searchbox').fill('Monthly report');
    await launcher.getByRole('button', { name: 'Open Monthly report beside' }).click();
    const dashboard = page.getByRole('region', { name: 'Monthly report pane' });
    await expect(dashboard.getByRole('heading', { name: 'Monthly report' })).toBeVisible();
    await expect(dashboard.getByRole('navigation', { name: 'Page location' })).toContainText('Apps');
    await expect(page).toHaveURL(/\/settings\?tab=appearance$/);
    await page.reload();
    await expect(dashboard.getByRole('heading', { name: 'Monthly report' })).toBeVisible();

    active = false;
    await page.reload();
    await expect(dashboard).toHaveCount(0);
    await expect(page.getByLabel('Workspace layout')).toHaveValue('desktop');
  });

  test('opens the same case through a related contact and preserves the case URL', async ({ authenticatedPage: page }) => {
    const now = '2026-10-22T10:00:00.000Z';
    const contact = { id: 'c1', kind: 'person', name: 'Leah Mills', tags: [], cases: [{ id: 'matter-1', title: 'Contract review', status: 'open' }] };
    const matter = { id: 'matter-1', title: 'Contract review', summary: 'Review the supplier agreement', status: 'open', updatedAt: now, links: [] };
    await page.route('**/api/contacts?**', route => json(route, 200, [contact]));
    await page.route('**/api/contacts/c1', route => json(route, 200, contact));
    await page.route('**/api/cases?**', route => json(route, 200, [matter]));
    await page.route('**/api/cases/matter-1', route => json(route, 200, matter));

    await page.goto('/settings?tab=appearance');
    await page.getByLabel('Workspace layout').selectOption('desktop');
    await page.goto('/contacts?contact=c1');
    await expect(page.getByRole('navigation', { name: 'Page location' })).toContainText('Business');
    await page.getByRole('link', { name: 'Contract review' }).click();
    await expect(page).toHaveURL(/\/cases\?case=matter-1/);
    await expect(page.getByLabel('Summary')).toHaveValue(matter.summary);
    await page.reload();
    await expect(page.getByLabel('Summary')).toHaveValue(matter.summary);
    await page.getByRole('button', { name: 'Close case' }).click();
    await expect(page.getByLabel('Summary')).toHaveCount(0);
  });

  test('does not open a local task from the Activity inbox of a remote space', async ({ authenticatedPage: page }) => {
    await page.addInitScript(() => {
      localStorage.setItem('octipus.activeWorkspace', 'remote-workspace');
      localStorage.setItem('octipus-workspace-layout', JSON.stringify({ state: { layout: 'desktop' }, version: 0 }));
    });
    const now = new Date().toISOString();
    await page.route('**/api/remote-spaces', route => json(route, 200, { remoteSpaces: [{
      id: 'remote-workspace', hostInstanceId: 'host-1', hostBadge: '[B:abcd1234]', hostFingerprint: 'abcd',
      hostUrl: 'https://host.example', spaceId: 'host-space', spaceName: 'Remote studio',
      role: 'editor', memberHandle: 'me', joinedAt: now, leftAt: null, link: 'up',
    }], pendingLeaves: [] }));
    await page.route('**/api/notifications?**', route => json(route, 200, { unreadCount: 1, notifications: [{
      id: 'n1', type: 'task_due', title: 'A task from this installation', body: 'Review the invoice',
      createdAt: now, read: false, metadata: { taskId: 'local-task' },
    }] }));
    await page.goto('/notifications');
    await expect(page.getByRole('button', { name: /Remote studio/ })).toBeVisible();
    const notification = page.getByTestId('notification-row').filter({ hasText: 'A task from this installation' });
    await expect(notification).toBeVisible();
    await expect(notification.getByRole('link', { name: 'open to-do' })).toHaveCount(0);
  });
});
