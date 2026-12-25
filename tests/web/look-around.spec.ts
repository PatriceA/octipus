import { json } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';
import { serve } from './fixtures/todo-notes-server';

const card = { id: 's1', title: 'Draft the release notes', why: 'Due tomorrow.', ask: 'Draft the release notes for me', link: '/today?task=t1' };
const other = { id: 's2', title: 'Plan the announcement', why: 'The release is close.', ask: 'Help me plan the announcement', link: null };

test('Today shows the cards, sends an accepted one as typed and drops a dismissed one', async ({ authenticatedPage: page }) => {
  let open = [card, other];
  const decided: unknown[] = [];
  const sent: unknown[] = [];
  await stubGateway(page);
  await serve(page, { tasks: [] });
  await page.route('**/api/companion/settings', route => json(route, 200, { supervisorSessionId: 'sess-1', modelName: 'm', enabled: true }));
  await page.route('**/api/companion/suggestions', route => json(route, 200, { enabled: true, lastRunAt: null, lastError: null, suggestions: open }));
  await page.route('**/api/companion/suggestions/*', route => {
    const id = new URL(route.request().url()).pathname.split('/').pop();
    decided.push({ id, ...route.request().postDataJSON() });
    const found = open.find(c => c.id === id);
    open = open.filter(c => c.id !== id);
    return json(route, 200, { ask: found?.ask });
  });
  await page.route('**/api/chat', route => {
    sent.push(route.request().postDataJSON());
    return json(route, 200, { response: 'Done.' });
  });
  await page.goto('/today');

  const list = page.getByTestId('today-suggestions');
  const first = list.getByRole('listitem', { name: card.title });
  // The words that would be sent are on the card before anything is sent.
  await expect(first).toContainText(card.ask);
  await first.getByRole('button', { name: 'Ask this' }).click();
  await expect(list.getByRole('status')).toContainText('Asked: “Draft the release notes for me”');
  await expect.poll(() => sent).toEqual([{ sessionId: 'sess-1', message: card.ask, outputMode: 'inline' }]);

  await list.getByRole('listitem', { name: other.title }).getByRole('button', { name: 'Never suggest this' }).click();
  await expect(list.getByRole('listitem', { name: other.title })).toHaveCount(0);
  expect(decided).toEqual([{ id: 's1', action: 'accept' }, { id: 's2', action: 'dismiss' }]);
});

test('Today has no section when there is nothing to suggest, and the switch says why the last run failed', async ({ authenticatedPage: page }) => {
  const saved: unknown[] = [];
  let enabled = true;
  await stubGateway(page);
  await serve(page, { tasks: [] });
  await page.route('**/api/companion/suggestions', route => {
    if (route.request().method() === 'PUT') {
      saved.push(route.request().postDataJSON());
      enabled = (route.request().postDataJSON() as { enabled: boolean }).enabled;
      return json(route, 200, { enabled });
    }
    return json(route, 200, { enabled, lastRunAt: null, lastError: 'The Companion model is not available', suggestions: [] });
  });
  await page.goto('/today');
  await expect(page.getByTestId('today-todos')).toBeVisible();
  await expect(page.getByTestId('today-suggestions')).toHaveCount(0);

  await page.goto('/companion?view=supervision');
  const region = page.getByRole('region', { name: 'Look-around suggestions' });
  await expect(region).toContainText('The last look-around failed: The Companion model is not available');
  await region.getByRole('checkbox').click();
  await expect.poll(() => saved).toEqual([{ enabled: false }]);
});

test('a suggestion whose turn was refused says so', async ({ authenticatedPage: page }) => {
  await stubGateway(page);
  await serve(page, { tasks: [] });
  await page.route('**/api/companion/settings', route => json(route, 200, { supervisorSessionId: 'sess-1', modelName: 'm', enabled: true }));
  await page.route('**/api/companion/suggestions', route => json(route, 200, { enabled: true, lastRunAt: null, lastError: null, suggestions: [card] }));
  await page.route('**/api/companion/suggestions/*', route => json(route, 200, { ask: card.ask }));
  await page.route('**/api/chat', route => json(route, 200, { response: 'This session used up its token budget.', outcome: 'failed' }));
  await page.goto('/today');
  const list = page.getByTestId('today-suggestions');
  await list.getByRole('button', { name: 'Ask this' }).click();
  await expect(list.getByRole('status')).toContainText('“Draft the release notes for me” was not done: This session used up its token budget.');
});
