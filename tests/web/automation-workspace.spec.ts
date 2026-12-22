import { FULLSTACK, expect, test } from './fixtures/auth';
import { json } from './fixtures/api-stubs';

test.describe('desktop automation workspace', () => {
  test.skip(!!FULLSTACK, 'Exercises the desktop views with controlled run and goal fixtures');

  test('keeps the selected goal across reports and opens its linked pipeline run', async ({ authenticatedPage: page }) => {
    const goal = {
      id: '17922d73-c4aa-4ac6-87cf-da10cbfc07e3', title: 'Verify the release', outcome: 'A verified build',
      state: 'active', priority: 0, revision: 1, protectionLevel: 1, acceptanceCriteria: ['Build passes'],
    };
    const pipelineId = '95e99537-483d-4963-8db0-10c49003cf5d';
    await page.route('**/api/sessions?limit=100', route => json(route, 200, { sessions: [] }));
    await page.route('**/api/companion/goals', route => json(route, 200, { goals: [goal] }));
    await page.route(`**/api/companion/goals/${goal.id}`, route => json(route, 200, {
      goal, links: [{ id: 'link', sessionId: 'session', purpose: 'Release checks', ownership: 'owner', active: true, pipelineId }],
    }));
    await page.route(`**/api/companion/goals/${goal.id}/actions`, route => json(route, 200, { actions: [] }));
    await page.route(`**/api/companion/goals/${goal.id}/incidents`, route => json(route, 200, { incidents: [] }));
    await page.route(`**/api/companion/goals/${goal.id}/reports`, route => json(route, 200, { reports: [] }));
    await page.route('**/api/companion/reports', route => json(route, 200, {
      reports: [{ id: 'report', message: 'Release checks passed.', decision: 'kept', reason: 'Goal report' }],
    }));
    await page.route(`**/api/pipelines/${pipelineId}`, route => json(route, 200, {
      pipeline: { title: 'Release checks', status: 'completed', rootAgentId: 'agent', sessionId: 'session' },
      nodes: [{ id: 'check', nodeKey: 'build', name: 'Validate artifacts', role: 'reviewer', status: 'completed', ordinal: 1 }],
    }));

    await page.goto('/companion');
    await page.getByRole('button', { name: /Verify the release/ }).click();
    await expect(page).toHaveURL(new RegExp(`goal=${goal.id}`));
    const details = page.getByRole('region', { name: 'Goal details' });
    await expect(details.getByText('A verified build')).toBeVisible();

    const views = page.getByRole('navigation', { name: 'Companion views' });
    await views.getByRole('link', { name: 'Reports' }).click();
    await expect(page.getByText('Release checks passed.')).toBeVisible();
    await expect(details).toBeHidden();
    await page.goBack();
    await expect(details.getByText('A verified build')).toBeVisible();
    await details.getByRole('link', { name: 'Pipeline', exact: true }).click();
    await expect(page.getByRole('heading', { name: 'Release checks' })).toBeVisible();
    await expect(page.getByText('Validate artifacts')).toBeVisible();
    await expect(page.getByRole('link', { name: 'Run trace' })).toHaveAttribute('href', '/runs/view?id=session');
  });

  test('opens the compact run history and sends the selected model with a new task', async ({ authenticatedPage: page }) => {
    let chat: unknown;
    const topic = 'Release packaging verification';
    await page.route('**/api/agents?**', route => json(route, 200, {
      agents: [{ id: 'release-agent', sessionId: 'release-session', topic, role: 'reviewer', status: 'completed',
        model: `provider/${'long-model-identifier'.repeat(12)}`, createdAt: new Date().toISOString(), iteration: 2 }],
      total: 1, limit: 50, offset: 0, hasMore: false,
    }));
    await page.route('**/api/chat', route => {
      chat = route.request().postDataJSON();
      return json(route, 200, { sessionId: 'release-session', response: 'Started' });
    });
    await page.setViewportSize({ width: 390, height: 844 });
    await page.goto('/agents/history');
    const run = page.getByRole('listitem').filter({ hasText: topic });
    await expect(run.getByRole('link', { name: 'Run trace' })).toHaveAttribute('href', '/runs/view?id=release-session');
    expect(await run.evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);
    await page.getByRole('button', { name: 'New Agent', exact: true }).click();
    const modal = page.getByRole('dialog', { name: 'New Agent' });
    await modal.getByLabel('Task description').fill('Review the next package');
    await modal.getByLabel('Model (optional)').fill('release-model');
    await modal.getByRole('button', { name: 'Spawn Agent' }).click();
    await expect.poll(() => chat).toEqual({ message: 'Review the next package', model: 'release-model' });
    await expect(modal).toBeHidden();
  });

  test('dismissing a pending agent task prevents another send and surfaces a later failure', async ({ authenticatedPage: page }) => {
    let finish!: () => void;
    const pending = new Promise<void>(resolve => { finish = resolve; });
    let requests = 0;
    await page.route('**/api/agents?**', route => json(route, 200, { agents: [], total: 0, limit: 50, offset: 0, hasMore: false }));
    await page.route('**/api/chat', async route => {
      requests++;
      await pending;
      await json(route, 422, { error: 'The model is unavailable.' });
    });
    try {
      await page.goto('/agents/history');
      const launch = page.getByRole('button', { name: 'New Agent', exact: true });
      const modal = page.getByRole('dialog', { name: 'New Agent' });
      await launch.click();
      await modal.getByLabel('Task description').fill('Review the package');
      const submit = modal.getByRole('button', { name: 'Spawn Agent' });
      await submit.click();
      await expect.poll(() => requests).toBe(1);

      await modal.getByRole('button', { name: 'Hide', exact: true }).click();
      await expect(modal).toBeHidden();
      await expect(page.getByRole('status').filter({ hasText: 'Starting the agent' })).toBeVisible();
      await launch.click();
      await expect(submit).toBeDisabled();
      await page.keyboard.press('Escape');
      await expect(modal).toBeHidden();

      finish();
      await expect(page.getByRole('alert').filter({ hasText: 'The model is unavailable.' })).toBeVisible();
      expect(requests).toBe(1);
      await launch.click();
      await expect(modal.getByLabel('Task description')).toHaveValue('Review the package');
      await expect(submit).toBeEnabled();
    } finally {
      finish();
    }
  });

  test('inspects a run trace beside Mission control without replacing the main page', async ({ authenticatedPage: page }) => {
    const createdAt = new Date().toISOString();
    await page.route('**/api/agents/overview', route => json(route, 200, {
      runs: [{
        id: 'release-agent', sessionId: 'release-session', title: 'Release run', role: 'reviewer', status: 'completed',
        createdAt, durationMs: 1250, totalTokens: 25, costUsd: 0.02, origin: { source: 'pipeline' },
      }],
      counts: { live: 0, today: 1, failedToday: 0, bySource: { pipeline: 1 } },
      pendingApprovals: 0, spendTodayUsd: 0.02, upcoming: [],
    }));
    await page.route('**/api/runs/release-session/trace', route => json(route, 200, {
      runId: 'release-session', startMs: 0, endMs: 1250, durationMs: 1250,
      spans: [{ id: 'check', subject: 'node', name: 'Validate artifacts', startMs: 0, endMs: 1250, durationMs: 1250, status: 'completed', costUsd: 0.02 }],
      totals: { costUsd: 0.02, tokens: 25, modelCalls: 1, unattributedCostUsd: 0, nodes: 1, toolCalls: 0 },
    }));

    await page.setViewportSize({ width: 1440, height: 900 });
    await page.goto('/agents');
    await page.getByRole('button', { name: 'Open trace beside for Release run' }).click();
    const trace = page.getByRole('region', { name: 'Run trace pane' });
    await expect(trace.getByRole('heading', { name: 'Run trace' })).toBeVisible();
    await expect(trace.getByText('Validate artifacts')).toBeVisible();
    await expect(page.getByRole('heading', { name: 'Mission control', exact: true })).toBeVisible();
    await expect(page).toHaveURL(/\/agents$/);
  });
});
