import { test, expect } from './fixtures/auth';
import { json } from './fixtures/api-stubs';
import { stubGateway } from './fixtures/gateway';

test('a session asks the owner directly inside Companion and receives only the chosen answer', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  await page.route('**/api/companion/settings', route => json(route, 200, {
    enabled: true, modelName: 'supervisor', supervisorSessionId: 'session-supervisor',
  }));
  await page.route('**/api/sessions/session-supervisor/messages**', route => json(route, 200, { messages: [] }));
  await page.route('**/api/sessions/desk?view=live', route => json(route, 200, {
    observedAt: new Date().toISOString(), warnings: [],
    sessions: [{ id: 'worker', title: 'Release notes', running: true, queued: 0, needsInput: true, pipeline: null }],
  }));
  await page.goto('/settings?tab=appearance');
  await expect.poll(() => gateway.subscribed()).toBeGreaterThan(0);
  await page.getByRole('button', { name: 'Open Octipus companion' }).click();
  const dialog = page.getByRole('dialog', { name: 'Octipus companion' });
  await expect(dialog.getByText('Release notes')).toBeVisible();
  const card = dialog.getByRole('region', { name: 'Session approval' });
  const question = { kind: 'gate', summary: 'Change scope', question: 'Implement locally?' };
  gateway.event('agent.approval_required', { ...question, requestId: 'foreign', workspaceId: 'other' }, 'worker');
  gateway.event('agent.approval_required', { ...question, requestId: 'real' }, 'worker');
  await expect(card.getByText('Implement locally?')).toBeVisible();
  await expect(card.getByRole('link')).toHaveAttribute('href', /session=worker/);
  const responses = () => gateway.sent.filter(message => message.type === 'approval.respond');
  expect(responses()).toEqual([]);
  await card.getByRole('button', { name: 'Decline' }).click();
  await expect.poll(responses).toEqual([{ type: 'approval.respond', requestId: 'real', approved: false, response: 'denied' }]);
  gateway.event('approval.resolved', { requestId: 'real' }, 'worker');
  await expect(card).toHaveCount(0);
  gateway.event('agent.approval_required', { ...question, requestId: 'next', options: ['Local only', 'Test only'] }, 'worker');
  await card.getByRole('button', { name: 'Local only' }).click();
  await expect.poll(() => responses()[1]).toEqual({ type: 'approval.respond', requestId: 'next', approved: true, response: 'Local only' });
});
