import { test, expect } from './fixtures/auth';
import { stubAllDefaults, json } from './fixtures/api-stubs';

const rows = [
  {
    id: 'n1', type: 'agent_complete', title: 'Agent "coding" completed', body: 'Wrote the migration.',
    metadata: { workerId: 'w-1', role: 'coding' }, read: false, createdAt: new Date().toISOString(),
  },
  {
    id: 'n2', type: 'pipeline_error', title: 'Pipeline "Bug Fix" failed', body: 'Failed at stage "Verify"',
    metadata: { pipelineId: 'p-1' }, read: false, createdAt: new Date(Date.now() - 3600_000).toISOString(),
  },
  {
    id: 'n3', type: 'approval_required', title: 'Approval Required', body: 'Delete the branch?',
    metadata: { requestId: 'r-1' }, read: true, createdAt: new Date(Date.now() - 86400_000).toISOString(),
  },
];

test.describe('notifications inbox', () => {
  test.beforeEach(async ({ authenticatedPage: page }) => {
    await stubAllDefaults(page);
    // The page refetches after every mark-read, so the stub keeps the read
    // state like the server does; a fresh copy per test keeps tests apart.
    const state = rows.map((r) => ({ ...r }));
    // Playwright matches routes newest-first: the list stub goes FIRST so the
    // two POST stubs below take precedence over it.
    await page.route('**/api/notifications**', (route) => {
      const url = new URL(route.request().url());
      const unread = url.searchParams.get('unread') === '1';
      const type = url.searchParams.get('type');
      const list = state.filter((r) => (!unread || !r.read) && (!type || r.type.startsWith(type)));
      return json(route, 200, { notifications: list, unreadCount: state.filter((r) => !r.read).length });
    });
    await page.route('**/api/notifications/*/read', (route) => {
      const id = new URL(route.request().url()).pathname.split('/').at(-2);
      for (const r of state) if (r.id === id) r.read = true;
      return json(route, 200, { success: true });
    });
    await page.route('**/api/notifications/read-all', (route) => {
      for (const r of state) r.read = true;
      return json(route, 200, { success: true });
    });
  });

  test('shows unread by default, with links to what happened', async ({ authenticatedPage: page }) => {
    await page.goto('/notifications');
    await expect(page.getByText('Agent "coding" completed')).toBeVisible();
    await expect(page.getByText('Pipeline "Bug Fix" failed')).toBeVisible();
    // Read rows are hidden under the default "unread" filter.
    await expect(page.getByText('Approval Required')).toHaveCount(0);
    await expect(page.getByRole('link', { name: /open agent/ })).toHaveAttribute('href', '/agents/view?id=w-1');
  });

  test('"all" reveals read rows; marking one read removes it from unread', async ({ authenticatedPage: page }) => {
    await page.goto('/notifications');
    await page.getByRole('button', { name: /^all$/ }).click();
    await expect(page.getByText('Approval Required')).toBeVisible();
    // The type tabs filter server-side: only the matching row is requested.
    const approvalsReq = page.waitForRequest((req) => req.url().includes('/api/notifications?') && req.url().includes('type=approval'));
    await page.getByRole('button', { name: /^approvals$/ }).click();
    await approvalsReq;
    await expect(page.getByText('Agent "coding" completed')).toHaveCount(0);
    await expect(page.getByText('Approval Required')).toBeVisible();

    await page.getByRole('button', { name: /^unread/ }).click();
    const marked = page.waitForRequest((req) => req.url().includes('/api/notifications/n1/read') && req.method() === 'POST');
    await page.locator('[data-testid="notification-row"]', { hasText: 'Agent "coding" completed' }).getByRole('button', { name: /mark read/ }).click();
    await marked;
    await expect(page.getByText('Agent "coding" completed')).toHaveCount(0);
  });

  test('a 200 that says success:false is surfaced, not swallowed', async ({ authenticatedPage: page }) => {
    await page.route('**/api/notifications/*/read', (route) => json(route, 200, { success: false }));
    await page.goto('/notifications');
    await page.locator('[data-testid="notification-row"]', { hasText: 'Agent "coding" completed' }).getByRole('button', { name: /mark read/ }).click();
    await expect(page.getByText('Notification not found')).toBeVisible();
  });

  test('mark all read empties the unread view', async ({ authenticatedPage: page }) => {
    await page.goto('/notifications');
    const all = page.waitForRequest((req) => req.url().includes('/api/notifications/read-all'));
    await page.getByRole('button', { name: /mark all read/ }).click();
    await all;
    await expect(page.getByText(/caught up/)).toBeVisible();
  });

  test('a narrow Activity list keeps the selected filter when an older page finishes', async ({ authenticatedPage: page }) => {
    await page.setViewportSize({ width: 390, height: 844 });
    let release!: () => void;
    const held = new Promise<void>(resolve => { release = resolve; });
    await page.route('**/api/notifications?**', async route => {
      const { searchParams } = new URL(route.request().url());
      if (searchParams.get('type') === 'approval') {
        return json(route, 200, { notifications: [rows[2]], unreadCount: 50 });
      }
      if (searchParams.get('offset') === '50') {
        await held;
        return json(route, 200, { notifications: [{ ...rows[0], id: 'old', title: 'Older result for Unread' }], unreadCount: 50 });
      }
      return json(route, 200, { notifications: Array.from({ length: 50 }, (_, index) => ({
        ...rows[0], id: `page-${index}`, title: `Notification-${index}-${'trackingreference'.repeat(7)}`,
      })), unreadCount: 50 });
    });
    await page.goto('/notifications');
    const inbox = page.getByRole('main', { name: 'Page content' });
    await expect(inbox.getByTestId('notification-row')).toHaveCount(50);
    await expect.poll(() => inbox.evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);
    const older = page.waitForRequest(request => new URL(request.url()).searchParams.get('offset') === '50');
    await page.getByRole('button', { name: /load older/ }).click();
    await older;
    await page.getByRole('button', { name: 'approvals', exact: true }).click();
    await expect(inbox.getByText('Approval Required')).toBeVisible();
    const oldResponse = page.waitForResponse(response => new URL(response.url()).searchParams.get('offset') === '50');
    release();
    await oldResponse;
    await expect(inbox.getByTestId('notification-row')).toHaveCount(1);
  });

  test('desktop Activity links to the pipeline run and marks the row read', async ({ authenticatedPage: page }) => {
    await page.goto('/notifications');
    await expect(page.getByRole('heading', { name: 'Activity' })).toBeVisible();
    const pipeline = page.getByRole('link', { name: /open pipeline run/ });
    await expect(pipeline).toHaveAttribute('href', '/pipelines?pipeline=p-1');
    const read = page.waitForRequest(request => request.url().endsWith('/api/notifications/n2/read') && request.method() === 'POST');
    await pipeline.click();
    await read;
    await expect(page).toHaveURL(/\/pipelines\?pipeline=p-1$/);
  });

  test('the launcher opens Activity', async ({ authenticatedPage: page }) => {
    await page.goto('/');
    await page.getByRole('button', { name: 'Open Octipus launcher' }).click();
    const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
    await launcher.getByRole('searchbox').fill('Activity');
    await launcher.getByRole('link', { name: 'Activity', exact: true }).click();
    await expect(page).toHaveURL(/\/notifications$/);
  });
});
