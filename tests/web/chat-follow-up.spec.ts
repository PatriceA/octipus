import type { Page } from '@playwright/test';
import { selectChatSession } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { type GatewayStub, stubGateway } from './fixtures/gateway';

/**
 * Steering v2 S7: follow-ups while a turn runs. Enter sends with the default
 * (steer), Ctrl+Enter does the other one, Ctrl+Shift+Enter steers the first
 * queued message; queued messages are cards above the composer; steers carry
 * a badge until the root reads them; Stop puts unread text back.
 */

const SESSION = 'sess-1';

async function startTurn(page: Page): Promise<{ gateway: GatewayStub; input: ReturnType<Page['getByPlaceholder']> }> {
  const gateway = await stubGateway(page);
  await page.goto('/chat');
  await selectChatSession(page, SESSION);
  await expect.poll(() => gateway.subscribed()).toBe(1);
  const input = page.getByPlaceholder(/send a message/i).first();
  await input.fill('Investigate the regression');
  await input.press('Enter');
  await expect.poll(() => gateway.sent.filter(m => m.type === 'chat.send').length).toBe(1);
  const first = gateway.sent.find(m => m.type === 'chat.send')!;
  expect(first.mode).toBeUndefined();
  gateway.send({ type: 'chat.delivery', sessionId: SESSION, mode: 'auto', outcome: 'queued', ahead: 0, turnId: first.turnId });
  await expect(page.getByRole('button', { name: 'Stop' })).toBeVisible();
  return { gateway, input };
}

const sends = (gateway: GatewayStub) => gateway.sent.filter(m => m.type === 'chat.send');

test('Enter steers, Ctrl+Enter queues, and holding Ctrl shows it on the Send button', async ({ authenticatedPage: page }) => {
  const { gateway, input } = await startTurn(page);
  const send = page.getByRole('button', { name: 'Send message', exact: true });
  await input.fill('Also check the logs');
  await expect(send).toHaveAttribute('data-follow-up', 'steer');
  // The live tests and scripts find it by its title, turn or no turn.
  await expect(page.getByTitle('Send message', { exact: true })).toBeVisible();
  await page.keyboard.down('Control');
  await expect(send).toHaveAttribute('data-follow-up', 'queue');
  await page.keyboard.up('Control');
  await expect(send).toHaveAttribute('data-follow-up', 'steer');

  await input.press('Enter');
  await expect.poll(() => sends(gateway).length).toBe(2);
  expect(sends(gateway)[1]).toMatchObject({ content: 'Also check the logs', mode: 'auto' });
  await input.fill('Then write the summary');
  await input.press('Control+Enter');
  await expect.poll(() => sends(gateway).length).toBe(3);
  expect(sends(gateway)[2]).toMatchObject({ content: 'Then write the summary', mode: 'queue' });
  // Shift+Enter is still a new line.
  await input.fill('line one');
  await input.press('Shift+Enter');
  await expect.poll(() => sends(gateway).length).toBe(3);
});

test('a steer waits to be read until the root says so; an unconfirmed one says that', async ({ authenticatedPage: page }) => {
  const { gateway, input } = await startTurn(page);
  await input.fill('Use the staging database');
  await input.press('Enter');
  await expect.poll(() => sends(gateway).length).toBe(2);
  const steer = sends(gateway)[1];
  gateway.send({ type: 'chat.delivery', sessionId: SESSION, mode: 'auto', outcome: 'steered', turnId: steer.turnId });
  const badge = page.getByTestId('chat-timeline').getByTestId('steer-badge');
  await expect(badge).toHaveText('Steer · waiting to be read');
  // A CLI names the batch it took, then says it read it.
  gateway.event('chat.steering', { agentId: 'root', stage: 'submitted', id: 'batch-1', count: 1 }, SESSION);
  await expect(badge).toHaveText('Steer · waiting to be read');
  gateway.event('chat.steering', { agentId: 'root', stage: 'read', id: 'batch-1' }, SESSION);
  await expect(badge).toHaveText('Sent mid-turn');

  await input.fill('And skip the migrations');
  await input.press('Enter');
  await expect.poll(() => sends(gateway).length).toBe(3);
  gateway.send({ type: 'chat.delivery', sessionId: SESSION, mode: 'auto', outcome: 'steered', turnId: sends(gateway)[2].turnId,
    reason: 'The turn ended just as it took this message; it may not have been acted on.' });
  await expect(page.getByTestId('chat-timeline').getByTestId('steer-badge').filter({ hasText: 'Delivery not confirmed' })).toBeVisible();
});

test('queued messages are cards: edit, delete, steer now, reorder and Ctrl+Shift+Enter', async ({ authenticatedPage: page }) => {
  const { gateway, input } = await startTurn(page);
  for (const text of ['First follow-up', 'Second follow-up']) {
    await input.fill(text);
    await input.press('Control+Enter');
  }
  await expect.poll(() => sends(gateway).length).toBe(3);
  const [a, b] = sends(gateway).slice(1);
  const item = (id: string, frame: Record<string, any>, position: number) => ({
    id, content: frame.content, status: 'pending', position, mode: 'queue', hasFiles: false, createdAt: new Date().toISOString(), turnId: frame.turnId,
  });
  const ids = ['00000000-0000-4000-8000-00000000000a', '00000000-0000-4000-8000-00000000000b'];
  gateway.send({ type: 'chat.delivery', sessionId: SESSION, mode: 'queue', outcome: 'queued', ahead: 1, turnId: a.turnId, followupId: ids[0] });
  gateway.send({ type: 'chat.delivery', sessionId: SESSION, mode: 'queue', outcome: 'queued', ahead: 2, turnId: b.turnId, followupId: ids[1] });
  gateway.event('chat.queue.updated', { sessionId: SESSION, items: [item(ids[0], a, 0), item(ids[1], b, 1)] }, SESSION);

  const cards = page.getByRole('region', { name: 'Queued messages' });
  await expect(cards.getByRole('listitem')).toHaveCount(2);
  // A card stands in for its message until it starts.
  await expect(page.getByTestId('chat-timeline').getByText('First follow-up', { exact: true })).toHaveCount(0);

  const first = cards.getByRole('listitem', { name: 'Queued: First follow-up' });
  await first.getByRole('button', { name: 'Edit queued message' }).click();
  await expect.poll(() => gateway.sent.find(m => m.type === 'chat.queue.edit')).toMatchObject({ id: ids[0], action: 'hold', sessionId: SESSION });
  await first.getByRole('textbox', { name: 'Edit queued message' }).fill('First follow-up, edited');
  await first.getByRole('button', { name: 'Save' }).click();
  await expect.poll(() => gateway.sent.filter(m => m.type === 'chat.queue.edit').at(-1)).toMatchObject({ id: ids[0], action: 'save', content: 'First follow-up, edited' });

  await first.getByRole('button', { name: 'Reorder: arrow keys move it' }).press('ArrowDown');
  await expect.poll(() => gateway.sent.find(m => m.type === 'chat.queue.reorder')).toMatchObject({ ids: [ids[1], ids[0]] });

  await cards.getByRole('listitem', { name: 'Queued: Second follow-up' }).getByRole('button', { name: 'Steer now' }).click();
  await expect.poll(() => gateway.sent.find(m => m.type === 'chat.queue.promote')).toMatchObject({ id: ids[1] });

  await input.fill('');
  await input.press('Control+Shift+Enter');
  await expect.poll(() => gateway.sent.filter(m => m.type === 'chat.queue.promote').length).toBe(2);

  await cards.getByRole('listitem', { name: /Queued: First follow-up/ }).getByRole('button', { name: 'Delete queued message' }).click();
  await expect.poll(() => gateway.sent.find(m => m.type === 'chat.queue.cancel')).toMatchObject({ id: ids[0] });
  // Its cancellation is not the running turn's error.
  gateway.event('chat.error', { error: 'Cancelled before it ran', cancelled: true, turnId: a.turnId, followupId: ids[0] }, SESSION);
  gateway.event('chat.queue.updated', { sessionId: SESSION, items: [item(ids[1], b, 1)] }, SESSION);
  await expect(cards.getByRole('listitem')).toHaveCount(1);
  await expect(page.getByTestId('chat-timeline').getByText('Cancelled before it ran')).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Stop' })).toBeVisible();
});

test('a turn that takes no steer offers Stop & send', async ({ authenticatedPage: page }) => {
  const { gateway, input } = await startTurn(page);
  await input.fill('Change of plan');
  await input.press('Enter');
  await expect.poll(() => sends(gateway).length).toBe(2);
  const frame = sends(gateway)[1];
  const id = '00000000-0000-4000-8000-0000000000c1';
  const reason = 'This agent reads new messages only between turns; it runs next.';
  gateway.send({ type: 'chat.delivery', sessionId: SESSION, mode: 'auto', outcome: 'queued', ahead: 1, reason, turnId: frame.turnId, followupId: id });
  gateway.event('chat.queue.updated', { sessionId: SESSION, items: [{ id, content: frame.content, status: 'pending', position: 0, mode: 'auto', hasFiles: false, createdAt: new Date().toISOString(), turnId: frame.turnId }] }, SESSION);
  const card = page.getByRole('region', { name: 'Queued messages' }).getByRole('listitem');
  await expect(card.getByText(reason)).toBeVisible();
  await expect(card.getByRole('button', { name: 'Steer now' })).toHaveCount(0);
  await card.getByRole('button', { name: 'Stop & send' }).click();
  await expect.poll(() => gateway.sent.find(m => m.type === 'chat.queue.promote')).toMatchObject({ id, restart: true, sessionId: SESSION });
});

test('a message kept for the starting turn joins it once it runs (S5 point 5)', async ({ authenticatedPage: page }) => {
  const { gateway, input } = await startTurn(page);
  await input.fill('Use the staging database');
  await input.press('Enter');
  await expect.poll(() => sends(gateway).length).toBe(2);
  const frame = sends(gateway)[1];
  const id = '00000000-0000-4000-8000-0000000000c5';
  const reason = 'The turn is still starting: your message joins it once it runs.';
  gateway.send({ type: 'chat.delivery', sessionId: SESSION, mode: 'auto', outcome: 'queued', ahead: 1, reason, parked: true, turnId: frame.turnId, followupId: id });
  gateway.event('chat.queue.updated', { sessionId: SESSION, items: [{ id, content: frame.content, status: 'pending', position: 0, mode: 'auto', hasFiles: false, createdAt: new Date().toISOString(), turnId: frame.turnId }] }, SESSION);
  const card = page.getByRole('region', { name: 'Queued messages' }).getByRole('listitem');
  await expect(card).toHaveCount(1);
  // It is going to join this turn: nothing to stop for.
  await expect(card.getByRole('button', { name: 'Stop & send' })).toHaveCount(0);
  // Not a turn of its own: the session still shows the running one.
  await expect(page.getByRole('region', { name: 'Chat activity' }).getByRole('status')).toHaveText('Working');
  // The turn runs and the server steers it in.
  gateway.event('chat.queue.updated', { sessionId: SESSION, items: [] }, SESSION);
  gateway.event('chat.message', { role: 'user', content: frame.content, injected: true, promoted: true, messageId: 'm-5', turnId: frame.turnId }, SESSION, { source: 'steer:conn-1' });
  const timeline = page.getByTestId('chat-timeline');
  await expect(timeline.getByTestId('steer-badge')).toHaveText('Steer · waiting to be read');
  await expect(timeline.getByText('Use the staging database')).toHaveCount(1);
  await expect(page.getByRole('region', { name: 'Queued messages' })).toHaveCount(0);
});

test('a parked message the turn refused offers Stop & send', async ({ authenticatedPage: page }) => {
  const { gateway, input } = await startTurn(page);
  await input.fill('Use the staging database');
  await input.press('Enter');
  await expect.poll(() => sends(gateway).length).toBe(2);
  const frame = sends(gateway)[1];
  const id = '00000000-0000-4000-8000-0000000000c6';
  gateway.send({ type: 'chat.delivery', sessionId: SESSION, mode: 'auto', outcome: 'queued', ahead: 1, reason: 'The turn is still starting: your message joins it once it runs.', parked: true, turnId: frame.turnId, followupId: id });
  gateway.event('chat.queue.updated', { sessionId: SESSION, items: [{ id, content: frame.content, status: 'pending', position: 0, mode: 'auto', hasFiles: false, createdAt: new Date().toISOString(), turnId: frame.turnId }] }, SESSION);
  const card = page.getByRole('region', { name: 'Queued messages' }).getByRole('listitem');
  await expect(card.getByRole('button', { name: 'Stop & send' })).toHaveCount(0);
  const reason = 'The running agent cannot take guidance.';
  gateway.send({ type: 'chat.delivery', sessionId: SESSION, mode: 'auto', outcome: 'queued', unparked: true, reason, turnId: frame.turnId, followupId: id });
  await expect(card.getByText(reason)).toBeVisible();
  await expect(card.getByRole('button', { name: 'Stop & send' })).toBeVisible();
  // The turn still runs: the second answer changes nothing else.
  await expect(page.getByRole('button', { name: 'Stop', exact: true })).toBeVisible();
});

test('Stop puts what the agent had not read back in the composer', async ({ authenticatedPage: page }) => {
  const { gateway, input } = await startTurn(page);
  await input.fill('Prefer the smaller fix');
  await input.press('Enter');
  await expect.poll(() => sends(gateway).length).toBe(2);
  gateway.send({ type: 'chat.delivery', sessionId: SESSION, mode: 'auto', outcome: 'steered', turnId: sends(gateway)[1].turnId });
  await expect(page.getByTestId('chat-timeline').getByTestId('steer-badge')).toHaveText('Steer · waiting to be read');
  await page.getByRole('button', { name: 'Stop' }).click();
  await expect.poll(() => gateway.sent.find(m => m.type === 'session.stop')).toMatchObject({ sessionId: SESSION });
  gateway.event('session.stopped', { stopped: 1, dropped: 0 }, SESSION);
  await expect(input).toHaveValue('Prefer the smaller fix');
  await expect(page.getByTestId('chat-timeline').getByText(/back in the composer/)).toBeVisible();
  await expect(page.getByTestId('chat-timeline').getByTestId('steer-badge')).toHaveCount(0);
});

test('the default follow-up is kept per device, and a conversation can have its own', async ({ authenticatedPage: page }) => {
  const { gateway, input } = await startTurn(page);
  await page.getByRole('button', { name: 'Enter: Steer' }).click();
  const setting = page.getByRole('dialog', { name: 'Follow-up default' });
  await expect(setting).not.toContainText(/interrupt/i);
  await setting.getByRole('radio', { name: /Queue/ }).check();
  await expect.poll(() => page.evaluate(() => localStorage.getItem('octipus.followUp.default'))).toBe('queue');
  await input.fill('After this, deploy');
  await input.press('Enter');
  await expect.poll(() => sends(gateway).length).toBe(2);
  expect(sends(gateway)[1]).toMatchObject({ mode: 'queue' });

  await setting.getByRole('checkbox', { name: 'Only for this conversation' }).check();
  await setting.getByRole('radio', { name: /Steer/ }).check();
  await expect.poll(() => page.evaluate((sid) => localStorage.getItem(`octipus.followUp.session.${sid}`), SESSION)).toBe('steer');
  expect(await page.evaluate(() => localStorage.getItem('octipus.followUp.default'))).toBe('queue');
});

test('a steer the turn never read goes back to the queue as a card (S8)', async ({ authenticatedPage: page }) => {
  const { gateway, input } = await startTurn(page);
  await input.fill('Use the staging database');
  await input.press('Enter');
  await expect.poll(() => sends(gateway).length).toBe(2);
  const steer = sends(gateway)[1];
  gateway.send({ type: 'chat.delivery', sessionId: SESSION, mode: 'auto', outcome: 'steered', turnId: steer.turnId });
  const timeline = page.getByTestId('chat-timeline');
  await expect(timeline.getByTestId('steer-badge')).toHaveText('Steer · waiting to be read');
  // The turn failed before reading it: it is the queue's now.
  const id = '00000000-0000-4000-8000-00000000000c';
  gateway.event('chat.steering', { agentId: 'root', stage: 'returned', messageId: 'm-2', turnId: steer.turnId, followupId: id }, SESSION);
  gateway.event('chat.queue.updated', { sessionId: SESSION, items: [{
    id, content: 'Use the staging database', status: 'pending', position: 1, mode: 'auto', hasFiles: false, createdAt: new Date().toISOString(), turnId: steer.turnId,
  }] }, SESSION);
  await expect(timeline.getByTestId('steer-badge')).toHaveCount(0);
  await expect(timeline.getByText('back in the queue and runs on its own', { exact: false })).toBeVisible();
  const cards = page.getByRole('region', { name: 'Queued messages' });
  await expect(cards.getByRole('listitem', { name: 'Queued: Use the staging database' })).toBeVisible();
  await expect(timeline.getByText('Use the staging database', { exact: true })).toHaveCount(0);
  // A read receipt that comes later is not this one's.
  gateway.event('chat.steering', { agentId: 'root', stage: 'read', count: 1 }, SESSION);
  await expect(timeline.getByTestId('steer-badge')).toHaveCount(0);
});

test('another tab drops its copy of a steer that went back to the queue (S8)', async ({ authenticatedPage: page }) => {
  const { gateway } = await startTurn(page);
  const timeline = page.getByTestId('chat-timeline');
  // Steered from another tab: shown here by its stored row.
  gateway.event('chat.message', { role: 'user', content: 'Sent from the phone', injected: true, messageId: 'm-9', turnId: 'phone-1' }, SESSION, { source: 'steer:phone' });
  await expect(timeline.getByText('Sent from the phone', { exact: true })).toBeVisible();
  gateway.event('chat.steering', { agentId: 'root', stage: 'returned', messageId: 'm-9', turnId: 'phone-1' }, SESSION);
  await expect(timeline.getByText('Sent from the phone', { exact: true })).toHaveCount(0);
  // The note is for the tab that sent it.
  await expect(timeline.getByText('back in the queue', { exact: false })).toHaveCount(0);
});

test('a steer still unread after a minute offers Stop & send, never on its own (S4 step 4)', async ({ authenticatedPage: page }) => {
  const { gateway, input } = await startTurn(page);
  await page.clock.install();
  await input.fill('Use the staging database');
  await input.press('Enter');
  await expect.poll(() => sends(gateway).length).toBe(2);
  const steer = sends(gateway)[1];
  gateway.send({ type: 'chat.delivery', sessionId: SESSION, mode: 'auto', outcome: 'steered', turnId: steer.turnId });
  const timeline = page.getByTestId('chat-timeline');
  await expect(timeline.getByTestId('steer-badge')).toHaveText('Steer · waiting to be read');
  await expect(timeline.getByTestId('steer-stop-and-send')).toHaveCount(0);
  await page.clock.fastForward(30_000);
  await expect(timeline.getByTestId('steer-stop-and-send')).toHaveCount(0);
  await page.clock.fastForward(31_000);
  const button = timeline.getByTestId('steer-stop-and-send');
  await expect(button).toHaveText('Stop & send');
  // Offered, not done: nothing is sent until the person asks.
  expect(gateway.sent.some(m => m.type === 'chat.steer.restart')).toBe(false);
  await button.click();
  await expect.poll(() => gateway.sent.find(m => m.type === 'chat.steer.restart')).toMatchObject({ sessionId: SESSION, turnId: steer.turnId });
  await expect(button).toHaveText('Stopping…');
  gateway.send({ type: 'chat.queue.result', op: 'chat.steer.restart', sessionId: SESSION, turnId: steer.turnId, result: 'done' });
  // The turn stopped: the steer is the queue's first.
  const id = '00000000-0000-4000-8000-00000000000d';
  gateway.event('chat.steering', { agentId: 'root', stage: 'returned', messageId: 'm-2', turnId: steer.turnId, followupId: id, first: true }, SESSION);
  await expect(timeline.getByText('Stopped the running turn: your message runs next.')).toBeVisible();
  await expect(timeline.getByTestId('steer-stop-and-send')).toHaveCount(0);
});

test('a Stop & send that comes too late says nothing was stopped (S4 step 4)', async ({ authenticatedPage: page }) => {
  const { gateway, input } = await startTurn(page);
  await page.clock.install();
  await input.fill('Use the staging database');
  await input.press('Enter');
  await expect.poll(() => sends(gateway).length).toBe(2);
  const steer = sends(gateway)[1];
  gateway.send({ type: 'chat.delivery', sessionId: SESSION, mode: 'auto', outcome: 'steered', turnId: steer.turnId });
  const timeline = page.getByTestId('chat-timeline');
  await expect(timeline.getByTestId('steer-badge')).toHaveText('Steer · waiting to be read');
  await page.clock.fastForward(61_000);
  await timeline.getByTestId('steer-stop-and-send').click();
  await expect.poll(() => gateway.sent.some(m => m.type === 'chat.steer.restart')).toBe(true);
  gateway.send({ type: 'chat.queue.result', op: 'chat.steer.restart', sessionId: SESSION, turnId: steer.turnId, result: 'missing',
    reason: 'The agent has read this message already, or it is not in the running turn.' });
  await expect(timeline.getByText('Nothing was stopped: The agent has read this message already', { exact: false })).toBeVisible();
  // Not offered again, and its read receipt still counts.
  await expect(timeline.getByTestId('steer-stop-and-send')).toHaveCount(0);
  gateway.event('chat.steering', { agentId: 'root', stage: 'read', count: 1 }, SESSION);
  await expect(timeline.getByTestId('steer-badge')).toHaveText('Sent mid-turn');
});

test('a steer a CLI took never offers Stop & send: it may have read it (S4 step 4)', async ({ authenticatedPage: page }) => {
  const { gateway, input } = await startTurn(page);
  await page.clock.install();
  await input.fill('Use the staging database');
  await input.press('Enter');
  await expect.poll(() => sends(gateway).length).toBe(2);
  const steer = sends(gateway)[1];
  gateway.send({ type: 'chat.delivery', sessionId: SESSION, mode: 'auto', outcome: 'steered', turnId: steer.turnId });
  const timeline = page.getByTestId('chat-timeline');
  await expect(timeline.getByTestId('steer-badge')).toHaveText('Steer · waiting to be read');
  gateway.event('chat.steering', { agentId: 'root', stage: 'submitted', id: 'batch-1', count: 1 }, SESSION);
  await page.clock.fastForward(61_000);
  await expect(timeline.getByTestId('steer-badge')).toHaveText('Steer · waiting to be read');
  await expect(timeline.getByTestId('steer-stop-and-send')).toHaveCount(0);
});
