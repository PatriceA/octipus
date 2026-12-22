import { json, selectChatSession } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';

const at = (m: number) => new Date(2026, 10, 8, 10, m).toISOString();

test('the background work dock shows current runs and work waiting for input', async ({ authenticatedPage: page }) => {
  const running = (id: string, title: string) => ({ id, title, running: true, queued: 0, needsInput: false, pipeline: null });
  await page.route('**/api/sessions/desk?view=live', route => json(route, 200, {
    observedAt: at(0), warnings: [],
    sessions: [
      running('run-1', 'Prepare release'),
      running('run-2', 'Verify rollout'),
      running('run-3', 'Summarize tests'),
      { ...running('approval-1', 'Review docs'), running: false, needsInput: true },
      { ...running('approval-2', 'Approve deployment'), running: false, needsInput: true },
    ],
  }));
  await page.goto('/agents');
  await page.getByRole('button', { name: 'Background work, 3 running, 0 queued' }).click();
  const work = page.getByRole('dialog', { name: 'Background work' });
  await expect(work).toContainText('3 running · 0 queued · 2 need input');
  await expect(work.getByRole('region', { name: 'Review docs' })).toContainText('Needs you');
  await expect(work.getByRole('region', { name: 'Prepare release' })).toContainText('Working');
});

test('the background work dock reports an empty workspace', async ({ authenticatedPage: page }) => {
  await page.route('**/api/sessions/desk?view=live', route => json(route, 200, {
    observedAt: at(0), warnings: [], sessions: [],
  }));
  await page.goto('/agents');
  await page.getByRole('button', { name: 'Background work, 0 running, 0 queued' }).click();
  await expect(page.getByRole('dialog', { name: 'Background work' })).toContainText('No background work in this workspace.');
});

test('session header omits the repetitive spawned-agent strip', async ({ authenticatedPage: page }) => {
  const agents = [
    { id: 'root-1', sessionId: 'sess-1', role: 'general', root: true, model: 'm', status: 'completed', createdAt: at(0), completedAt: at(5), iteration: 2 },
    { id: 'w-done', sessionId: 'sess-1', role: 'research', model: 'm', status: 'completed', createdAt: at(1), completedAt: at(3), iteration: 3 },
    { id: 'w-live', sessionId: 'sess-1', role: 'coding', model: 'm', status: 'running', createdAt: at(2), iteration: 1 },
  ];
  await page.route('**/api/agents?sessionId=sess-1', (route) => json(route, 200, { agents }));
  await page.route('**/api/agents/*/events?**', (route) => json(route, 200, { events: [], nextCursor: 0, hasMore: false }));
  await page.route('**/api/sessions/sess-1/execution-environment', route => json(route, 200, {
    selectedEnvironmentId: 'host', projectPath: '/home/patrice/Github Rep/BPMN-editor',
    environment: { id: 'host', name: 'Workstation automation', backend: 'host', account: 'patrice', machine: 'patrice-AI-machine' },
    available: [{ id: 'host', name: 'Workstation automation', backend: 'host', roots: ['/home/patrice/Github Rep'] }],
  }));
  await page.emulateMedia({ colorScheme: 'dark' });
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');

  await expect(page.getByTestId('current-session-title')).toBeVisible();
  await expect(page.getByRole('region', { name: 'Spawned agents' })).toHaveCount(0);
  await expect(page.getByTestId('session-usage')).toBeVisible();
  await expect(page.getByRole('button', { name: /Skills/ })).toBeVisible();
  await expect(page.getByTestId('current-session-title')).toHaveCSS('font-size', '16px');
  await expect(page.getByTestId('session-usage')).toHaveCSS('font-family', await page.locator('.session-chat-header').evaluate(element => getComputedStyle(element).fontFamily));
  await page.screenshot({ path: '/tmp/octipus-session-header-dark.png', fullPage: true });
  await page.setViewportSize({ width: 390, height: 844 });
  await expect(page.getByRole('button', { name: /Switch conversation:/ })).toBeVisible();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  await page.screenshot({ path: '/tmp/octipus-session-header-mobile.png', fullPage: true });
});
