import { json, selectChatSession } from './fixtures/api-stubs';
import { expect, FULLSTACK, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';

test('chat opens at the latest message, follows late layout, and respects reading older messages', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  await page.route('**/api/sessions/*/messages**', async route => {
    const session = new URL(route.request().url()).pathname.split('/')[3];
    await json(route, 200, { messages: Array.from({ length: 70 }, (_, index) => ({
      id: `${session}-${index}`, role: index % 2 ? 'assistant' : 'user',
      content: `Message ${index} in ${session}\n\n${'Conversation history with enough detail to fill the viewport. '.repeat(8)}`,
      createdAt: new Date(Date.UTC(2026, 9, 25, 10, 0, index)).toISOString(),
    })) });
  });
  const timeline = page.getByTestId('chat-timeline');
  const distance = () => timeline.evaluate(el => el.scrollHeight - el.scrollTop - el.clientHeight);
  await page.goto('/chat?session=sess-1');
  await expect(page.locator('[data-message-id="sess-1-69"]')).toBeAttached();
  await expect.poll(distance).toBeLessThanOrEqual(2);
  // A media/markdown layout change after initial rendering must stay pinned.
  await page.locator('[data-message-id="sess-1-69"]').evaluate(el => { el.style.minHeight = '500px'; });
  await expect.poll(distance).toBeLessThanOrEqual(2);
  await timeline.evaluate(el => { el.scrollTop = 300; });
  await expect(page.getByRole('button', { name: 'Scroll to bottom', exact: true })).toBeVisible();
  gateway.event('chat.message', { role: 'assistant', content: 'A fresh conversation message' }, 'sess-1');
  await expect(timeline.getByText('A fresh conversation message', { exact: true })).toBeAttached();
  await expect.poll(() => timeline.evaluate(el => el.scrollTop)).toBeLessThan(400);
  await page.getByRole('button', { name: 'Scroll to bottom', exact: true }).click();
  await expect.poll(distance).toBeLessThanOrEqual(2);
  // Switching from an older position to an equally long conversation resets follow state.
  await timeline.evaluate(el => { el.scrollTop = 300; });
  await expect(page.getByRole('button', { name: 'Scroll to bottom', exact: true })).toBeVisible();
  await selectChatSession(page, 'sess-2');
  await expect(page.locator('[data-message-id="sess-2-69"]')).toBeAttached();
  await expect.poll(distance).toBeLessThanOrEqual(2);
  await page.reload();
  await expect(page.locator('[data-message-id="sess-2-69"]')).toBeAttached();
  await expect.poll(distance).toBeLessThanOrEqual(2);
});

test('switching sessions keeps the composer, draft, attachment and reading position with their session', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  await page.route('**/api/sessions/*/messages**', route => {
    const session = new URL(route.request().url()).pathname.split('/')[3];
    return json(route, 200, { messages: Array.from({ length: 60 }, (_, index) => ({
      id: `${session}-${index}`, role: 'assistant',
      content: `History line ${index} in ${session}\n\n${'Enough history to preserve the viewport. '.repeat(5)}`,
      createdAt: new Date(Date.UTC(2026, 9, 25, 10, 0, index)).toISOString(),
    })) });
  });
  await page.goto('/chat');
  const composer = page.locator('textarea').first();
  const element = await composer.elementHandle();
  const timeline = page.getByTestId('chat-timeline');
  await selectChatSession(page, 'sess-1');
  await expect(page.locator('[data-message-id="sess-1-59"]')).toBeAttached();
  await timeline.evaluate(node => { node.scrollTop = 320; });
  await expect(page.getByRole('button', { name: 'Scroll to bottom' })).toBeVisible();
  await composer.fill('Draft for the first session');
  await page.locator('input[type=file]').first().setInputFiles({
    name: 'first-session.txt',
    mimeType: 'text/plain',
    buffer: Buffer.from('First-session attachment'),
  });
  await selectChatSession(page, 'sess-2');
  await expect(composer).toHaveValue('');
  await expect(page.getByText('first-session.txt', { exact: true })).toBeHidden();
  await composer.fill('Draft for the second session');
  await composer.press('Enter');
  await expect.poll(() => gateway.sent.find(frame => frame.type === 'chat.send')).toMatchObject({
    sessionId: 'sess-2', content: 'Draft for the second session',
  });

  await selectChatSession(page, 'sess-1');
  await expect(composer).toHaveValue('Draft for the first session');
  await expect(page.getByText('first-session.txt', { exact: true })).toBeVisible();
  expect(await composer.evaluate((node, original) => node === original, element!)).toBe(true);
  await expect.poll(() => timeline.evaluate(el => el.scrollTop)).toBeCloseTo(320, 0);

  await page.getByRole('button', { name: 'Open Octipus launcher' }).click();
  await page.getByRole('dialog', { name: 'Octipus launcher' }).getByRole('link', { name: 'Today', exact: true }).click();
  await expect(page).toHaveURL(/\/today$/);
  await page.goBack();
  await selectChatSession(page, 'sess-1');
  await expect(composer).toHaveValue('Draft for the first session');
  await expect(page.getByText('first-session.txt', { exact: true })).toBeVisible();
});

test('each free-floating Chat scrolls and returns to its own latest message', async ({ authenticatedPage: page }) => {
  test.skip(!!FULLSTACK, 'Supplies two long histories and live messages through browser fixtures');
  const gateway = await stubGateway(page);
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.route('**/api/sessions/*/messages**', route => {
    const sessionId = new URL(route.request().url()).pathname.split('/')[3];
    return json(route, 200, { messages: Array.from({ length: 60 }, (_, index) => ({
      id: `${sessionId}-${index}`, role: 'user',
      content: `History line ${index} in ${sessionId}`,
      createdAt: new Date(Date.UTC(2026, 9, 25, 10, 0, index)).toISOString(),
    })) });
  });
  await page.goto('/');
  const dock = page.getByRole('navigation', { name: 'Workspace dock' });
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  for (const title of ['First chat', 'Second chat']) {
    await dock.getByRole('link', { name: 'Sessions', exact: true }).click();
    await launcher.getByRole('button', { name: new RegExp(`Open conversation ${title}`) }).click();
  }
  await page.getByRole('combobox', { name: 'Pane layout' }).selectOption('floating');
  const firstPane = page.getByRole('region', { name: 'First chat pane' });
  const secondPane = page.getByRole('region', { name: 'Second chat pane' });
  for (const pane of [firstPane, secondPane]) await expect(pane).toHaveAttribute('data-floating', 'true');

  const first = firstPane.getByTestId('chat-timeline');
  const second = secondPane.getByTestId('chat-timeline');
  await expect(first.getByText('History line 59 in sess-1', { exact: true })).toBeAttached();
  await expect(second.getByText('History line 59 in sess-2', { exact: true })).toBeAttached();
  await expect.poll(() => gateway.sent.some(frame => frame.type === 'subscribe' && frame.resources?.includes('chat:inbox'))).toBe(true);
  const measure = (timeline: typeof first) => timeline.evaluate(el => ({
    top: el.scrollTop, length: el.scrollHeight, remaining: el.scrollHeight - el.scrollTop - el.clientHeight,
  }));
  await expect.poll(async () => (await measure(first)).remaining).toBeLessThanOrEqual(2);
  await expect.poll(async () => (await measure(second)).remaining).toBeLessThanOrEqual(2);
  const firstHistoryLength = (await measure(first)).length;

  await first.hover();
  await page.mouse.wheel(0, -850);
  const firstBottom = firstPane.getByRole('button', { name: 'Scroll to bottom', exact: true });
  const secondBottom = secondPane.getByRole('button', { name: 'Scroll to bottom', exact: true });
  await expect(firstBottom).toBeVisible();
  expect((await measure(first)).length).toBe(firstHistoryLength);
  await expect(secondBottom).toBeHidden();
  await expect.poll(async () => (await measure(second)).remaining).toBeLessThanOrEqual(2);

  await second.hover();
  await page.mouse.wheel(0, -540);
  await expect(secondBottom).toBeVisible();
  const secondReadingPosition = (await measure(second)).top;
  await firstBottom.click();
  await expect(firstBottom).toBeHidden();
  await expect.poll(async () => (await measure(first)).remaining).toBeLessThanOrEqual(2);
  expect((await measure(second)).top).toBeCloseTo(secondReadingPosition, 0);

  gateway.event('chat.message', { role: 'assistant', content: 'New message for the first window' }, 'sess-1');
  gateway.event('chat.message', { role: 'assistant', content: 'New message for the second window' }, 'sess-2');
  await expect(first.getByText('New message for the first window', { exact: true })).toBeAttached();
  await expect(second.getByText('New message for the second window', { exact: true })).toBeAttached();
  await expect.poll(async () => (await measure(first)).remaining).toBeLessThanOrEqual(2);
  expect((await measure(second)).top).toBeCloseTo(secondReadingPosition, 0);
  await secondBottom.click();
  await expect(secondBottom).toBeHidden();
  await expect.poll(async () => (await measure(second)).remaining).toBeLessThanOrEqual(2);
  await expect.poll(async () => (await measure(first)).remaining).toBeLessThanOrEqual(2);
});
