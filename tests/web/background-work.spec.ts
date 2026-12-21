import { FULLSTACK, expect, test } from './fixtures/auth';
import { json } from './fixtures/api-stubs';
import { stubGateway } from './fixtures/gateway';

test('background work shows the queue and waits for a pipeline checkpoint', async ({ authenticatedPage: page }) => {
  test.skip(!!FULLSTACK, 'Drives pipeline state through the browser fixture');
  await stubGateway(page);
  let pipeline = { id: 'pipeline-1', status: 'running', pausing: false };
  await page.route('**/api/sessions/desk?view=live', route => json(route, 200, {
    observedAt: new Date().toISOString(),
    sessions: [{ id: 'sess-1', title: 'Release notes', running: false, queued: 2, needsInput: false, pipeline }],
    warnings: [],
  }));
  await page.route('**/api/pipelines/pipeline-1/pause', route => {
    pipeline = { ...pipeline, pausing: true };
    return json(route, 200, { pausing: true });
  });
  await page.route('**/api/pipelines/pipeline-1/resume', route => {
    pipeline = { ...pipeline, status: 'running', pausing: false };
    return json(route, 200, { resuming: true });
  });

  await page.goto('/settings?tab=appearance');
  await page.getByLabel('Workspace layout').selectOption('desktop');
  await page.getByRole('button', { name: 'Background work, 1 running, 2 queued' }).click();
  const work = page.getByRole('dialog', { name: 'Background work' });
  await expect(work.getByRole('link', { name: 'Release notes' })).toHaveAttribute('href', '/chat?session=sess-1');
  await work.getByRole('button', { name: 'Pause pipeline' }).click();
  await expect(work.getByText('Pausing at a checkpoint · 2 queued', { exact: true })).toBeVisible();
  await expect(work.getByRole('button', { name: 'Resume pipeline' })).toHaveCount(0);

  pipeline = { ...pipeline, status: 'paused', pausing: false };
  await expect(work.getByText('Pipeline paused · 2 queued', { exact: true })).toBeVisible();
  await work.getByRole('button', { name: 'Resume pipeline' }).click();
  await expect(work.getByText('Working · 2 queued', { exact: true })).toBeVisible();
});

test('closing a running session view leaves the turn and queued work alone', async ({ authenticatedPage: page }) => {
  test.skip(!!FULLSTACK, 'Provides a running turn through the browser fixture');
  const gateway = await stubGateway(page);
  await page.route('**/api/sessions/desk?view=live', route => json(route, 200, {
    observedAt: new Date().toISOString(),
    sessions: [{ id: 'sess-1', title: 'First chat', running: true, queued: 1, needsInput: false, pipeline: null }],
    warnings: [],
  }));
  await page.goto('/settings?tab=appearance');
  await page.getByLabel('Workspace layout').selectOption('desktop');
  await page.getByRole('navigation', { name: 'Workspace dock' }).getByRole('link', { name: 'Sessions' }).click();
  await expect(page.getByTestId('current-session-title')).toHaveText('First chat');

  await page.getByRole('button', { name: 'Close session view' }).click();
  const decision = page.getByRole('dialog', { name: 'Close session view' });
  await expect(decision.getByText(/Closing this view leaves work running/)).toBeVisible();
  await expect(decision.getByRole('button', { name: 'Pause pipeline' })).toHaveCount(0);
  await decision.getByRole('button', { name: 'Keep running and close view' }).click();

  await expect(page.getByRole('button', { name: 'Background work, 1 running, 1 queued' })).toBeVisible();
  expect(gateway.sent.some(frame => frame.type === 'session.stop' || frame.type === 'agent.stop')).toBe(false);
});

test('the dock reads background work from the Rust API', async ({ authenticatedPage: page }) => {
  test.skip(!FULLSTACK, 'Requires the disposable Rust server');
  await page.goto('/settings?tab=appearance');
  const live = page.waitForResponse(response => new URL(response.url()).search === '?view=live'
    && new URL(response.url()).pathname === '/api/sessions/desk');
  await page.getByLabel('Workspace layout').selectOption('desktop');
  expect((await live).ok()).toBe(true);
  await page.getByRole('button', { name: 'Background work' }).click();
  const dialog = page.getByRole('dialog', { name: 'Background work' });
  await expect(dialog.getByText('No background work in this workspace.')).toBeVisible();
});
