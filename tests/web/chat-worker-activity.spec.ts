import { json, openChatTool } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';

for (const status of ['failed', 'tool_error']) {
  test(`a worker's ${status} completion is available in session activity`, async ({ authenticatedPage: page }) => {
    const gateway = await stubGateway(page);
    await page.goto('/chat?session=sess-1');
    await expect.poll(() => gateway.sent.some(message => message.type === 'subscribe' && message.resources?.includes('chat:inbox'))).toBe(true);

    const worker = { nodeId: 'qa-worker', kind: 'agent', role: 'qa', model: 'qa-model' };
    gateway.event('swarm.node_spawned', worker, 'sess-1');
    const strip = page.getByRole('region', { name: 'Chat activity' });
    await expect(strip.getByRole('status')).toContainText('Working · qa');
    await strip.getByRole('button', { name: 'View activity' }).click();
    const inspector = page.getByRole('dialog', { name: 'Session tools' }).getByRole('region', { name: 'Agent activity' });
    await expect(inspector.getByText('qa-model')).toBeHidden();

    gateway.event('swarm.node_completed', { ...worker, status, error: 'QA exited' }, 'sess-1');
    await expect(inspector.getByText('Failed', { exact: true })).toBeVisible();
    await inspector.locator('summary').filter({ hasText: /qa.*Failed/ }).press('Enter');
    await expect(inspector.getByText('qa-model')).toBeVisible();
    await expect(inspector.getByText('QA exited')).toBeVisible();
    await expect(page.getByText('Swarm Tree', { exact: false })).toHaveCount(0);
  });
}

test('session tools keep Plan in reach and distinguish empty monitors from loading', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  let release!: () => void;
  const response = new Promise<void>(resolve => { release = resolve; });
  await page.route('**/api/sessions/sess-1/monitors', async route => {
    await response;
    return json(route, 200, { monitors: [] });
  });
  await page.goto('/chat?session=sess-1');
  await expect(page.getByTestId('current-session-title')).toHaveText('First chat');
  await expect.poll(() => gateway.sent.some(message => message.type === 'subscribe' && message.resources?.includes('chat:inbox'))).toBe(true);
  for (const role of ['Research', 'Implementation', 'Review']) {
    gateway.event('swarm.node_spawned', { nodeId: role, kind: 'agent', role, model: 'test-model' }, 'sess-1');
  }
  const dialog = await openChatTool(page, 'Activity');
  await expect(dialog.getByText('Research', { exact: true })).toBeVisible();
  const plan = dialog.locator('header').getByRole('button', { name: 'Plan' });
  await expect(plan).toBeInViewport();
  await openChatTool(page, 'Monitors');
  try {
    await expect(dialog.getByText('Loading monitors…')).toBeVisible();
    await expect(dialog.getByText('No monitors for this session.')).toHaveCount(0);
  } finally {
    release();
  }
  await expect(dialog.getByText('No monitors for this session.')).toBeVisible();
  await page.setViewportSize({ width: 320, height: 568 });
  await openChatTool(page, 'Output');
  await expect(plan).toBeInViewport();
  await expect(dialog.getByRole('radio', { name: 'Reply in chat' })).toBeInViewport();
  await plan.click();
  await expect(plan).toHaveAttribute('aria-pressed', 'true');
});

test('completed agents from session history open without live events', async ({ authenticatedPage: page }) => {
  await page.route('**/api/agents?sessionId=**', route => json(route, 200, {
    agents: [{ id: 'previous-review', role: 'review', sessionId: 'sess-1', status: 'completed',
      createdAt: '2026-11-12T10:01:00Z', durationMs: 1800, model: 'review-model', iteration: 3 }],
  }));
  await page.goto('/chat?session=sess-1');
  const dialog = await openChatTool(page, 'Activity');
  await dialog.locator('summary').filter({ hasText: 'Completed' }).click();
  await expect(dialog.getByText('review-model')).toBeVisible();
  await expect(dialog.getByText('3 model turns')).toBeVisible();
});
