import type { Page } from '@playwright/test';
import { json, selectChatSession } from './fixtures/api-stubs';
import { expect, stubTab, test } from './fixtures/auth';
import { type GatewayStub, stubGateway } from './fixtures/gateway';

/** Edit and resend next to what else the chat waits for: a command, a turn that runs, a send over REST. */

interface Row { id: string; role: string; content: string; createdAt: string }

const at = (minutes: number) => new Date(Date.UTC(2026, 0, 1, 10, minutes)).toISOString();
const history = (): Row[] => [
  { id: 'u1', role: 'user', content: 'Plan the trip', createdAt: at(1) },
  { id: 'a1', role: 'assistant', content: 'Where to?', createdAt: at(2) },
];
const answered = (response: string, more = {}) => ({ response, sessionId: 'sess-1', agentId: 'root', outcome: 'success', ...more });

const working = (page: Page) => page.getByRole('region', { name: 'Chat activity' }).getByRole('status').filter({ hasText: 'Working' });
const timeline = (page: Page) => page.getByTestId('chat-timeline');
const form = (page: Page) => page.getByRole('form', { name: 'Edit message' });
const row = (page: Page, id: string) => page.locator(`[data-message-id="${id}"]`);
const sends = (gateway: GatewayStub) => gateway.sent.filter(m => m.type === 'chat.send');

async function openChat(page: Page, gateway: GatewayStub, rows: { current: Row[] }) {
  await page.route('**/api/chat/commands', route => json(route, 200, { commands: [] }));
  await page.route('**/api/sessions/sess-1/messages**', route => json(route, 200, { messages: rows.current, hasMore: false }));
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  await expect(timeline(page).getByText('Where to?')).toBeVisible();
  await expect.poll(() => gateway.subscribed()).toBe(1);
}

/** Types `text` in the composer and answers the turn id of the frame it became. */
async function say(page: Page, gateway: GatewayStub, text: string): Promise<string> {
  const before = sends(gateway).length;
  const input = page.getByPlaceholder(/send a message/i).first();
  await input.fill(text);
  await input.press('Enter');
  await expect.poll(() => sends(gateway).length).toBe(before + 1);
  return sends(gateway)[before].turnId;
}

/** Sends message `id` again as `text` and answers the turn id of the frame. */
async function edit(page: Page, gateway: GatewayStub, id: string, text: string): Promise<string> {
  const before = sends(gateway).length;
  await row(page, id).hover();
  await row(page, id).getByRole('button', { name: 'Edit message' }).click();
  const field = form(page).getByRole('textbox');
  await field.fill(text);
  await field.press('Enter');
  await expect.poll(() => sends(gateway).length).toBe(before + 1);
  expect(sends(gateway)[before]).toMatchObject({ content: text, replaces: id });
  return sends(gateway)[before].turnId;
}

const deliver = (gateway: GatewayStub, turnId: string, outcome: string, more = {}) =>
  gateway.send({ type: 'chat.delivery', sessionId: 'sess-1', mode: 'auto', outcome, turnId, ...more });
const end = (gateway: GatewayStub, turnId: string, response: object, more = {}) =>
  gateway.event('chat.response', { turnId, response, ...more }, 'sess-1');

test('a command answered while an edit is on its way leaves the edit at work', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  await openChat(page, gateway, { current: history() });
  const before = await say(page, gateway, '/status');
  const turnId = await edit(page, gateway, 'u1', 'Plan the week');
  const after = await say(page, gateway, '/help');
  for (const [command, text] of [[before, 'Status: idle.'], [after, 'Help is here.']]) {
    end(gateway, command, answered(text), { control: true });
    await expect(timeline(page).getByText(text, { exact: true })).toHaveCount(1);
    if (command === before) await expect(working(page)).toBeVisible();
  }
  deliver(gateway, turnId, 'queued', { ahead: 0, mode: 'restart' });
  gateway.event('chat.rewound', { messageId: 'u1', turnId }, 'sess-1');
  await expect(timeline(page).getByText('Plan the week', { exact: true })).toHaveCount(1);
  await expect(working(page)).toBeVisible();
  // One sent while the new turn runs does not end it either.
  const during = await say(page, gateway, '/status');
  end(gateway, during, answered('Status: one agent.'), { control: true });
  await expect(timeline(page).getByText('Status: one agent.', { exact: true })).toHaveCount(1);
  await expect(working(page)).toBeVisible();
  end(gateway, turnId, answered('A week it is.'));
  await expect(timeline(page).getByText('A week it is.', { exact: true })).toHaveCount(1);
  await expect(working(page)).toHaveCount(0);
});

test('an edit refused after a command was sent says why and leaves nothing waiting', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  await openChat(page, gateway, { current: history() });
  const turnId = await edit(page, gateway, 'u1', 'Plan the week');
  const command = await say(page, gateway, '/status');
  gateway.send({ type: 'error', code: 'RATE_LIMITED', message: 'Too many messages.', sessionId: 'sess-1', turnId });
  await expect(form(page).getByRole('alert')).toHaveText('Too many messages.');
  await expect(form(page).getByRole('textbox')).toHaveValue('Plan the week');
  end(gateway, command, answered('Status: idle.'), { control: true });
  await expect(timeline(page).getByText('Status: idle.', { exact: true })).toHaveCount(1);
  await expect(working(page)).toHaveCount(0);
});

for (const how of ['refused', 'dropped'] as const) test(`an edit ${how} during a turn leaves that turn at work`, async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  await openChat(page, gateway, { current: history() });
  const running = await say(page, gateway, 'To Rome');
  deliver(gateway, running, 'queued', { ahead: 0 });
  gateway.event('chat.sent', { messageId: 'u2', turnId: running }, 'sess-1');
  await expect(working(page)).toBeVisible();
  const turnId = await edit(page, gateway, 'u1', 'Plan the week');
  const why = 'The message is gone.';
  if (how === 'refused') deliver(gateway, turnId, 'refused', { reason: why });
  else {
    deliver(gateway, turnId, 'queued', { ahead: 1, mode: 'restart' });
    gateway.send({ type: 'error', code: 'CHAT_CANCELLED', message: why, sessionId: 'sess-1', turnId });
    gateway.event('chat.error', { turnId, error: why, cancelled: true }, 'sess-1');
  }
  await expect(form(page).getByRole('alert')).toHaveText(why);
  await expect(form(page).getByRole('textbox')).toHaveValue('Plan the week');
  if (how === 'refused') await expect(working(page)).toBeVisible();
  // What the running turn writes still shows.
  gateway.event('chat.delta', { agentId: 'root', iteration: 0, delta: 'Rome so far' }, 'sess-1');
  await expect(page.getByText('Rome so far')).toBeVisible();
  end(gateway, running, answered('Rome in three days.'));
  await expect(timeline(page).getByText('Rome in three days.', { exact: true })).toHaveCount(1);
  await expect(working(page)).toHaveCount(0);
});

test('a message sent over REST is shown once, can be edited, and its late answer stays away', async ({ authenticatedPage: page }) => {
  let full = false;
  const gateway = await stubGateway(page.context(), { tooManyConnections: () => full });
  const rows = { current: history() };
  // Another tab holds the connection until this one gets its own.
  await openChat(page, gateway, rows);
  full = true;
  const sender = await page.context().newPage();
  await stubTab(sender);
  await sender.route('**/api/sessions/sess-1/messages**', route => json(route, 200, { messages: rows.current, hasMore: false }));
  let release!: () => void;
  const gate = new Promise<void>(resolve => { release = resolve; });
  let body: Record<string, any> | undefined;
  await sender.route('**/api/chat', async route => {
    body = route.request().postDataJSON();
    await gate;
    return json(route, 200, answered('Task was stopped.', { outcome: 'cancelled' }));
  });
  await sender.goto('/chat');
  await selectChatSession(sender, 'sess-1');
  const banner = sender.getByTestId('too-many-tabs');
  await expect(banner).toBeVisible();
  const input = sender.getByPlaceholder(/send a message/i).first();
  await input.fill('To Rmoe');
  await input.press('Enter');
  await expect.poll(() => body?.turnId).toBeTruthy();
  full = false;
  await banner.getByRole('button', { name: /retry/i }).click();
  await expect.poll(() => gateway.subscribed()).toBe(2);

  // Stored: the tab that sent it knows its row, the other one reads it.
  rows.current = [...history(), { id: 'u2', role: 'user', content: 'To Rmoe', createdAt: new Date().toISOString() }];
  gateway.event('chat.sent', { messageId: 'u2', turnId: body!.turnId }, 'sess-1');
  for (const tab of [page, sender]) {
    await expect(row(tab, 'u2')).toHaveCount(1);
    await expect(timeline(tab).getByText('To Rmoe', { exact: true })).toHaveCount(1);
  }

  const turnId = await edit(sender, gateway, 'u2', 'To Rome');
  deliver(gateway, turnId, 'restarted', { mode: 'restart' });
  rows.current = history();
  gateway.event('chat.rewound', { messageId: 'u2', turnId }, 'sess-1');
  await expect(timeline(sender).getByText('To Rome', { exact: true })).toHaveCount(1);
  // Both ways the stopped turn's end can still come.
  const late = sender.waitForResponse('**/api/chat');
  release();
  await (await late).finished();
  end(gateway, body!.turnId, answered('Task was stopped.', { outcome: 'cancelled' }));
  gateway.event('chat.delta', { agentId: 'root', iteration: 0, delta: 'Looking up Rome' }, 'sess-1');
  await expect(sender.getByText('Looking up Rome')).toBeVisible();
  await expect(working(sender)).toBeVisible();
  await expect(timeline(sender).getByText('Task was stopped.')).toHaveCount(0);

  end(gateway, turnId, answered('Rome in three days.'));
  await expect(timeline(sender).getByText('Rome in three days.', { exact: true })).toHaveCount(1);
  await expect(timeline(sender).getByText('Task was stopped.')).toHaveCount(0);
  await expect(working(sender)).toHaveCount(0);
});

test('a message that waited while an earlier one was edited comes back when it runs', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  const rows = { current: history() };
  await openChat(page, gateway, rows);
  const waiting = await say(page, gateway, 'And book a hotel');
  deliver(gateway, waiting, 'queued', { ahead: 1 });
  const turnId = await edit(page, gateway, 'u1', 'Plan the week');
  gateway.event('chat.rewound', { messageId: 'u1', turnId }, 'sess-1');
  await expect(timeline(page).getByText('Plan the week', { exact: true })).toHaveCount(1);
  rows.current = [{ id: 'u3', role: 'user', content: 'Plan the week', createdAt: new Date().toISOString() }];
  const read = page.waitForResponse('**/api/sessions/sess-1/messages**');
  gateway.event('chat.sent', { messageId: 'u3', turnId }, 'sess-1');
  await (await read).finished();
  end(gateway, turnId, answered('A week it is.', { messageId: 'a3' }));
  rows.current = [...rows.current, { id: 'a3', role: 'assistant', content: 'A week it is.', createdAt: new Date().toISOString() },
    { id: 'u4', role: 'user', content: 'And book a hotel', createdAt: new Date().toISOString() }];
  gateway.event('chat.sent', { messageId: 'u4', turnId: waiting }, 'sess-1');
  await expect(row(page, 'u4')).toHaveCount(1);
  end(gateway, waiting, answered('Booked.'));
  for (const text of ['Plan the week', 'A week it is.', 'And book a hotel', 'Booked.']) await expect(timeline(page).getByText(text, { exact: true })).toHaveCount(1);
});

test('a message sent over REST that waits through two edits still gets its answer', async ({ authenticatedPage: page }) => {
  let full = true;
  const gateway = await stubGateway(page, { tooManyConnections: () => full });
  const rows = { current: history() };
  await page.route('**/api/chat/commands', route => json(route, 200, { commands: [] }));
  await page.route('**/api/sessions/sess-1/messages**', route => json(route, 200, { messages: rows.current, hasMore: false }));
  let release!: () => void;
  const gate = new Promise<void>(resolve => { release = resolve; });
  let body: Record<string, any> | undefined;
  await page.route('**/api/chat', async route => {
    body = route.request().postDataJSON();
    await gate;
    return json(route, 200, answered('Booked.', { messageId: 'a5' }));
  });
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  const banner = page.getByTestId('too-many-tabs');
  await expect(banner).toBeVisible();
  const input = page.getByPlaceholder(/send a message/i).first();
  await input.fill('And book a hotel');
  await input.press('Enter');
  await expect.poll(() => body?.turnId).toBeTruthy();
  full = false;
  await banner.getByRole('button', { name: /retry/i }).click();
  await expect.poll(() => gateway.subscribed()).toBe(1);

  let replaced = 'u1';
  for (const [id, text] of [['u2', 'Plan the week'], ['u3', 'Plan the month']]) {
    const turnId = await edit(page, gateway, replaced, text);
    deliver(gateway, turnId, 'restarted', { mode: 'restart' });
    gateway.event('chat.rewound', { messageId: replaced, turnId }, 'sess-1');
    await expect(timeline(page).getByText(text, { exact: true })).toHaveCount(1);
    rows.current = [{ id, role: 'user', content: text, createdAt: new Date().toISOString() }];
    gateway.event('chat.sent', { messageId: id, turnId }, 'sess-1');
    await expect(row(page, id)).toHaveCount(1);
    replaced = id;
    if (id === 'u3') {
      end(gateway, turnId, answered('A month it is.', { messageId: 'a3' }));
      await expect(timeline(page).getByText('A month it is.', { exact: true })).toHaveCount(1);
    }
  }
  // Only now does the one that waited run.
  rows.current = [...rows.current, { id: 'a3', role: 'assistant', content: 'A month it is.', createdAt: new Date().toISOString() },
    { id: 'u5', role: 'user', content: 'And book a hotel', createdAt: new Date().toISOString() }];
  gateway.event('chat.sent', { messageId: 'u5', turnId: body!.turnId }, 'sess-1');
  await expect(row(page, 'u5')).toHaveCount(1);
  end(gateway, body!.turnId, answered('Booked.', { messageId: 'a5' }));
  await expect(timeline(page).getByText('Booked.', { exact: true })).toHaveCount(1);
  const response = page.waitForResponse('**/api/chat');
  release();
  await (await response).finished();
  gateway.event('chat.response', { response: answered('And a later one.') }, 'sess-1');
  await expect(timeline(page).getByText('And a later one.', { exact: true })).toHaveCount(1);
  await expect(timeline(page).getByText('Booked.', { exact: true })).toHaveCount(1);
  await expect(working(page)).toHaveCount(0);
});

test('leaving the chat while an edit is on its way does not block the next edit', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  await openChat(page, gateway, { current: history() });
  await edit(page, gateway, 'u1', 'Plan the week');
  await page.route('**/api/sessions/sess-2/messages**', route => json(route, 200, { messages: [], hasMore: false }));
  await selectChatSession(page, 'sess-2');
  await expect(timeline(page).getByText('Where to?')).toHaveCount(0);
  await selectChatSession(page, 'sess-1');
  await edit(page, gateway, 'u1', 'Plan the month');
  await expect(form(page).getByRole('button', { name: 'Sending…' })).toBeVisible();
});

for (const first of ['event', 'response'] as const) test(`an app of an answer over REST shows once, ${first} first`, async ({ authenticatedPage: page }) => {
  let full = true;
  const gateway = await stubGateway(page.context(), { tooManyConnections: () => full });
  await page.route('**/api/chat/commands', route => json(route, 200, { commands: [] }));
  const reply = answered('Here is the forecast.', { messageId: 'a9', apps: [{ id: 'app-1', serverId: 'weather', tool: 'forecast', input: { city: 'Bern' }, result: { content: [] } }] });
  let release!: () => void;
  const gate = new Promise<void>(resolve => { release = resolve; });
  let body: Record<string, any> | undefined;
  await page.route('**/api/chat', async route => {
    body = route.request().postDataJSON();
    await gate;
    return json(route, 200, reply);
  });
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  const banner = page.getByTestId('too-many-tabs');
  await expect(banner).toBeVisible();
  const input = page.getByPlaceholder(/send a message/i).first();
  await input.fill('What is the weather?');
  await input.press('Enter');
  await expect.poll(() => body?.turnId).toBeTruthy();
  full = false;
  await banner.getByRole('button', { name: /retry/i }).click();
  await expect.poll(() => gateway.subscribed()).toBe(1);
  const card = page.getByTestId('mcp-app');
  const steps = [() => { end(gateway, body!.turnId, reply); }, () => release()];
  for (const step of first === 'event' ? steps : steps.reverse()) {
    const answer = step === steps[first === 'event' ? 1 : 0] ? page.waitForResponse('**/api/chat') : null;
    step();
    await (await answer)?.finished();
    await expect(card).toHaveCount(1);
  }
  await expect(card).toContainText('App from weather: forecast');
  // Replayed after the answer: it names the question only.
  gateway.event('chat.sent', { messageId: 'u9', turnId: body!.turnId }, 'sess-1');
  await expect(row(page, 'u9')).toHaveCount(1);
  await expect(row(page, 'u9').getByText('What is the weather?', { exact: true })).toBeVisible();
  gateway.event('chat.response', { response: answered('And a later one.') }, 'sess-1');
  await expect(page.getByText('And a later one.', { exact: true })).toHaveCount(1);
  await expect(card).toHaveCount(1);
});
