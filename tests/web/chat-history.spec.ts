import type { Page } from '@playwright/test';
import { json, openChatTool, selectChatSession } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';

/** A session of `total` messages, served as the backend pages it. `state.fail` refuses older pages. */
async function stubHistory(page: Page, total: number) {
  const state = { total, fail: false, before: [] as string[] };
  await page.route('**/api/sessions/*/messages**', route => {
    const url = new URL(route.request().url());
    const session = url.pathname.split('/')[3];
    const all = Array.from({ length: state.total }, (_, index) => ({
      id: `${session}-${index}`, role: index % 2 ? 'assistant' : 'user',
      content: `Message ${index}.\n\n${'Enough text to fill the viewport. '.repeat(index % 7 + 1)}`,
      createdAt: new Date(Date.UTC(2026, 9, 25, 10, 0, index)).toISOString(),
    }));
    const limit = Number(url.searchParams.get('limit'));
    if (url.searchParams.get('page') !== 'true') return json(route, 200, { messages: all.slice(0, limit) });
    const before = url.searchParams.get('before');
    if (before) {
      state.before.push(before);
      if (state.fail) return json(route, 500, { error: 'no' });
    }
    const end = before ? all.findIndex(message => message.id === before) : all.length;
    const start = Math.max(0, end - limit);
    return json(route, 200, { messages: all.slice(start, end), hasMore: start > 0 });
  });
  return state;
}

const row = (page: Page, index: number) => page.locator(`[data-message-id="sess-1-${index}"]`);
const topOf = (page: Page, index: number) => row(page, index).evaluate(el => el.getBoundingClientRect().top);

test('a long chat loads its newest messages, and older ones above them without moving the page', async ({ authenticatedPage: page }) => {
  await stubGateway(page);
  const history = await stubHistory(page, 250);
  await page.goto('/chat?session=sess-1');
  await expect(row(page, 249)).toBeInViewport();
  await expect(row(page, 150)).toBeAttached();
  await expect(row(page, 149)).toHaveCount(0);
  expect(history.before).toEqual([]);

  const timeline = page.getByTestId('chat-timeline');
  await row(page, 151).evaluate(el => el.scrollIntoView());
  const before = await topOf(page, 151);
  await expect(row(page, 50)).toBeAttached();
  await expect.poll(() => topOf(page, 151)).toBeCloseTo(before, -1);
  expect(history.before).toEqual(['sess-1-150']);

  // The very top, where a browser keeps no scroll position by itself.
  await timeline.evaluate(el => { el.scrollTop = 0; });
  await expect(row(page, 0)).toBeAttached();
  await expect(row(page, 50)).toBeInViewport();
  await expect(page.getByRole('button', { name: 'Load older messages' })).toHaveCount(0);
  expect(history.before).toEqual(['sess-1-150', 'sess-1-50']);
  const order = await timeline.locator('[data-message-id]').evaluateAll(rows => rows.map(el => Number(el.getAttribute('data-message-id')!.split('-')[2])));
  expect(order).toEqual(Array.from({ length: 250 }, (_, index) => index));
});

test('an older page that fails says so and loads on request', async ({ authenticatedPage: page }) => {
  await stubGateway(page);
  const history = await stubHistory(page, 120);
  history.fail = true;
  await page.goto('/chat?session=sess-1');
  await expect(row(page, 119)).toBeInViewport();
  await page.getByTestId('chat-timeline').evaluate(el => { el.scrollTop = 0; });
  const retry = page.getByRole('button', { name: 'Older messages could not be loaded. Try again' });
  await expect(retry).toBeVisible();
  history.fail = false;
  await retry.click();
  await expect(row(page, 0)).toBeAttached();
  await expect(retry).toHaveCount(0);
});

test('coming back to a chat returns to the older message being read', async ({ authenticatedPage: page }) => {
  await stubGateway(page);
  await stubHistory(page, 250);
  await page.goto('/chat?session=sess-1');
  await expect(row(page, 249)).toBeInViewport();
  await row(page, 151).evaluate(el => el.scrollIntoView());
  await expect(row(page, 50)).toBeAttached();
  await row(page, 100).evaluate(el => el.scrollIntoView());
  await expect(row(page, 100)).toBeInViewport();
  const before = await topOf(page, 100);
  await page.getByRole('button', { name: 'Open Octipus launcher' }).click();
  await page.getByRole('dialog', { name: 'Octipus launcher' }).getByRole('link', { name: 'Today', exact: true }).click();
  await expect(page).toHaveURL(/\/today$/);
  await page.goBack();
  await expect(row(page, 100)).toBeInViewport();
  await expect.poll(() => topOf(page, 100)).toBeCloseTo(before, -1);
});

test('more than a page missed while offline leaves no hole', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  const history = await stubHistory(page, 120);
  await page.goto('/chat?session=sess-1');
  await expect(row(page, 119)).toBeInViewport();
  history.total = 300;
  gateway.send({ type: 'replay', sessionId: 'sess-1', events: [], gap: true });
  await expect(row(page, 299)).toBeAttached();
  await expect(row(page, 119)).toHaveCount(0);
  await row(page, 201).evaluate(el => el.scrollIntoView());
  await expect(row(page, 119)).toBeAttached();
});

test('turning a long chat into a to-do uses its first request', async ({ authenticatedPage: page }) => {
  await stubGateway(page);
  await stubHistory(page, 250);
  await page.goto('/chat?session=sess-1');
  await expect(row(page, 249)).toBeInViewport();
  const dialog = await openChatTool(page, 'Turn into…');
  await expect(dialog.getByLabel('What should be done')).toHaveValue(/^Message 0\./);
});

test('a draft survives a reload with its own chat, and leaves when sent or signed out', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  await stubHistory(page, 2);
  const composer = page.locator('.session-prompt-input textarea');
  await page.goto('/chat?session=sess-1');
  await expect(row(page, 1)).toBeAttached();
  await composer.fill('Half a thought\nand a second line');
  await selectChatSession(page, 'sess-2');
  await expect(composer).toHaveValue('');
  await page.reload();
  await expect(page.locator('[data-chat-session="sess-2"]')).toBeAttached();
  await expect(composer).toHaveValue('');
  await selectChatSession(page, 'sess-1');
  await expect(composer).toHaveValue('Half a thought\nand a second line');
  await composer.press('Enter');
  await expect.poll(() => gateway.sent.some(frame => frame.type === 'chat.send')).toBe(true);
  const kept = () => page.evaluate(() => Object.keys(localStorage).filter(key => key.startsWith('octipus.chat-draft')).length);
  expect(await kept()).toBe(0);
  await composer.fill('Private words');
  expect(await kept()).toBe(1);
  await page.getByText('e2etest', { exact: true }).click();
  await page.getByRole('button', { name: /sign out|log ?out/i }).or(page.getByRole('menuitem', { name: /sign out|log ?out/i })).click();
  await expect(page).toHaveURL(/\/login/);
  expect(await kept()).toBe(0);
});
