import type { Page } from '@playwright/test';
import { json, selectChatSession } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { type GatewayStub, stubGateway } from './fixtures/gateway';

interface Row { id: string; role: string; content: string; createdAt: string; metadata?: unknown }

const at = (minutes: number) => new Date(Date.UTC(2026, 0, 1, 10, minutes)).toISOString();
const FILE = { source: 'user', type: 'file', path: '.octipus/attachments/a/notes.txt', filename: 'notes.txt', mimeType: 'text/plain', size: 12 };

function history(): Row[] {
  return [
    { id: 'u1', role: 'user', content: 'Plan the trip', createdAt: at(1) },
    { id: 'a1', role: 'assistant', content: 'Where to?', createdAt: at(2) },
    { id: 'u2', role: 'user', content: 'To Rome, see my notes', createdAt: at(3), metadata: { attachments: [FILE] } },
    { id: 'a2', role: 'assistant', content: 'Rome in three days.', createdAt: at(4) },
    { id: 'u3', role: 'user', content: '/status', createdAt: at(5) },
    { id: 'a3', role: 'assistant', content: 'Nothing is running.', createdAt: at(6) },
  ];
}

/** `rows` is what the server has stored; a test changes it as the server would. */
async function openChat(page: Page, rows: { current: Row[] }, last = 'Nothing is running.'): Promise<GatewayStub> {
  const gateway = await stubGateway(page);
  await page.route('**/api/sessions/sess-1/messages**', route => json(route, 200, { messages: rows.current, hasMore: false }));
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  await expect.poll(() => gateway.subscribed()).toBe(1);
  await expect(page.getByText(last)).toBeVisible();
  return gateway;
}

const row = (page: Page, id: string) => page.locator(`[data-message-id="${id}"]`);

async function edit(page: Page, id: string, text: string) {
  await row(page, id).hover();
  await row(page, id).getByRole('button', { name: 'Edit message' }).click();
  const field = page.getByRole('form', { name: 'Edit message' }).getByRole('textbox');
  await expect(field).toBeFocused();
  await field.fill(text);
  await field.press('Enter');
}

test('an edited message takes the place of the old one and what followed it', async ({ authenticatedPage: page }) => {
  const rows = { current: history() };
  const gateway = await openChat(page, rows);
  const timeline = page.getByTestId('chat-timeline');
  // A command is more than its text.
  await row(page, 'u3').hover();
  await expect(row(page, 'u3').getByRole('button', { name: 'Edit message' })).toHaveCount(0);

  await edit(page, 'u2', 'To Oslo, see my notes');
  await expect.poll(() => gateway.sent.find(m => m.type === 'chat.send')).toMatchObject({
    sessionId: 'sess-1', content: 'To Oslo, see my notes', replaces: 'u2', fileRefs: [{ path: FILE.path }],
  });
  const { turnId } = gateway.sent.find(m => m.type === 'chat.send')!;
  // Nothing leaves the screen before the server says so.
  await expect(page.getByRole('button', { name: 'Sending…' })).toBeVisible();
  await expect(timeline.getByText('Rome in three days.')).toBeVisible();

  gateway.send({ type: 'chat.delivery', sessionId: 'sess-1', mode: 'restart', outcome: 'queued', ahead: 0, turnId });
  gateway.event('chat.rewound', { messageId: 'u2', turnId }, 'sess-1');
  await expect(timeline.getByText('Rome in three days.')).toHaveCount(0);
  await expect(timeline.getByText('Nothing is running.')).toHaveCount(0);
  await expect(page.getByRole('form', { name: 'Edit message' })).toHaveCount(0);
  await expect(timeline.getByText('Where to?')).toBeVisible();
  await expect(timeline.getByText('To Oslo, see my notes')).toHaveCount(1);
  await expect(timeline.getByText('notes.txt')).toBeVisible();

  rows.current = [...history().slice(0, 2), { id: 'u4', role: 'user', content: 'To Oslo, see my notes', createdAt: new Date().toISOString(), metadata: { attachments: [FILE] } }];
  gateway.event('chat.sent', { messageId: 'u4', turnId }, 'sess-1');
  gateway.event('chat.response', { turnId, response: { response: 'Oslo in three days.' } }, 'sess-1');
  await expect(timeline.getByText('Oslo in three days.')).toHaveCount(1);
  await expect(timeline.getByText('To Oslo, see my notes')).toHaveCount(1);
  // The new one is a stored message too, so it can be edited again.
  await row(page, 'u4').hover();
  await expect(row(page, 'u4').getByRole('button', { name: 'Edit message' })).toBeVisible();
});

test('a refused edit says why, keeps the text and changes nothing', async ({ authenticatedPage: page }) => {
  const gateway = await openChat(page, { current: history() });
  await edit(page, 'u1', 'Plan the week');
  await expect.poll(() => gateway.sent.some(m => m.type === 'chat.send')).toBe(true);
  const { turnId } = gateway.sent.find(m => m.type === 'chat.send')!;
  const reason = 'The message to replace is from before this conversation was cleared.';
  gateway.send({ type: 'chat.delivery', sessionId: 'sess-1', mode: 'restart', outcome: 'refused', reason, turnId });
  const form = page.getByRole('form', { name: 'Edit message' });
  await expect(form.getByRole('alert')).toHaveText(reason);
  await expect(form.getByRole('textbox')).toHaveValue('Plan the week');
  await expect(page.getByTestId('chat-timeline').getByText('Rome in three days.')).toBeVisible();
  await expect(page.getByRole('region', { name: 'Chat activity' }).getByRole('status').filter({ hasText: 'Working' })).toHaveCount(0);
  await form.getByRole('textbox').press('Escape');
  await expect(form).toHaveCount(0);
  await expect(row(page, 'u1').getByText('Plan the trip')).toBeVisible();
  await expect(row(page, 'u1').getByRole('button', { name: 'Edit message' })).toBeFocused();
});

test('an edit made in another tab shows here', async ({ authenticatedPage: page }) => {
  const rows = { current: history() };
  const gateway = await openChat(page, rows);
  const timeline = page.getByTestId('chat-timeline');
  gateway.event('chat.rewound', { messageId: 'u1', turnId: 'elsewhere' }, 'sess-1');
  await expect(timeline.getByText('Where to?')).toHaveCount(0);
  await expect(timeline.getByText('Plan the trip')).toHaveCount(0);
  rows.current = [{ id: 'u9', role: 'user', content: 'Plan the week', createdAt: new Date().toISOString() }];
  gateway.event('chat.sent', { messageId: 'u9', turnId: 'elsewhere' }, 'sess-1');
  await expect(timeline.getByText('Plan the week')).toHaveCount(1);
  await expect(timeline.getByText('Where to?')).toHaveCount(0);
});

test('a message just sent can be edited while it is being answered', async ({ authenticatedPage: page }) => {
  const gateway = await openChat(page, { current: history() });
  const timeline = page.getByTestId('chat-timeline');
  const input = page.getByPlaceholder(/send a message/i).first();
  await input.fill('Add a musuem');
  await input.press('Enter');
  await expect.poll(() => gateway.sent.some(m => m.type === 'chat.send')).toBe(true);
  const first = gateway.sent.find(m => m.type === 'chat.send')!.turnId;
  gateway.event('chat.sent', { messageId: 'u7', turnId: first }, 'sess-1');
  await edit(page, 'u7', 'Add a museum');
  await expect.poll(() => gateway.sent.filter(m => m.type === 'chat.send').length).toBe(2);
  const sent = gateway.sent.filter(m => m.type === 'chat.send')[1];
  expect(sent).toMatchObject({ replaces: 'u7', content: 'Add a museum' });
  // The stopped turn ends first; its note is part of what is replaced.
  gateway.event('chat.response', { turnId: first, response: { response: 'Task was stopped.', outcome: 'cancelled' } }, 'sess-1');
  gateway.event('chat.rewound', { messageId: 'u7', turnId: sent.turnId }, 'sess-1');
  await expect(timeline.getByText('Task was stopped.')).toHaveCount(0);
  await expect(timeline.getByText('Add a musuem')).toHaveCount(0);
  await expect(timeline.getByText('Add a museum')).toHaveCount(1);
  await expect(page.getByRole('region', { name: 'Chat activity' }).getByRole('status').filter({ hasText: 'Working' })).toBeVisible();
});

test('a connection lost while an edit is sent keeps the text, and the replay still finishes it', async ({ authenticatedPage: page }) => {
  const gateway = await openChat(page, { current: history() });
  await edit(page, 'u1', 'Plan the week');
  await expect.poll(() => gateway.sent.some(m => m.type === 'chat.send')).toBe(true);
  const { turnId } = gateway.sent.find(m => m.type === 'chat.send')!;
  await gateway.sockets[0].close({ code: 1012, reason: 'restart' });
  const form = page.getByRole('form', { name: 'Edit message' });
  await expect(form.getByRole('alert')).toContainText('connection was lost');
  await expect(form.getByRole('textbox')).toHaveValue('Plan the week');
  await expect.poll(() => gateway.subscribed(), { timeout: 15_000 }).toBe(2);
  gateway.sockets[1].send(JSON.stringify({ type: 'event', event: { id: 'evt-replayed', type: 'chat.rewound', source: 'rootAgent',
    timestamp: Date.now(), sessionId: 'sess-1', payload: { messageId: 'u1', turnId } } }));
  await expect(form).toHaveCount(0);
  await expect(page.getByTestId('chat-timeline').getByText('Rome in three days.')).toHaveCount(0);
});

test('an edit of a message further back than the tab has loaded shows what is left', async ({ authenticatedPage: page }) => {
  const rows = { current: history() };
  const gateway = await openChat(page, rows);
  const timeline = page.getByTestId('chat-timeline');
  rows.current = [{ id: 'u0', role: 'user', content: 'An older question', createdAt: at(0) }];
  gateway.event('chat.rewound', { messageId: 'not-loaded', turnId: 'elsewhere' }, 'sess-1');
  await expect(timeline.getByText('An older question')).toHaveCount(1);
  await expect(timeline.getByText('Plan the trip')).toHaveCount(0);
});

const tryAgain = (page: Page) => page.getByRole('button', { name: 'Try again' });

test('try again answers the last question anew, with its files', async ({ authenticatedPage: page }) => {
  const rows = { current: history().slice(0, 4) };
  const gateway = await openChat(page, rows, 'Rome in three days.');
  const timeline = page.getByTestId('chat-timeline');
  // Only the last answer has it.
  await expect(tryAgain(page)).toHaveCount(1);
  await row(page, 'a2').getByRole('button', { name: 'Try again' }).click();
  await expect.poll(() => gateway.sent.find(m => m.type === 'chat.send')).toMatchObject({
    sessionId: 'sess-1', content: 'To Rome, see my notes', replaces: 'u2', fileRefs: [{ path: FILE.path }],
  });
  await expect(tryAgain(page)).toHaveCount(0);
  const { turnId } = gateway.sent.find(m => m.type === 'chat.send')!;
  gateway.event('chat.rewound', { messageId: 'u2', turnId }, 'sess-1');
  await expect(timeline.getByText('Rome in three days.')).toHaveCount(0);
  await expect(timeline.getByText('To Rome, see my notes')).toHaveCount(1);
  rows.current = [...history().slice(0, 2), { ...history()[2], id: 'u5', createdAt: new Date().toISOString() }];
  gateway.event('chat.sent', { messageId: 'u5', turnId }, 'sess-1');
  // The same words again are a new answer.
  gateway.event('chat.response', { turnId, response: { response: 'Rome in three days.' } }, 'sess-1');
  await expect(timeline.getByText('Rome in three days.')).toHaveCount(1);
  await expect(timeline.getByText('To Rome, see my notes')).toHaveCount(1);
  await tryAgain(page).click();
  await expect.poll(() => gateway.sent.filter(m => m.type === 'chat.send')[1]).toMatchObject({ replaces: 'u5' });
});

test('a refused try again says why and leaves the answer', async ({ authenticatedPage: page }) => {
  const gateway = await openChat(page, { current: history().slice(0, 2) }, 'Where to?');
  await tryAgain(page).click();
  await expect.poll(() => gateway.sent.some(m => m.type === 'chat.send')).toBe(true);
  const { turnId } = gateway.sent.find(m => m.type === 'chat.send')!;
  gateway.send({ type: 'chat.delivery', sessionId: 'sess-1', mode: 'restart', outcome: 'refused', reason: 'Reload the chat.', turnId });
  await expect(page.getByTestId('chat-timeline').getByText('Could not try again: Reload the chat.')).toBeVisible();
  await expect(page.getByTestId('chat-timeline').getByText('Where to?')).toBeVisible();
  await expect(tryAgain(page)).toBeVisible();
});

test('a question whose turn failed can be tried again; a command or a later reminder offers nothing', async ({ authenticatedPage: page }) => {
  const rows = { current: history() };
  const gateway = await openChat(page, rows);
  await expect(tryAgain(page)).toHaveCount(0);
  const input = page.getByPlaceholder(/send a message/i).first();
  await input.fill('And Oslo?');
  await input.press('Enter');
  await expect.poll(() => gateway.sent.some(m => m.type === 'chat.send')).toBe(true);
  const { turnId } = gateway.sent.find(m => m.type === 'chat.send')!;
  gateway.event('chat.sent', { messageId: 'u7', turnId }, 'sess-1');
  await expect(row(page, 'u7')).toBeVisible();
  await expect(tryAgain(page)).toHaveCount(0);
  gateway.event('chat.error', { turnId, error: 'The provider is down' }, 'sess-1');
  await expect(row(page, 'u7').getByRole('button', { name: 'Try again' })).toBeVisible();
  gateway.event('chat.message', { role: 'assistant', content: 'Here is an answer' }, 'sess-1');
  gateway.event('chat.message', { role: 'assistant', content: 'Reminder: call home' }, 'sess-1');
  await expect(page.getByText('Reminder: call home')).toBeVisible();
  await expect(tryAgain(page)).toHaveCount(0);
});

const branchButton = (page: Page, id: string) => row(page, id).getByRole('button', { name: 'Branch' });

/** The server's answer to a branch: `sess-2`, whose history is `rows`. */
async function stubBranch(page: Page, rows: Row[], title = 'Trip (branch)') {
  const asked: unknown[] = [];
  await page.route('**/api/sessions/sess-1/branch', route => {
    asked.push(route.request().postDataJSON());
    return json(route, 200, { id: 'sess-2', title, updatedAt: new Date().toISOString(), messageCount: rows.length, status: 'active', context: {} });
  });
  await page.route('**/api/sessions/sess-2/messages**', route => json(route, 200, { messages: rows, hasMore: false }));
  return asked;
}

test('a branch opens as a new chat and the original stays', async ({ authenticatedPage: page }) => {
  const asked = await stubBranch(page, history().slice(0, 2).map(m => ({ ...m, id: `b-${m.id}` })));
  const gateway = await openChat(page, { current: history() });
  const timeline = page.getByTestId('chat-timeline');
  await row(page, 'a1').hover();
  await branchButton(page, 'a1').click();
  await expect(page).toHaveURL(/session=sess-2/);
  expect(asked).toEqual([{ messageId: 'a1' }]);
  await expect(timeline.getByText('Where to?')).toBeVisible();
  await expect(timeline.getByText('Rome in three days.')).toHaveCount(0);
  // The next message goes to the branch.
  const input = page.getByPlaceholder(/send a message/i).first();
  await input.fill('To Oslo');
  await input.press('Enter');
  await expect.poll(() => gateway.sent.find(m => m.type === 'chat.send')).toMatchObject({ sessionId: 'sess-2', content: 'To Oslo' });
  await page.goto('/chat?session=sess-1');
  await expect(timeline.getByText('Rome in three days.')).toBeVisible();
  await expect(timeline.getByText('To Oslo')).toHaveCount(0);
});

test('an answer that just arrived is branched by its stored row, also while the chat works', async ({ authenticatedPage: page }) => {
  const rows = { current: history() };
  const asked = await stubBranch(page, history());
  const gateway = await openChat(page, rows);
  const timeline = page.getByTestId('chat-timeline');
  const input = page.getByPlaceholder(/send a message/i).first();
  await input.fill('Say it again');
  await input.press('Enter');
  await expect.poll(() => gateway.sent.some(m => m.type === 'chat.send')).toBe(true);
  // A message without a stored row has nothing to branch from yet.
  await expect(page.locator('[data-role="user"]').last().getByRole('button', { name: 'Branch' })).toHaveCount(0);
  const { turnId } = gateway.sent.find(m => m.type === 'chat.send')!;
  gateway.event('chat.sent', { messageId: 'u7', turnId }, 'sess-1');
  gateway.event('chat.response', { turnId, response: { response: 'Where to?' } }, 'sess-1');
  await expect(timeline.getByText('Where to?')).toHaveCount(2);
  rows.current = [...history(),
    { id: 'u7', role: 'user', content: 'Say it again', createdAt: new Date().toISOString() },
    { id: 'a7', role: 'assistant', content: 'Where to?', createdAt: new Date().toISOString() }];
  await input.fill('And now?');
  await input.press('Enter');
  await expect.poll(() => gateway.sent.filter(m => m.type === 'chat.send').length).toBe(2);
  const answer = timeline.locator('[data-message-id]').filter({ hasText: 'Where to?' }).last();
  await answer.hover();
  await answer.getByRole('button', { name: 'Branch' }).click();
  // Not the same words from earlier.
  await expect.poll(() => asked).toEqual([{ messageId: 'a7' }]);
  await expect(page).toHaveURL(/session=sess-2/);
});

test('a refused branch says why and stays in the chat', async ({ authenticatedPage: page }) => {
  await openChat(page, { current: history() });
  await page.route('**/api/sessions/sess-1/branch', route => json(route, 409, { error: 'This message is from before the conversation was cleared.' }));
  await row(page, 'u1').hover();
  await branchButton(page, 'u1').click();
  await expect(page.getByTestId('chat-timeline').getByText('Could not branch: This message is from before the conversation was cleared.')).toBeVisible();
  await expect(page.getByTestId('chat-timeline').getByText('Rome in three days.')).toBeVisible();
  await expect(page).not.toHaveURL(/sess-2/);
});
