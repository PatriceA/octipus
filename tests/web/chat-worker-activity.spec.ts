import AxeBuilder from '@axe-core/playwright';
import { json, openChatTool, selectChatSession } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';

for (const theme of ['light', 'dark']) {
  test(`${theme} tool output previews have readable contrast`, async ({ authenticatedPage: page }) => {
    await page.addInitScript(theme => localStorage.setItem('octipus-theme', theme), theme);
    await page.emulateMedia({ reducedMotion: 'reduce' });
    await page.route('**/api/agents?sessionId=sess-1', route => json(route, 200, {
      agents: [{ id: 'contrast-worker', role: 'qa', sessionId: 'sess-1', status: 'completed',
        createdAt: '2026-12-24T10:00:00Z', durationMs: 1800, model: 'qa-model', iteration: 3 }],
    }));
    const results = [
      ['Read status', { kind: 'text', text: 'Ready to deploy' }],
      ['Check process', { kind: 'exit', code: 1, ok: false, tail: 'Process stopped' }],
      ['List reports', { kind: 'list', items: ['report.txt'], total: 2 }],
      ['Read report', { kind: 'file', path: '/reports/report.txt', bytes: 42 }],
    ] as const;
    await page.route('**/api/agents/contrast-worker/events?**', route => json(route, 200, {
      events: results.map(([title, result], i) => ({
        seq: i + 1, type: 'action',
        data: { type: 'tool_call_complete', toolCallId: title, name: 'shell', title, status: 'ok', result },
      })),
      nextCursor: results.length,
      hasMore: false,
    }));
    await page.goto('/chat?session=sess-1');
    await expect(page.locator('html')).toHaveCSS('color-scheme', theme);

    const dialog = await openChatTool(page, 'Activity');
    const activity = dialog.getByRole('region', { name: 'Agent activity' });
    await activity.locator('summary').filter({ hasText: /qa/ }).click();
    for (const title of ['Read status', 'Check process', 'List reports', 'Read report']) {
      await activity.getByRole('button', { name: title, exact: true }).click();
    }
    await expect(activity.getByText('Ready to deploy', { exact: true })).toBeVisible();
    await expect(activity.getByText('Process stopped', { exact: true })).toBeVisible();
    await expect(activity.getByText('…1 more', { exact: true })).toBeVisible();
    await expect(activity.getByText('(42B)', { exact: true })).toBeVisible();
    const audit = await new AxeBuilder({ page }).include('[aria-label="Agent activity"]').withRules(['color-contrast']).analyze();
    expect(audit.violations.flatMap(rule => rule.nodes.map(node => ({ target: node.target, detail: node.failureSummary })))).toEqual([]);
  });
}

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

test('a monitor stays visible after the turn ends and opens its controls directly', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  await page.setViewportSize({ width: 360, height: 740 });
  let status = 'completed';
  const monitor = { id: 'm1', name: 'Deployment', source: { kind: 'browser' },
    nextCheckAt: new Date(Date.now() + 60_000).toISOString(), deadline: new Date(Date.now() + 120_000).toISOString() };
  await page.route('**/api/sessions/sess-1/monitors', route => json(route, 200, { monitors: [{ ...monitor, status }] }));
  await page.route('**/api/sessions/sess-1/monitors/m1/control', route => {
    status = route.request().postDataJSON().action === 'pause' ? 'paused' : 'armed';
    return json(route, 200, {});
  });
  await page.goto('/chat?session=sess-1');
  const composer = page.getByPlaceholder('Send a message or change direction...');
  await composer.fill('Watch the deployment');
  await composer.press('Enter');
  await expect.poll(() => gateway.sent.some(message => message.type === 'chat.send')).toBe(true);
  const strip = page.getByRole('region', { name: 'Chat activity' });
  await expect(strip.getByRole('status')).toContainText('Working');
  status = 'armed';
  gateway.event('chat.response', { response: { response: 'Monitor armed.' } }, 'sess-1');
  const indicator = strip.getByRole('button', { name: /1 monitor · Waiting for wake-up Next check/ });
  await expect(indicator).toBeInViewport({ timeout: 3000 });
  await expect(strip.getByRole('status')).toHaveCount(0);
  expect(await strip.evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);
  await indicator.click();
  const panel = page.getByRole('region', { name: 'Session monitors' });
  await expect(panel.getByText('Deployment')).toBeVisible();
  await panel.getByRole('button', { name: 'Pause' }).click();
  await expect(panel.getByRole('button', { name: 'Resume' })).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(strip).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Session tools', exact: true })).toBeFocused();
  await openChatTool(page, 'Monitors');
  await panel.getByRole('button', { name: 'Resume' }).click();
  await expect(panel.getByRole('button', { name: 'Pause' })).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(indicator).toBeVisible();
  await selectChatSession(page, 'sess-2');
  await expect(strip).toHaveCount(0);
});

test('a chat that hit its usage limit says when it continues', async ({ authenticatedPage: page }) => {
  await stubGateway(page);
  const at = new Date(Date.now() + 3 * 3_600_000).toISOString();
  await page.route('**/api/sessions/sess-1/monitors', route => json(route, 200, {
    monitors: [{ id: 'm1', name: 'Wait for the claude usage limit', status: 'armed', nextCheckAt: at, deadline: at,
      source: { kind: 'time', at, usageLimit: { model: 'claude' } } }],
  }));
  await page.goto('/chat?session=sess-1');
  await expect(page.getByRole('region', { name: 'Chat activity' })
    .getByRole('button', { name: /Waiting for the usage limit to reset Continues at/ })).toBeVisible();
});

test('idle monitors reflect queued and delivering wake-ups and clear on completion', async ({ authenticatedPage: page }) => {
  await page.clock.install();
  await stubGateway(page);
  let status = 'armed';
  await page.route('**/api/sessions/sess-1/monitors', route => json(route, 200, {
    monitors: [status, status, 'paused', 'cancelled'].map((state, index) => ({
      id: String(index), name: 'Monitor', source: { kind: 'time' }, status: state,
      nextCheckAt: '2021-01-01T10:00:00Z', deadline: '2021-01-01T12:00:00Z',
    })),
  }));
  await page.goto('/chat?session=sess-1');
  const strip = page.getByRole('region', { name: 'Chat activity' });
  await expect(strip.getByRole('button', { name: '2 monitors · Waiting for wake-up Check due' })).toBeVisible();
  status = 'ready';
  await page.clock.fastForward(5_100);
  await expect(strip).toContainText('Wake-up queued');
  status = 'delivering';
  await page.clock.fastForward(5_100);
  await expect(strip).toContainText('Resuming session');
  status = 'completed';
  await page.clock.fastForward(5_100);
  await expect(strip.getByRole('button', { name: /monitors/ })).toHaveCount(0);
});
