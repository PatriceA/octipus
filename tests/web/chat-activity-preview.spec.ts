import { expect, test } from './fixtures/auth';
import { json } from './fixtures/api-stubs';
import { stubGateway } from './fixtures/gateway';

test('desktop activity shows live work, tool details, queue order and the request in its own session', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  const gateway = await stubGateway(page);
  await page.goto('/chat?session=sess-1');
  await expect(page).toHaveURL(/\/chat\?session=sess-1$/);
  const strip = page.getByRole('region', { name: 'Chat activity' });
  await expect.poll(() => gateway.sent.some(message => message.type === 'subscribe' && message.resources?.includes('chat:inbox'))).toBe(true);
  await expect(strip).toHaveCount(0);

  gateway.event('agent.spawned', { agentId: 'researcher', role: 'research', model: 'test-model' }, 'sess-1');
  gateway.event('agent.action', { agentId: 'researcher', toolCalls: [{ id: 'tool-1', name: 'read_file', title: 'Read project brief' }] }, 'sess-1');
  gateway.event('agent.blocked', { agentId: 'researcher', reason: 'waiting for a child', blockedForMs: 20000 }, 'sess-1');
  await expect(strip.getByRole('status')).toContainText('Waiting for a child');
  await expect(strip.getByRole('status')).toContainText('research');
  await expect(page.getByTestId('chat-timeline').getByText('Read project brief')).toHaveCount(0);
  const inspector = page.getByRole('dialog', { name: 'Session tools' });
  await strip.getByRole('button', { name: 'View activity' }).click();
  await inspector.locator('summary').filter({ hasText: 'research' }).click();
  await expect(inspector.getByText('1 tool call', { exact: true })).toBeVisible();
  await expect(inspector.getByText('Read project brief', { exact: true })).toBeVisible();
  await inspector.getByRole('button', { name: 'Close session tools' }).click();

  const composer = page.getByPlaceholder('Send a message or change direction...');
  await composer.fill('Check the delivery date');
  await composer.press('Enter');
  await expect.poll(() => gateway.sent.find(message => message.type === 'chat.send')?.turnId).toBeTruthy();
  const turnId = gateway.sent.find(message => message.type === 'chat.send')?.turnId;
  gateway.event('agent.iteration', { agentId: 'researcher', iteration: 2 }, 'sess-1');
  gateway.send({ type: 'chat.delivery', sessionId: 'sess-1', turnId, mode: 'auto', outcome: 'queued', ahead: 1 });
  await expect(strip.getByRole('status')).toContainText('Queued');
  gateway.event('chat.response', { response: { response: 'Earlier answer' } }, 'sess-1');
  await expect(strip.getByRole('status')).toContainText('Working');
  gateway.event('chat.response', { turnId, response: { outcome: 'failed', response: 'Model connection failed' } }, 'sess-1');
  await expect(strip.getByRole('status')).toContainText('Failed');
  await strip.getByRole('button', { name: 'View activity' }).click();
  await expect(inspector.getByText('Model connection failed', { exact: true })).toBeHidden();
  await inspector.locator('summary').filter({ hasText: 'Session updates' }).click();
  await expect(inspector.getByText('Model connection failed', { exact: true })).toBeVisible();
  await inspector.getByRole('button', { name: 'Close session tools' }).click();

  await composer.fill('Please try again');
  await composer.press('Enter');
  await expect.poll(() => gateway.sent.filter(message => message.type === 'chat.send').length).toBe(2);
  const retryTurnId = gateway.sent.filter(message => message.type === 'chat.send').at(-1)?.turnId;
  await expect(strip.getByRole('status')).toContainText('Working');
  gateway.send({ type: 'error', sessionId: 'sess-1', turnId: 'different-turn', code: 'RATE_LIMITED', message: 'Different send' });
  await expect(strip.getByRole('status')).toContainText('Working');
  gateway.send({ type: 'error', sessionId: 'sess-1', turnId: retryTurnId, code: 'FORBIDDEN', message: 'This session is read only' });
  await expect(strip.getByRole('status')).toContainText('Failed');
  await strip.getByRole('button', { name: 'View activity' }).click();
  await inspector.locator('summary').filter({ hasText: 'Session updates' }).click();
  await expect(inspector.getByText('This session is read only', { exact: true })).toBeVisible();
  await inspector.getByRole('button', { name: 'Close session tools' }).click();

  gateway.event('permission.request', { requestId: 'unknown-request', toolId: 'read_file', action: 'Other workspace request' }, 'unlisted-session');
  gateway.event('permission.request', { requestId: 'other-request', toolId: 'read_file', action: 'Inspect the release checklist' }, 'sess-2');
  await expect(strip.getByRole('link', { name: 'Open request session' })).toHaveAttribute('href', '/chat?session=sess-2&workspace=ws-1');
  await expect(strip.getByText('2 sessions need a response')).toHaveCount(0);
  await strip.getByRole('link', { name: 'Open request session' }).click();
  await expect(page).toHaveURL(/session=sess-2$/);
  await expect(strip.getByRole('status')).toHaveText('Waiting for approval');
  await strip.getByRole('button', { name: 'Review request' }).click();
  await expect(page.getByLabel('Requests for this conversation')).toBeFocused();
  await expect(page.getByText('Inspect the release checklist', { exact: true })).toBeVisible();
});

test('preview reviews a verified direct session outside the list and keeps an empty conversation clear', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  gateway.setPending({ requests: [{ requestId: 'direct-request', sessionId: 'direct-session', toolId: 'read_file', toolName: 'Read file', action: 'Inspect the draft' }] });
  await page.route('**/api/sessions', route => json(route, 200, { sessions: [] }));
  await page.route('**/api/sessions/direct-session/messages**', route => json(route, 200, { messages: [] }));
  await page.goto('/chat');
  await expect(page.getByTestId('current-session-title')).toHaveText('Choose a conversation');
  await expect.poll(() => gateway.subscribed()).toBeGreaterThan(0);
  await expect(page.getByText('Inspect the draft', { exact: true })).toHaveCount(0);

  await page.goto('/chat?session=direct-session');
  const strip = page.getByRole('region', { name: 'Chat activity' });
  await expect(strip.getByRole('status')).toHaveText('Waiting for approval');
  await expect(strip.getByRole('button', { name: 'Review request' })).toBeVisible();
  await expect(page.getByText('Inspect the draft', { exact: true })).toBeVisible();
});

test('quiet work stays visible until a request, a wait or a reply takes its place', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  await page.goto('/chat?session=sess-1');
  await expect.poll(() => gateway.subscribed()).toBeGreaterThan(0);
  const strip = page.getByRole('region', { name: 'Chat activity' });
  const input = page.getByPlaceholder('Send a message or change direction...');
  await input.fill('Check the quarterly report');
  await input.press('Enter');
  const signal = strip.getByRole('button', { name: 'Pause work animation' });
  await expect(signal).toBeVisible();
  expect(await signal.evaluate(node => node.getAnimations({ subtree: true }).length)).toBeGreaterThan(0);
  await signal.click();
  const resume = strip.getByRole('button', { name: 'Resume work animation' });
  await expect.poll(() => resume.evaluate(node => node.getAnimations({ subtree: true }).every(a => a.playState === 'paused'))).toBe(true);
  await resume.click();
  gateway.event('agent.spawned', { agentId: 'researcher', role: 'research', model: 'test-model' }, 'sess-1');
  gateway.event('agent.action', { agentId: 'researcher', toolCalls: [{ id: 'tool-1', name: 'read_file', title: 'Read project brief' }] }, 'sess-1');
  await expect(strip.getByText('Read project brief')).toBeVisible();
  await page.setViewportSize({ width: 390, height: 844 });
  await expect(signal).toBeInViewport();
  await page.emulateMedia({ reducedMotion: 'reduce' });
  await expect(signal).toBeHidden();
  await expect(strip.getByRole('status')).toContainText('Working');
  expect(await strip.evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);
  await page.emulateMedia({ reducedMotion: 'no-preference' });
  gateway.event('agent.blocked', { agentId: 'researcher', reason: 'waiting for a child' }, 'sess-1');
  await expect(signal).toHaveCount(0);
  gateway.event('agent.completed', { agentId: 'researcher', status: 'completed' }, 'sess-1');
  gateway.event('chat.response', { response: { response: 'Here are the totals.' } }, 'sess-1');
  await expect(page.getByText('Reply received', { exact: true })).toBeVisible();
  await expect(strip.getByRole('status')).toHaveCount(0);
});
