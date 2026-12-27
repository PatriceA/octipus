import type { Page } from '@playwright/test';
import { json, selectChatSession } from './fixtures/api-stubs';
import { expect, stubTab, test } from './fixtures/auth';
import { type GatewayStub, stubGateway } from './fixtures/gateway';

const working = (page: Page) => page.getByRole('region', { name: 'Chat activity' }).getByRole('status').filter({ hasText: 'Working' });
const answers = (page: Page) => page.locator('[data-role="assistant"]').filter({ hasText: 'The tests pass.' });

/**
 * One tab sends over REST because the account has no connection left for it;
 * another has the same chat open. The server publishes the end of the turn
 * with the `turnId` the request carried.
 */
for (const first of ['event', 'response'] as const) test(`a turn sent over REST ends in every tab and is shown once, ${first} first`, async ({ authenticatedPage: page }) => {
  let full = false;
  const gateway = await stubGateway(page.context(), { tooManyConnections: () => full });
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  await expect.poll(() => gateway.subscribed()).toBe(1);

  full = true;
  const sender = await page.context().newPage();
  await stubTab(sender);
  let release!: () => void;
  const gate = new Promise<void>(resolve => { release = resolve; });
  let body: Record<string, unknown> | undefined;
  await sender.route('**/api/chat', async route => {
    body = route.request().postDataJSON();
    await gate;
    return json(route, 200, { response: 'The tests pass.', sessionId: 'sess-1', agentId: 'root' });
  });
  await sender.goto('/chat');
  await selectChatSession(sender, 'sess-1');
  const banner = sender.getByTestId('too-many-tabs');
  await expect(banner).toBeVisible();
  const input = sender.getByPlaceholder(/send a message/i).first();
  await input.fill('Run the tests');
  await input.press('Enter');
  await expect.poll(() => body).toMatchObject({ message: 'Run the tests', sessionId: 'sess-1', turnId: expect.stringMatching(/^.{1,64}$/) });

  // The connection is back while the turn runs.
  full = false;
  await banner.getByRole('button', { name: /retry/i }).click();
  await expect.poll(() => gateway.subscribed()).toBe(2);
  gateway.event('rootAgent.status', { message: 'Running the tests' }, 'sess-1');
  await expect(working(page)).toBeVisible();
  await expect(working(sender)).toBeVisible();

  const ended = () => gateway.event('chat.response', { response: { response: 'The tests pass.', sessionId: 'sess-1', agentId: 'root', outcome: 'success' }, turnId: body!.turnId }, 'sess-1');
  if (first === 'event') {
    ended();
    await expect(answers(sender)).toHaveCount(1);
    // Working again, so that the response arriving can be seen: it ends that.
    gateway.event('rootAgent.status', { message: 'Tidying up' }, 'sess-1');
    await expect(working(sender)).toBeVisible();
    await expect(working(page)).toBeVisible();
    release();
    await expect(working(sender)).toHaveCount(0);
  } else {
    release();
    await expect(answers(sender)).toHaveCount(1);
    ended();
    await expect(answers(page)).toHaveCount(1);
    await expect(working(page)).toHaveCount(0);
  }
  // Events arrive in order: what came before this one has been applied.
  gateway.event('chat.response', { response: { response: 'And a later one.', outcome: 'success' } }, 'sess-1');
  for (const tab of [page, sender]) {
    await expect(tab.getByText('And a later one.', { exact: true })).toHaveCount(1);
    await expect(answers(tab)).toHaveCount(1);
    await expect(working(tab)).toHaveCount(0);
  }
});

/** Without a gateway a command's answer leaves the turn sent before it at work; the turn's own answer ends it. */
test('a command sent over REST does not end the turn sent over REST before it', async ({ authenticatedPage: page }) => {
  let full = true;
  const gateway = await stubGateway(page.context(), { tooManyConnections: () => full });
  await page.route('**/api/chat/commands', route => json(route, 200, { commands: [] }));
  let release!: () => void;
  const gate = new Promise<void>(resolve => { release = resolve; });
  const seen: string[] = [];
  await page.route('**/api/chat', async route => {
    const { message } = route.request().postDataJSON() as { message: string };
    seen.push(message);
    if (message === '/status') return json(route, 200, { response: 'Status: two agents.', sessionId: 'sess-1', control: true });
    await gate;
    return json(route, 200, { response: 'The tests pass.', sessionId: 'sess-1', agentId: 'root' });
  });
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  const banner = page.getByTestId('too-many-tabs');
  await expect(banner).toBeVisible();
  const input = page.getByPlaceholder(/send a message/i).first();
  for (const text of ['Run the tests', '/status']) {
    await input.fill(text);
    await input.press('Enter');
    await expect.poll(() => seen).toContain(text);
  }
  await expect(page.getByText('Status: two agents.', { exact: true })).toHaveCount(1);
  // The activity is shown once the connection is back; no event has come.
  full = false;
  await banner.getByRole('button', { name: /retry/i }).click();
  await expect.poll(() => gateway.subscribed()).toBe(1);
  await expect(working(page)).toBeVisible();
  release();
  await expect(answers(page)).toHaveCount(1);
  await expect(working(page)).toHaveCount(0);
});

const reply = (response: string, messageId: string) => ({ response, messageId, sessionId: 'sess-1', agentId: 'root', outcome: 'success' });
const done = (page: Page) => page.locator('[data-role="assistant"]').getByText('Done.', { exact: true });

test('the same answer to a second question from another device is shown too, and each only once', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page.context());
  const rows: Array<Record<string, unknown>> = [];
  await page.route('**/api/sessions/sess-1/messages?*', route => json(route, 200, { messages: rows }));
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  await expect.poll(() => gateway.subscribed()).toBe(1);

  // The phone asks; this tab hears only the answers, and reads the rows.
  const store = (id: string) => rows.push({ id, role: 'assistant', content: 'Done.', createdAt: new Date().toISOString() });
  const answered = (id: string) => gateway.event('chat.response', { response: reply('Done.', id), turnId: `phone-${id}` }, 'sess-1');
  store('row-1');
  gateway.send({ type: 'replay', sessionId: 'sess-1', gap: true, events: [] });
  await expect(done(page)).toHaveCount(1);
  answered('row-1');
  answered('row-2');
  await expect(done(page)).toHaveCount(2);
  store('row-2');
  rows.push({ id: 'row-3', role: 'assistant', content: 'And a later one.', createdAt: new Date().toISOString() });
  gateway.send({ type: 'replay', sessionId: 'sess-1', gap: true, events: [] });
  await expect(page.getByText('And a later one.', { exact: true })).toHaveCount(1);
  await expect(done(page)).toHaveCount(2);
});

for (const [name, tell] of [
  ['missed events', gateway => gateway.send({ type: 'replay', sessionId: 'sess-1', gap: true, events: [] })],
  ['a finished stage', gateway => gateway.event('pipeline.event', { event: 'stage_completed', name: 'Testing' }, 'sess-1')],
] satisfies Array<[string, (gateway: GatewayStub) => void]>) test(`${name} reload the chat again when a load is still under way`, async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page.context());
  const rows: Array<Record<string, unknown>> = [];
  await page.route('**/api/sessions/sess-1/messages?*', route => json(route, 200, { messages: rows }));
  // The first load has read the messages and waits for the agents.
  let release!: () => void;
  const gate = new Promise<void>(resolve => { release = resolve; });
  let waiting = false;
  await page.route('**/api/agents?sessionId=sess-1', async route => {
    waiting = true;
    await gate;
    return json(route, 200, { agents: [] });
  });
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  await expect.poll(() => gateway.subscribed()).toBe(1);
  await expect.poll(() => waiting).toBe(true);

  rows.push({ id: 'row-1', role: 'assistant', content: 'Done.', createdAt: new Date().toISOString() });
  tell(gateway);
  // Events arrive in order: what came before this one has been applied.
  gateway.event('rootAgent.status', { message: 'Still here' }, 'sess-1');
  await expect(working(page)).toBeVisible();
  release();
  await expect(done(page)).toHaveCount(1);
});

test('a command during a turn answers without ending the turn in any tab', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page.context());
  const other = await page.context().newPage();
  await stubTab(other);
  for (const tab of [page, other]) {
    await tab.route('**/api/chat/commands', route => json(route, 200, { commands: [] }));
    await tab.goto('/chat');
    await selectChatSession(tab, 'sess-1');
  }
  await expect.poll(() => gateway.subscribed()).toBe(2);
  const send = async (tab: Page, text: string, control: boolean) => {
    const sent = gateway.sent.length;
    const input = tab.getByPlaceholder(/send a message/i).first();
    await input.fill(text);
    await input.press('Enter');
    const frame = () => gateway.sent.slice(sent).find(message => message.type === 'chat.send');
    await expect.poll(frame).toMatchObject({ content: text });
    const { turnId } = frame()!;
    gateway.sockets[tab === page ? 0 : 1].send(JSON.stringify({ type: 'chat.delivery', sessionId: 'sess-1', mode: 'auto', outcome: 'queued', ahead: 0, turnId, ...(control ? { control } : {}) }));
    return turnId as string;
  };
  const command = async (tab: Page, text: string, answer: string) => {
    const turnId = await send(tab, text, true);
    gateway.event('chat.response', { control: true, response: reply(answer, `row-${turnId}`), turnId }, 'sess-1');
    for (const shown of [page, other]) await expect(shown.getByText(answer, { exact: true })).toHaveCount(1);
  };
  const turnId = await send(page, 'Run the tests', false);
  gateway.event('rootAgent.status', { message: 'Running the tests' }, 'sess-1');
  gateway.event('chat.delta', { agentId: 'root', iteration: 0, delta: 'So far three of' }, 'sess-1');
  await expect(page.getByText('So far three of')).toBeVisible();
  for (const tab of [other, page]) {
    await command(tab, '/status', tab === page ? 'Status: three agents.' : 'Status: two agents.');
    // The text of the turn stands on the page that sent it, and both still work.
    await expect(page.getByText('So far three of')).toBeVisible();
    for (const shown of [page, other]) await expect(working(shown)).toBeVisible();
  }
  // The turn's own end still counts, and a command after it leaves nothing working.
  gateway.event('chat.response', { response: reply('The tests pass.', 'row-end'), turnId }, 'sess-1');
  for (const tab of [page, other]) {
    await expect(answers(tab)).toHaveCount(1);
    await expect(working(tab)).toHaveCount(0);
  }
  await command(page, '/help', 'Commands: many.');
  await expect(working(page)).toHaveCount(0);
});
