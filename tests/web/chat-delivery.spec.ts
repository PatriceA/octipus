import type { Page, Route } from '@playwright/test';
import { json, openChatTool, selectChatSession } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';

/**
 * Make sess-1 a Telegram chat. Its turns run outside the gateway, so the page
 * refetches its history every 10 s even while the gateway is connected — the
 * refresh the tests using this drive. A web session is not polled while
 * connected (last test).
 */
async function asChannelSession(page: Page): Promise<void> {
  await page.route('**/api/sessions', (route) => route.request().method() !== 'GET' ? route.fallback() : json(route, 200, {
    sessions: [{ id: 'sess-1', title: 'First chat', status: 'active', channelType: 'telegram', updatedAt: new Date().toISOString(), createdAt: new Date().toISOString(), messageCount: 3 }],
  }));
}

test('midrun messages appear once, survive reload and keep the active turn running', async ({ authenticatedPage: page }) => {
  let persisted: any[] = [];
  const gateway = await stubGateway(page);
  await page.route('**/api/sessions/sess-1/messages**', route => json(route, 200, { messages: persisted }));
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  await expect.poll(() => gateway.subscribed()).toBe(1);
  const input = page.getByPlaceholder(/send a message/i).first();
  await input.fill('Investigate the regression');
  await input.press('Enter');
  await expect.poll(() => gateway.sent.find(m => m.type === 'chat.send')).toMatchObject({ sessionId: 'sess-1', content: 'Investigate the regression' });
  await expect(page.getByRole('region', { name: 'Chat activity' }).getByRole('status').filter({ hasText: 'Working' })).toBeVisible();
  const updates = page.getByRole('dialog', { name: 'Session tools' }).getByRole('list', { name: 'Session updates' });
  const createdAt = new Date().toISOString();
  const update = { message: 'Found the cause; verifying the fix.', messageId: 'progress-1', createdAt };
  gateway.event('rootAgent.status', update, 'sess-1');
  gateway.event('rootAgent.status', update, 'sess-1');
  gateway.event('rootAgent.status', { message: 'Running checks' }, 'sess-1');
  const inspector = await openChatTool(page, 'Activity');
  await expect(updates).toBeHidden();
  await inspector.locator('summary').filter({ hasText: 'Session updates' }).click();
  await expect(updates.getByText('Running checks')).toBeVisible();
  await expect(updates.getByText(update.message, { exact: true })).toHaveCount(1);
  await expect(page.getByTestId('chat-timeline').getByText(update.message, { exact: true })).toHaveCount(0);
  await expect(page.getByRole('region', { name: 'Chat activity' }).getByRole('status').filter({ hasText: 'Working' })).toBeVisible();
  persisted = [{ id: 'progress-1', role: 'assistant', content: update.message, createdAt, metadata: { kind: 'progress' } }];
  gateway.event('chat.response', { response: { response: 'Fixed and tested.' } }, 'sess-1');
  await expect(page.getByText('Fixed and tested.', { exact: true })).toHaveCount(1);
  await page.reload();
  await selectChatSession(page, 'sess-1');
  await openChatTool(page, 'Activity');
  await inspector.locator('summary').filter({ hasText: 'Session updates' }).click();
  await expect(updates.getByText(update.message, { exact: true })).toHaveCount(1);
  await expect(page.getByTestId('chat-timeline').getByText(update.message, { exact: true })).toHaveCount(0);
});

test('a message taken by a turn that just ended says so and stops waiting', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  await expect.poll(() => gateway.subscribed()).toBe(1);
  const input = page.getByPlaceholder(/send a message/i).first();
  await input.fill('One more thing');
  await input.press('Enter');
  await expect.poll(() => gateway.sent.some(m => m.type === 'chat.send')).toBe(true);
  const status = page.getByRole('region', { name: 'Chat activity' }).getByRole('status');
  await expect(status.filter({ hasText: 'Working' })).toBeVisible();
  const reason = 'The turn ended just as it took this message; it may not have been acted on.';
  const { turnId } = gateway.sent.find(m => m.type === 'chat.send')!;
  gateway.send({ type: 'chat.delivery', sessionId: 'sess-1', mode: 'auto', outcome: 'steered', reason, turnId });
  await expect(status.filter({ hasText: 'Working' })).toHaveCount(0);
  await expect(page.getByTestId('chat-timeline').getByText(reason)).toBeVisible();
});

test('a pasted image is uploaded, referenced in the turn, and survives history reload', async ({ authenticatedPage: page }) => {
  let persisted: any[] = [];
  const gateway = await stubGateway(page);
  await page.route('**/api/sessions/sess-1/messages**', route => json(route, 200, { messages: persisted }));
  await page.route('**/api/sessions/sess-1/attachments', async route => {
    expect(route.request().headers()['content-type']).toContain('multipart/form-data');
    expect(route.request().postDataBuffer()!.includes(Buffer.from('paste.png'))).toBe(true);
    return json(route, 200, { uploaded: [{ path: '.octipus/attachments/upload/paste.png', name: 'paste.png' }] });
  });
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  await expect.poll(() => gateway.subscribed()).toBe(1);
  const input = page.getByPlaceholder(/send a message/i).first();
  await input.fill('Read this image');
  await input.evaluate(element => {
    const transfer = new DataTransfer();
    transfer.items.add(new File([new Uint8Array([137, 80, 78, 71])], 'paste.png', { type: 'image/png' }));
    element.dispatchEvent(new ClipboardEvent('paste', { clipboardData: transfer, bubbles: true, cancelable: true }));
  });
  await expect(page.getByText('paste.png', { exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Send message' })).toBeDisabled();
  await input.press('Enter');
  expect(gateway.sent.some(m => m.type === 'chat.send')).toBe(false);
  await page.getByLabel('Attachment sensitivity').selectOption('2');
  await input.press('Enter');
  await expect.poll(() => gateway.sent.find(m => m.type === 'chat.send')?.type).toBe('chat.send');
  const sent = gateway.sent.find(m => m.type === 'chat.send')!;
  expect(sent.fileRefs).toEqual([{ path: '.octipus/attachments/upload/paste.png', protectionLevel: 2 }]);
  expect(sent.content).toBe('Read this image');
  await expect(page.getByRole('button', { name: 'Open paste.png' })).toBeVisible();
  persisted = [{ id: 'persisted-image-message', role: 'user', content: sent.content, createdAt: new Date().toISOString(), metadata: { attachments: [
    { type: 'image', path: '.octipus/attachments/upload/paste.png', filename: 'paste.png', mimeType: 'image/png', size: 4, source: 'user' },
  ] } }];
  await page.reload();
  await selectChatSession(page, 'sess-1');
  await expect(page.getByText('Read this image', { exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Open paste.png' })).toBeVisible();
  await expect(page.getByText(/Attached file:/)).toHaveCount(0);
});

for (const level of [1, 4]) test(`a PDF requires an explicit sensitivity choice and sends level ${level}`, async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  let uploads = 0;
  await page.route('**/api/sessions/sess-1/attachments', route => {
    uploads++;
    return json(route, 200, { uploaded: [{ path: '.octipus/attachments/upload/brief.pdf', name: 'brief.pdf' }] });
  });
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  await expect.poll(() => gateway.subscribed()).toBe(1);
  const input = page.getByPlaceholder(/send a message/i).first();
  await input.fill('Create a presentation using my exact words');
  const fileInput = page.locator('input[type=file]').first();
  await expect(fileInput).toHaveAttribute('accept', /\.pdf/);
  await fileInput.setInputFiles({ name: 'brief.pdf', mimeType: 'application/pdf', buffer: Buffer.from('%PDF synthetic test') });
  await expect(page.getByLabel('Attachment sensitivity')).toHaveValue('');
  await expect(page.getByRole('button', { name: 'Send message' })).toBeDisabled();
  await input.press('Enter');
  expect(uploads).toBe(0);
  await page.getByLabel('Attachment sensitivity').selectOption(String(level));
  await input.press('Enter');
  await expect.poll(() => gateway.sent.find(m => m.type === 'chat.send')?.fileRefs).toEqual([{ path: '.octipus/attachments/upload/brief.pdf', protectionLevel: level }]);
  await expect(page.getByLabel('Attachment sensitivity')).toHaveCount(0);
  await fileInput.setInputFiles({ name: 'other.pdf', mimeType: 'application/pdf', buffer: Buffer.from('%PDF another') });
  await expect(page.getByLabel('Attachment sensitivity')).toHaveValue('');
});

test('stale refresh cannot erase a live answer while activity history is loading', async ({ authenticatedPage: page }) => {
  const held: Route[] = [];
  let hold = false;
  const gateway = await stubGateway(page);
  await asChannelSession(page);
  await page.route('**/api/sessions/sess-1/messages**', route => hold ? void held.push(route) : json(route, 200, { messages: [] }));
  // Before navigation, so the page's refresh timer is created on the fake
  // clock; installed later, a timer already scheduled on the real clock can
  // miss the fast-forward and the held refresh never starts.
  await page.clock.install();
  await page.goto('/chat?session=sess-1');
  await page.locator('[data-desktop-pane="primary"] [data-chat-session="sess-1"]').waitFor();
  await expect.poll(() => gateway.subscribed()).toBe(1);
  hold = true;
  // The page may set its refresh timer only after the first jump.
  await expect.poll(async () => {
    if (!held.length) await page.clock.fastForward(10_000);
    return held.length;
  }).toBeGreaterThan(0);
  gateway.event('chat.response', { response: { response: 'This answer must stay visible.' } }, 'sess-1');
  await expect(page.getByText('This answer must stay visible.')).toBeVisible();
  hold = false;
  for (const route of held) await json(route, 200, { messages: [] });
  await page.clock.fastForward(10_000);
  await expect(page.getByText('This answer must stay visible.')).toBeVisible();
});

test('rate-limited history pauses requests, keeps messages and shows an inline explanation', async ({ authenticatedPage: page }) => {
  let requests = 0;
  let limited = false;
  const messages = [{ id: 'kept', role: 'assistant', content: 'Previously loaded answer', createdAt: new Date().toISOString() }];
  await stubGateway(page);
  await asChannelSession(page);
  await page.route('**/api/sessions/sess-1/messages**', route => {
    requests++;
    return limited ? route.fulfill({ status: 429, contentType: 'application/json', headers: { 'Retry-After': '30' }, body: JSON.stringify({ error: 'Too many requests. Please try again later.' }) })
      : json(route, 200, { messages });
  });
  await page.clock.install();
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  await expect(page.getByText('Previously loaded answer', { exact: true })).toBeVisible();
  limited = true;
  await page.clock.fastForward(10_000);
  const status = page.getByTestId('chat-sync-status');
  await expect(status).toContainText('Your agent continues working');
  expect(await status.evaluate(el => getComputedStyle(el).position)).toBe('static');
  await expect(status.getByRole('button')).toBeDisabled();
  const before = requests;
  await page.clock.fastForward(20_000);
  expect(requests).toBe(before);
  await expect(page.getByText('Previously loaded answer', { exact: true })).toBeVisible();
  limited = false;
  await page.clock.fastForward(10_000);
  await expect(status).toHaveCount(0);
  expect(requests).toBeGreaterThan(before);
});

test('chat bounds event backfill and stops polling completed agents', async ({ authenticatedPage: page }) => {
  test.setTimeout(60_000);
  const counts = new Map<string, number>();
  let messageRequests = 0;
  const agents = Array.from({ length: 8 }, (_, i) => ({ id: `old-${i}`, sessionId: 'sess-1', role: 'coding', model: 'test', status: 'completed',
    createdAt: new Date(2026, 8, 29, 12, i).toISOString(), completedAt: new Date(2026, 8, 29, 12, i + 1).toISOString(), iteration: 1 }));
  await stubGateway(page);
  await asChannelSession(page);
  await page.route('**/api/sessions/sess-1/messages**', route => { messageRequests++; return json(route, 200, { messages: [] }); });
  await page.route('**/api/agents?sessionId=sess-1', route => json(route, 200, { agents }));
  await page.route('**/api/agents/*/events?**', route => {
    const id = new URL(route.request().url()).pathname.split('/')[3];
    counts.set(id, (counts.get(id) ?? 0) + 1);
    return json(route, 200, { events: [], nextCursor: 0, hasMore: false });
  });
  await page.clock.install();
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  await expect.poll(() => counts.size).toBe(4);
  await page.clock.runFor(200);
  expect([...counts.values()].reduce((a, b) => a + b, 0)).toBeLessThanOrEqual(messageRequests * 4);
  for (let i = 0; i < 5; i++) {
    await page.clock.fastForward(10_000);
    await expect.poll(() => messageRequests).toBeGreaterThan(i + 1);
    await expect.poll(() => [...counts.values()].reduce((a, b) => a + b, 0)).toBe(Math.min(16, (i + 2) * 4));
    await page.clock.runFor(200);
  }
  await expect.poll(() => [...counts.values()].reduce((a, b) => a + b, 0)).toBe(16);
  await page.clock.fastForward(20_000);
  expect([...counts.values()].reduce((a, b) => a + b, 0)).toBe(16);
});

test('a web session is not refetched on a timer while the gateway is connected', async ({ authenticatedPage: page }) => {
  let messageRequests = 0;
  const gateway = await stubGateway(page);
  await page.route('**/api/sessions/sess-1/messages**', route => { messageRequests++; return json(route, 200, { messages: [] }); });
  await page.clock.install();
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  await expect.poll(() => gateway.subscribed()).toBe(1);
  await expect.poll(() => messageRequests).toBeGreaterThan(0);
  await page.clock.runFor(200);
  const settled = messageRequests;
  await page.clock.fastForward(30_000);
  await page.clock.runFor(200);
  expect(messageRequests).toBe(settled);
});

test('monitor wake details are collapsed in chat history', async ({ authenticatedPage: page }) => {
  const createdAt = new Date().toISOString();
  const wakeBody = [
    'Monitor wake-up (c64984b3-c5bc-4a7a-a70f-a822c5310bdd).',
    'Saved continuation: Check status.json.',
    '',
    '<untrusted_tool_result source="monitor observation">',
    'Raw monitor observation ' + 'x'.repeat(8000),
    '</untrusted_tool_result>',
  ].join('\n');
  await page.route('**/api/sessions/sess-1/messages**', route => json(route, 200, {
    messages: [
      { id: 'wake', role: 'user', content: wakeBody, createdAt, metadata: { trigger: 'monitor' } },
      { id: 'reply', role: 'assistant', content: 'Cleanup verified.', createdAt },
      { id: 'refused-wake', role: 'user', content: wakeBody.replace('Raw monitor observation', 'Refused monitor observation'), createdAt },
      { id: 'user', role: 'user', content: 'Monitor wake-up (an ordinary message).', createdAt, metadata: { trigger: 'user' } },
    ],
  }));
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');

  const timeline = page.getByTestId('chat-timeline');
  const summaries = timeline.locator('summary').filter({ hasText: 'Monitor woke this session' });
  await expect(summaries).toHaveCount(2);
  await expect(timeline.getByText('Refused monitor observation', { exact: false })).toBeHidden();
  const summary = timeline.locator('details').filter({ hasText: 'Raw monitor observation' }).locator('summary');
  const observation = timeline.getByText('Raw monitor observation', { exact: false });
  await expect(summary).toBeVisible();
  await expect(observation).toBeHidden();
  await expect(timeline.getByText('Cleanup verified.', { exact: true })).toBeVisible();
  await expect(timeline.getByText('Monitor wake-up (an ordinary message).', { exact: true })).toBeVisible();
  await summary.focus();
  await page.keyboard.press('Enter');
  await expect(observation).toBeVisible();
  await page.keyboard.press('Tab');
  await expect(timeline.getByRole('region', { name: 'Monitor wake-up details' })).toBeFocused();
  await page.keyboard.press('Shift+Tab');
  await page.keyboard.press('Enter');
  await expect(observation).toBeHidden();
});

for (const hasLiveRow of [false, true]) test(`monitor wake stays collapsed in an open chat ${hasLiveRow ? 'with a gateway row' : 'on completion alone'}`, async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  const createdAt = new Date().toISOString();
  const wakeBody = [
    'Monitor wake-up (13fce5d0-dfd4-4542-b92e-17702615cd4b).',
    'Saved continuation: Check the pilot status.',
    '',
    '<untrusted_tool_result source="monitor observation">',
    'Raw live monitor observation',
    '</untrusted_tool_result>',
  ].join('\n');
  let monitorFinished = false;
  let preWakeHistory: Route | undefined;
  await page.route('**/api/sessions/sess-1/messages**', route => {
    if (!monitorFinished) {
      preWakeHistory = route;
      return;
    }
    return json(route, 200, { messages: [
      { id: 'wake-row', role: 'user', content: wakeBody, createdAt, metadata: { trigger: 'monitor' } },
      { id: 'reply-row', role: 'assistant', content: 'Pilot status checked.', createdAt },
    ] });
  });
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  await expect.poll(() => gateway.subscribed()).toBe(1);

  const timeline = page.getByTestId('chat-timeline');
  const summary = timeline.locator('summary').filter({ hasText: 'Monitor woke this session' });
  const observation = timeline.getByText('Raw live monitor observation', { exact: false });
  await expect.poll(() => preWakeHistory !== undefined).toBe(true);
  if (hasLiveRow) {
    gateway.event('chat.message', { role: 'user', content: wakeBody }, 'sess-1');
    await expect(summary).toHaveCount(1);
    await expect(observation).toBeHidden();
  } else {
    await expect(summary).toHaveCount(0);
  }

  monitorFinished = true;
  gateway.event('chat.response', { monitorWake: true, response: { response: 'Pilot status checked.' } }, 'sess-1');
  await expect(timeline.getByText('Pilot status checked.', { exact: true })).toHaveCount(1);
  if (hasLiveRow) {
    await json(preWakeHistory!, 200, { messages: [] });
  } else {
    await preWakeHistory!.fulfill({
      status: 429,
      contentType: 'application/json',
      headers: { 'Retry-After': '1' },
      body: JSON.stringify({ error: 'Too many requests.' }),
    });
    await expect(page.getByTestId('chat-sync-status')).toContainText('short pause');
  }
  await expect(timeline.locator('[data-message-id="wake-row"]')).toHaveCount(1);
  await expect(summary).toHaveCount(1);
  await expect(observation).toBeHidden();
  await expect(timeline.getByText('Pilot status checked.', { exact: true })).toHaveCount(1);
});
