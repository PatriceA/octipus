import { json } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { openProject } from './fixtures/threads';
import { serve } from './fixtures/todo-notes-server';

const item = (over: Record<string, unknown>) => ({
  kind: 'chat', group: 'needs_you', queued: false, finishedAt: null, updatedAt: '2026-12-20T10:00:00Z', sessions: [], ...over,
});

test('Today and the bell show the same list, naming the other workspace', async ({ authenticatedPage: page }) => {
  await serve(page, { tasks: [] });
  await openProject(page);
  await page.route('**/api/me/needs-you', route => json(route, 200, { warnings: [], items: [
    item({ id: 'here', title: 'Fix the gate', activity: 'Waiting for your answer.', sessionId: 'here', workspaceId: 'ws-solar' }),
    item({ id: 'there', title: 'Water the plants', activity: 'The last run failed.', sessionId: 'there', workspaceId: 'ws-garden' }),
  ] }));
  await page.goto('/today');
  const today = page.getByTestId('today-needs-you');
  await expect(today.getByRole('link')).toHaveText([/^Fix the gateWaiting for your answer\.$/, /^Water the plantsGarden · The last run failed\.$/]);
  await expect(today.getByRole('link').last()).toHaveAttribute('href', '/chat?session=there&workspace=ws-garden');

  await page.getByRole('button', { name: 'Notifications (2 need you)' }).click();
  // Today's section carries the same name: the bell's is the one in the header.
  const bell = page.locator('header').getByRole('region', { name: 'Needs you' });
  await expect(bell.getByRole('link')).toHaveText([/Fix the gate/, /Water the plants/]);
});

test('nothing waiting leaves Today and the bell as they were', async ({ authenticatedPage: page }) => {
  await serve(page, { tasks: [] });
  await page.goto('/today');
  await expect(page.getByRole('heading', { name: 'Today', level: 1 })).toBeVisible();
  await expect(page.getByTestId('today-needs-you')).toHaveCount(0);
  await page.getByRole('button', { name: /^Notifications/ }).click();
  await expect(page.getByText('open inbox →')).toBeVisible();
  await expect(page.getByText('needs you', { exact: true })).toHaveCount(0);
});
