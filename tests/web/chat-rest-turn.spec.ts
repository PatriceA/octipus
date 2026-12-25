import type { Page } from '@playwright/test';
import { json, selectChatSession } from './fixtures/api-stubs';
import { expect, stubTab, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';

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
