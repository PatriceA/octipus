import { json } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { openProject } from './fixtures/threads';

test.use({ viewport: { width: 390, height: 844 } });

test('Memory opens the source and handles unavailable history without losing the fact', async ({ authenticatedPage: page }) => {
  const fact = {
    id: 'm1', factType: 'preference', content: 'I prefer tea', confidence: 1,
    sourceQuote: 'Tea please', updatedAt: '2026-01-03T08:00:00Z', accessCount: 1,
  };
  await page.route('**/api/memory', route => json(route, 200, { memories: [fact], total: 1, includeHistory: false }));
  await page.route('**/api/memory/m1/chain', route => json(route, 404, { error: 'History unavailable' }));
  await page.route('**/api/memory/m1', route => json(route, 403, { error: 'Permission denied' }));
  await page.goto('/memory');
  await expect(page.getByText(fact.content)).toBeVisible();
  await expect(page.getByText(/Tea please/)).toBeHidden();
  const details = page.getByRole('button', { name: 'Source and history' });
  await details.click();
  await expect(page.getByText(/Tea please/)).toBeVisible();
  await expect(page.getByRole('alert')).toContainText('History unavailable', { timeout: 15_000 });
  await details.click();
  await expect(page.getByText(/Tea please/)).toBeHidden();
  await expect(page.getByText(fact.content)).toBeVisible();
  page.once('dialog', dialog => dialog.accept());
  await page.getByRole('button', { name: 'Delete', exact: true }).click();
  await expect(page.getByRole('listitem').getByRole('alert')).toContainText('Permission denied');
  await page.getByRole('button', { name: 'Dismiss error' }).click();
  await expect(page.getByRole('alert')).toHaveCount(0);
});

test('Memory says where a fact is used', async ({ authenticatedPage: page }) => {
  await openProject(page);
  const fact = (id: string, workspaceId: string | null) => ({
    id, workspaceId, factType: 'preference', content: `Fact ${id}`, confidence: 1, updatedAt: '2026-12-03T08:00:00Z', accessCount: 0,
  });
  await page.route('**/api/memory', route => json(route, 200, { memories: [fact('everywhere', null), fact('here', 'ws-solar'), fact('there', 'ws-garden')], total: 3, includeHistory: false }));
  await page.goto('/memory');
  const row = (text: string) => page.getByRole('listitem').filter({ hasText: text });
  await expect(row('Fact everywhere')).toContainText('All workspaces');
  await expect(row('Fact here')).toContainText('This workspace');
  await expect(row('Fact there')).toContainText('Only in Garden');
});

test('filtering by assigned model preserves an unsaved topic edit', async ({ authenticatedPage: page }) => {
  await page.goto('/topics');
  const filter = page.getByRole('searchbox', { name: 'Filter topic assignments' });
  const conversation = page.getByTestId('topic-chat');
  const temp = conversation.getByRole('spinbutton', { name: 'Temp' });
  await temp.fill('0.4');
  await filter.fill('SONNET');
  await expect(conversation).toBeHidden();
  await expect(page.getByTestId('topic-coding')).toBeVisible();
  await filter.clear();
  await expect(temp).toHaveValue('0.4');
});

test('schedule controls and long task names fit a phone', async ({ authenticatedPage: page }) => {
  const name = 'Daily report for ' + 'a'.repeat(65);
  await page.route('**/api/hooks', route => json(route, 200, { hooks: [{
    name, id: 'one', trigger: 'schedule', triggerConfig: { cronExpression: '0 8 * * *' },
    action: 'notify', executionCount: 7, isEnabled: true,
  }] }));
  await page.goto('/hooks');
  await page.getByRole('button', { name: 'Scheduled Tasks', exact: true }).click();
  await expect(page.getByText(name)).toBeVisible();
  const edit = page.getByTitle('Edit', { exact: true }).first();
  await expect(edit).toBeVisible();
  expect(await edit.evaluate(el => el.getBoundingClientRect().right <= innerWidth)).toBe(true);
  expect(await page.getByRole('main').evaluate(el => el.scrollWidth <= el.clientWidth + 1)).toBe(true);
});

test('API token fields stack in a split window on a wide desktop', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 1150, height: 850 });
  await page.route('**/api/auth/api-tokens', route => json(route, 200, { tokens: [] }));
  await page.route('**/api/cases?**', route => json(route, 200, []));
  await page.goto('/settings?tab=api-tokens');
  const name = page.getByLabel('Token name', { exact: true });
  const date = page.getByLabel('Expires (optional)', { exact: true });
  await expect(name).toBeVisible();
  await name.fill('Example');
  await page.getByRole('button', { name: 'Open Octipus launcher' }).click();
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  await launcher.getByRole('searchbox').fill('cases');
  await launcher.getByRole('button', { name: 'Open Cases beside', exact: true }).click();
  await expect(page.getByRole('region', { name: 'Cases pane' })).toBeVisible();
  await expect(name).toHaveValue('Example');
  await expect.poll(async () => (await date.boundingBox())!.y - (await name.boundingBox())!.y).toBeGreaterThan(20);
});
