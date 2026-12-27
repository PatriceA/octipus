import type { Page } from '@playwright/test';
import { test, expect } from './fixtures/auth';
import { stubAllDefaults } from './fixtures/api-stubs';

const SID = '5b1f4a52-6f0a-4f43-9a55-0c0f3a3f7a01';
const proposal = (triggerConfig: Record<string, unknown>) => ({
  id: 'h1', name: 'Weekly report', trigger: 'schedule', action: 'spawn_agent', isEnabled: false, executionCount: 0,
  actionConfig: { agentPrompt: 'Write the weekly report.' },
  triggerConfig: { ...triggerConfig, proposal: { sessionId: SID, reason: 'You said you write it every Monday.' } },
});

async function openChat(page: Page, hook: unknown) {
  const writes: Array<{ method: string; body: unknown }> = [];
  await stubAllDefaults(page);
  await page.route('**/api/hooks', (route) => route.fulfill({ json: { hooks: [{ ...proposal({}), id: 'h0', triggerConfig: { proposal: { sessionId: 'other', reason: 'x' } }, name: 'Elsewhere' }, hook] } }));
  await page.route('**/api/hooks/h1', (route) => {
    writes.push({ method: route.request().method(), body: route.request().postDataJSON() });
    return route.fulfill({ json: { nextRunAt: '2027-01-04T08:00:00.000Z' } });
  });
  await page.goto(`/chat?session=${SID}`);
  return { writes, card: page.getByRole('region', { name: 'Schedule this job?' }) };
}

test('a proposed schedule runs only after a click, at the time shown', async ({ authenticatedPage: page }) => {
  const { writes, card } = await openChat(page, proposal({ cronExpression: '0 9 * * 1' }));
  await expect(card).toContainText('Weekly report');
  await expect(card).toContainText('You said you write it every Monday.');
  await expect(card).toContainText('Write the weekly report.');
  await expect(page.getByText('Elsewhere')).toHaveCount(0);
  expect(writes).toEqual([]);
  await card.getByRole('button', { name: 'Schedule', exact: true }).click();
  await expect(page.getByText('Scheduled: Weekly report.')).toBeVisible();
  expect(writes).toEqual([{ method: 'PATCH', body: { isEnabled: true, triggerConfig: { cronExpression: '0 9 * * 1' }, maxExecutions: null } }]);
});

test('no thanks deletes the proposal', async ({ authenticatedPage: page }) => {
  const { writes, card } = await openChat(page, proposal({ cronExpression: '0 9 * * 1' }));
  await card.getByRole('button', { name: 'No thanks' }).click();
  await expect(page.getByText('Not scheduled.')).toBeVisible();
  expect(writes.map((w) => w.method)).toEqual(['DELETE']);
});

test('a time that has passed must be changed first', async ({ authenticatedPage: page }) => {
  const { writes, card } = await openChat(page, proposal({ scheduledAt: '2020-01-01T09:00:00.000Z' }));
  await card.getByRole('button', { name: 'Schedule', exact: true }).click();
  await expect(card.getByRole('alert')).toContainText('This time has passed');
  await card.getByRole('button', { name: 'Change' }).click();
  await card.getByRole('button', { name: /^Preset/ }).click();
  await card.getByRole('button', { name: /9.*(AM|:00)/i }).first().click();
  await card.getByRole('button', { name: 'Schedule', exact: true }).click();
  await expect(page.getByText('Scheduled: Weekly report.')).toBeVisible();
  expect(writes).toHaveLength(1);
});

test('a proposal that is gone is not reported as scheduled', async ({ authenticatedPage: page }) => {
  const { card } = await openChat(page, proposal({ cronExpression: '0 9 * * 1' }));
  await page.route('**/api/hooks/h1', (route) => route.fulfill({ json: { error: 'Hook not found' } }));
  await card.getByRole('button', { name: 'Schedule', exact: true }).click();
  await expect(card.getByRole('alert')).toContainText('no longer there');
});

test('a schedule the words cannot say in full is shown as its expression', async ({ authenticatedPage: page }) => {
  for (const [cronExpression, shown] of [
    ['0 9 1 * *', '0 9 1 * *'],
    ['*/15 9-17 * * 1-5', '*/15 9-17 * * 1-5'],
    ['0 9,17 * * *', '0 9,17 * * *'],
    ['0 9 * * 6,7', 'Sat, Sun at 09:00'],
    ['* 9 * * *', 'Every day at 09:00'],
  ]) {
    const { card } = await openChat(page, proposal({ cronExpression }));
    await expect(card).toContainText(shown);
    if (shown === cronExpression) await expect(card).not.toContainText('Every');
  }
});
