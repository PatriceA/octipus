import { expect, test } from './fixtures/auth';
import { json, stubAllDefaults } from './fixtures/api-stubs';

const hook = {
  id: 'h1', name: 'Morning check', trigger: 'schedule', action: 'spawn_agent', isEnabled: true, executionCount: 3,
  triggerConfig: { cronExpression: '0 * * * *', maxRunsPerDay: 6, watch: [{ kind: 'command', command: 'test -s inbox.csv' }] },
  actionConfig: { agentPrompt: 'Check it', orchestrated: true, notifyOwner: true, quietWhenNothingNew: true },
};

test.describe('schedule limits', () => {

  test('an edit keeps the command, the limit and the quiet ending', async ({ authenticatedPage: page }) => {
    await stubAllDefaults(page);
    let saved: { triggerConfig: Record<string, unknown>; actionConfig: Record<string, unknown> } | undefined;
    await page.route('**/api/hooks**', route => json(route, 200, { hooks: [hook] }));
    await page.route('**/api/hooks/h1', route => {
      if (route.request().method() === 'PATCH') saved = route.request().postDataJSON();
      return json(route, 200, hook);
    });
    await page.goto('/hooks?view=tasks');
    await page.getByTitle('Edit', { exact: true }).first().click();
    await expect(page.getByRole('heading', { name: 'Edit Hook' })).toBeVisible();
    await expect(page.getByLabel(/Send nothing when there is nothing new/)).toBeChecked();
    await expect(page.getByLabel(/runs in 24 hours/)).toHaveValue('6');
    await page.getByLabel(/runs in 24 hours/).fill('4');
    await page.getByRole('button', { name: 'Save Changes' }).click();
    await expect.poll(() => saved?.triggerConfig).toMatchObject({ maxRunsPerDay: 4, watch: hook.triggerConfig.watch });
    expect(saved?.actionConfig.quietWhenNothingNew).toBe(true);
  });

  test('the log says why a run was skipped', async ({ authenticatedPage: page }) => {
    await stubAllDefaults(page);
    const row = (id: string, result: unknown) => ({ id, hookId: 'h1', hookName: hook.name, source: 'hook', status: 'skipped', result, createdAt: new Date().toISOString() });
    await page.route('**/api/hooks**', route => json(route, 200, { hooks: [hook] }));
    await page.route('**/api/hooks/executions**', route => json(route, 200, { total: 3, executions: [
      row('a', { skipped: 'precheck', command: 'test -s inbox.csv', exitCode: 1 }),
      row('b', { skipped: 'backoff', failures: 2, until: '2026-12-23T18:00:00Z' }),
      row('c', { skipped: 'daily_limit', limit: 6 }),
    ] }));
    await page.goto('/hooks?view=executions');
    await expect(page.getByText(/"test -s inbox.csv" said no run is needed/)).toBeVisible();
    await expect(page.getByText(/after 2 failed runs in a row/)).toBeVisible();
    await expect(page.getByText(/your limit of 6 runs in 24 hours/)).toBeVisible();
  });
});

test('history distinguishes unavailable data, queued delivery and a started agent', async ({ authenticatedPage: page }) => {
  await stubAllDefaults(page);
  let failed = true;
  await page.route('**/api/hooks', route => json(route, 200, { hooks: [hook] }));
  await page.route('**/api/hooks/h1/executions**', route => {
    if (failed) return json(route, 200, { error: 'Hook not found' });
    const row = { hookId: 'h1', source: 'hook', createdAt: new Date().toISOString(), status: 'success' };
    return json(route, 200, { total: 2, executions: [
      { ...row, id: 'm', actionType: 'notify', result: { results: [{ success: true }, { success: false, queued: true }, { success: false }], skipped: ['target'] } },
      { ...row, id: 'a', actionType: 'spawn_agent', result: { agentId: 'run-id' } },
    ] });
  });
  await page.goto('/hooks?view=executions&hook=h1');
  await expect(page.getByText('no executions yet')).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Reload history' })).toBeVisible();
  failed = false;
  await page.getByRole('button', { name: 'Reload history' }).click();
  await page.getByText(/1 sent · 1 queued for retry · 1 failed · 1 skipped/).click();
  await expect(page.getByText(/Queued messages may arrive later/)).toBeVisible();
  await page.getByText('Agent started').click();
  await expect(page.getByRole('link', { name: 'Check agent progress and output' })).toHaveAttribute('href', '/agents/view?id=run-id');
  await page.getByRole('button', { name: 'Manage automation' }).click();
  await expect(page.getByRole('button', { name: 'Pause Morning check' })).toBeVisible();
});

for (const status of [200, 403]) test(`a refused pause stays visible (HTTP ${status})`, async ({ authenticatedPage: page }) => {
  await stubAllDefaults(page);
  await page.route('**/api/hooks', route => json(route, 200, { hooks: [hook] }));
  await page.route('**/api/hooks/h1', route => json(route, status, { error: 'Hook not found' }));
  await page.goto('/hooks?view=tasks');
  await page.getByRole('button', { name: 'Pause Morning check' }).click();
  await expect(page.getByText(/Couldn’t confirm the change/)).toBeVisible();
  await expect(page.getByRole('button', { name: 'Pause Morning check' })).toBeVisible();
});

for (const action of ['create', 'edit', 'delete', 'add suggestion']) {
  test(`an HTTP 200 refusal does not confirm a schedule change: ${action}`, async ({ authenticatedPage: page }) => {
    await stubAllDefaults(page);
    const refusal = { error: 'Access denied' };
    await page.route('**/api/hooks', route => json(route, 200, route.request().method() === 'GET' ? { hooks: [hook] } : refusal));
    await page.route('**/api/hooks/h1', route => json(route, 200, refusal));
    await page.route('**/api/hooks/suggestions', route => json(route, 200, {
      suggestions: [{ id: 's1', name: 'Weekly summary', category: 'productivity' }],
    }));
    await page.route('**/api/hooks/suggestions/s1/apply', route => json(route, 200, refusal));
    await page.goto('/hooks?view=tasks');
    if (action === 'create') {
      await page.getByRole('button', { name: 'New Automation' }).click();
      const name = page.getByPlaceholder('e.g., GitHub PR Review');
      await name.fill('Weekly check');
      await page.getByRole('button', { name: 'Create Hook', exact: true }).click();
      await expect(page.getByText(/Couldn’t confirm creation/)).toBeVisible();
      await expect(name).toHaveValue('Weekly check');
    } else if (action === 'edit') {
      await page.getByTitle('Edit', { exact: true }).first().click();
      await page.getByRole('button', { name: 'Save Changes' }).click();
      await expect(page.getByText(/Couldn’t confirm this edit/)).toBeVisible();
      await expect(page.getByRole('heading', { name: 'Edit Hook' })).toBeVisible();
    } else {
      if (action === 'delete') {
        page.once('dialog', dialog => dialog.accept());
        await page.getByRole('button', { name: 'Delete Morning check' }).click();
      } else {
        await page.getByRole('button', { name: 'Add', exact: true }).click();
      }
      await expect(page.getByText(/Couldn’t confirm the change/)).toBeVisible();
      await expect(page.getByRole('button', { name: 'Pause Morning check' })).toBeVisible();
    }
  });
}
