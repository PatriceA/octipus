import { expect, FULLSTACK, test } from './fixtures/auth';
import { json } from './fixtures/api-stubs';
import { stubGateway } from './fixtures/gateway';

test('desktop Sessions filters verified activity and remembers the chosen density', async ({ authenticatedPage: page }) => {
  test.skip(!!FULLSTACK, 'Supplies a workspace-scoped live run snapshot and gateway events');
  const gateway = await stubGateway(page);
  const updatedAt = new Date().toISOString();
  let recordedState = 'blocked';
  const session = (id: string, title: string) => ({ id, title, updatedAt, messageCount: 1, status: 'active' });
  await page.route('**/api/sessions', route => json(route, 200, { sessions: [
    { ...session('running', 'Prepare release'), context: { devMode: true, projectName: 'Packaging' } },
    session('approval', 'Review the draft'),
    session('paused', 'Import issues'),
    { ...session('previous', 'Investigate sync'), status: 'failed' },
    session('blocked', 'Prepare invoices'),
    { ...session('keep', 'Meeting notes'), pinned: true },
  ] }));
  await page.route('**/api/sessions/desk', route => json(route, 200, {
    observedAt: updatedAt, warnings: [], total: 1, sessions: [{
      id: 'blocked', title: 'Prepare invoices', state: recordedState, activity: 'Review invoices',
      next: null, outcome: null, updatedAt, plan: null, events: [], pipelineId: null,
    }],
  }));
  await page.route('**/api/sessions/desk?view=live', route => json(route, 200, {
    observedAt: updatedAt, warnings: [], sessions: [
      { id: 'running', title: 'Prepare release', running: true, queued: 0, needsInput: false, pipeline: null },
      { id: 'approval', title: 'Review the draft', running: true, queued: 0, needsInput: true, pipeline: null },
      { id: 'paused', title: 'Import issues', running: false, queued: 0, needsInput: false, pipeline: { id: 'pipeline', status: 'paused', pausing: false } },
      { id: 'unknown', title: 'Unconfirmed session', running: false, queued: 0, needsInput: true, pipeline: null },
    ],
  }));

  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto('/settings?tab=appearance');
  await page.getByLabel('Workspace layout').selectOption('desktop');
  await page.getByLabel('Session list density').selectOption('compact');
  await page.goto('/chat?session=running');

  const filter = page.getByLabel('Filter sessions');
  const search = page.getByRole('searchbox', { name: 'Search sessions' });
  const runningRow = page.getByRole('button', { name: /Open conversation Prepare release/ });
  await expect(page.locator('[data-session-density="compact"]')).toHaveCount(6);
  await filter.selectOption('working');
  await expect(runningRow).toContainText('Working');
  await expect(page.getByRole('button', { name: /Open conversation Import issues/ })).toHaveCount(0);
  await search.fill('Packaging');
  await expect(runningRow).toBeVisible();
  await search.fill('something else');
  await expect(page.getByText('No sessions match your search or filter.')).toBeVisible();
  await search.clear();

  await expect.poll(() => gateway.subscribed()).toBeGreaterThan(0);
  gateway.event('agent.blocked', { agentId: 'worker', reason: 'waiting for a child', blockedForMs: 20000 }, 'running');
  await filter.selectOption('blocked');
  await expect(runningRow).toContainText('Blocked');
  await expect(page.getByRole('button', { name: /Open conversation Prepare invoices/ })).toContainText('Blocked');
  recordedState = 'updated';
  gateway.event('session.stopped', {}, 'blocked');
  await expect(page.getByRole('button', { name: /Open conversation Prepare invoices/ })).toHaveCount(0);
  await filter.selectOption('needsYou');
  await expect(page.getByRole('button', { name: /Open conversation Review the draft/ })).toContainText('Needs you');
  await expect(page.getByRole('button', { name: /Open conversation Unconfirmed session/ })).toHaveCount(0);
  await filter.selectOption('paused');
  await page.getByRole('button', { name: /Open conversation Import issues/ }).click();
  await expect(page).toHaveURL(/session=paused$/);
  await filter.selectOption('saved');
  await expect(page.getByRole('button', { name: /Open conversation Meeting notes/ })).toBeVisible();
  await page.reload();
  await filter.selectOption('failed');
  await expect(page.getByRole('button', { name: /Open conversation Investigate sync/ })).toContainText('Failed');
});
