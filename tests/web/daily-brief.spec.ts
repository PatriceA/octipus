import { test, expect } from './fixtures/auth';
import { stubAllDefaults, json } from './fixtures/api-stubs';

const HOUR = 3_600_000;
const digest = {
  since: new Date(Date.now() - 24 * HOUR).toISOString(),
  until: new Date().toISOString(),
  agents: { completed: [{ id: 'a' }], failed: [] },
  pipelines: [], approvals: [], jobs: [], tasks: [], unreadNotifications: 0, empty: false,
  saved: { minutes: 27, mail: 1, drafts: 1, documents: 1 },
};

test.describe('the daily brief on the home page', () => {
  test.beforeEach(async ({ authenticatedPage: page }) => {
    await stubAllDefaults(page);
    await page.route('**/api/tasks?doneLimit=0', (route) => json(route, 200, { tasks: [
      { id: 't', title: 'File taxes', status: 'open', priority: 0, parentId: null, blockedBy: [], source: 'user', createdAt: '2020-01-01T00:00:00Z', dueAt: '2020-01-02T00:00:00Z' },
    ] }));
  });

  test('opens on the first use of the day, stays closed, and returns after three hours away', async ({ authenticatedPage: page }) => {
    const asked: (string | null)[] = [];
    await page.route('**/api/digest/away**', (route) => {
      asked.push(new URL(route.request().url()).searchParams.get('since'));
      return json(route, 200, digest);
    });
    await page.clock.install({ time: new Date('2026-05-04T09:00:00') });
    await page.goto('/');
    const brief = page.getByTestId('daily-brief');
    await expect(brief).toContainText('To-dos: 1 overdue');
    await expect(brief).toContainText('While you were away: 1 finished');
    await expect(brief).toContainText('About 27 min saved (estimate): 1 mail sorted, 1 draft, 1 document');
    await brief.getByRole('button', { name: 'Close the daily brief' }).click();
    await expect(brief).toHaveCount(0);

    // An hour later: not away long enough.
    await page.clock.setSystemTime(new Date('2026-05-04T10:00:00'));
    await page.reload();
    await expect(page.getByRole('link', { name: /Start a session/ })).toBeVisible();
    await expect(brief).toHaveCount(0);

    // Four hours without input: it is back, and asks for what happened since.
    await page.clock.setSystemTime(new Date('2026-05-04T14:00:00'));
    await page.reload();
    await expect(brief).toBeVisible();
    await expect.poll(() => asked.at(-1)?.startsWith(new Date('2026-05-04T10:00:00').toISOString().slice(0, 13))).toBe(true);
  });

  test('says so when nothing is waiting', async ({ authenticatedPage: page }) => {
    await page.route('**/api/tasks?doneLimit=0', (route) => json(route, 200, { tasks: [] }));
    await page.route('**/api/digest/away**', (route) => json(route, 200, { ...digest, agents: { completed: [], failed: [] }, saved: undefined, empty: true }));
    await page.goto('/');
    await expect(page.getByTestId('daily-brief')).toContainText('Nothing needs you and nothing is due.');
  });
});
