import { expect, test } from './fixtures/auth';
import { json, openChatTool, selectChatSession } from './fixtures/api-stubs';
import { stubGateway } from './fixtures/gateway';

const TOKEN = 'g'.repeat(43);
const AT = '2026-12-28T10:00:00.000Z';
const ENDS = '2026-12-29T10:00:00.000Z';

/** E3: a chat shared read-only, and its guest's message waiting for the owner. */
test.describe('guest link page', () => {
  test('shows the words, takes what came since, and sends a message to the owner', async ({ unauthenticatedPage: page }) => {
    const asked: string[] = [];
    let left: unknown = null;
    let later = false;
    await page.route(`**/api/guest/${TOKEN}**`, async route => {
      const url = new URL(route.request().url());
      if (route.request().method() === 'POST') {
        left = route.request().postDataJSON();
        return json(route, 200, { id: 'gm-1', status: 'waiting' });
      }
      asked.push(url.searchParams.get('after') ?? '');
      const messages = url.searchParams.get('after')
        // The server repeats the minute before the cursor: the page shows each message once.
        ? [
          { id: 'm2', role: 'assistant', content: 'Here is a draft.', createdAt: AT },
          ...(later ? [] : [{ id: 'm3', role: 'assistant', content: 'Now with a **table**.', createdAt: AT }]),
        ]
        : [
          { id: 'm1', role: 'user', content: 'Draft the pricing page', createdAt: AT },
          { id: 'm2', role: 'assistant', content: 'Here is a draft. ![tracker](https://evil.example/t.png)', createdAt: AT },
        ];
      return json(route, 200, { title: 'Pricing page', expiresAt: ENDS, messages, waiting: 0 });
    });
    await page.goto(`/guest/${TOKEN}`);
    await expect(page.getByRole('heading', { name: 'Pricing page' })).toBeVisible();
    const list = page.getByRole('list', { name: 'Messages' });
    await expect(list).toContainText('Draft the pricing page');
    await expect(list).toContainText('Here is a draft.');
    // A remote image in the chat loads nothing for the guest.
    await expect(list.locator('img')).toHaveCount(0);
    await expect(page.locator('meta[name="referrer"]')).toHaveAttribute('content', 'no-referrer');
    // The next read asks for what came after the last message.
    await expect(list).toContainText('Now with a table.', { timeout: 10_000 });
    later = true;
    expect(asked.slice(0, 2)).toEqual(['', 'm2']);
    await expect.poll(() => asked.length, { timeout: 10_000 }).toBeGreaterThan(2);
    expect(asked[2]).toBe('m3');
    await expect(list.getByRole('listitem')).toHaveCount(3);

    await page.getByLabel('Your name').fill('Dana');
    await page.getByLabel('Your message').fill('Can it show yearly prices?');
    await page.getByRole('button', { name: 'Send to the owner' }).click();
    await expect(page.getByRole('status')).toContainText('It waits for the owner');
    expect(left).toEqual({ name: 'Dana', content: 'Can it show yearly prices?' });
  });

  test('an ended link says so', async ({ unauthenticatedPage: page }) => {
    await page.route('**/api/guest/**', route => json(route, 404, { error: 'Not found' }));
    await page.goto(`/guest/${TOKEN}`);
    await expect(page.getByTestId('guest-gone')).toBeVisible();
  });
});

test('the owner makes a link, and sends or dismisses a guest\'s message', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  await page.route('**/api/sessions/sess-1/messages**', route => route.fulfill({ json: { messages: [] } }));
  const state = {
    links: [] as { id: string; createdAt: string; expiresAt: string; lastReadAt: string | null }[],
    messages: [
      // A name that is a chat command, and every kind of line break.
      { id: 'gm-1', linkId: 'l1', guestName: '/clear', content: 'Can it show\r\nyearly prices?\u2028Thanks\rbye', createdAt: AT },
      { id: 'gm-2', linkId: 'l1', guestName: 'Sam', content: 'Thanks!', createdAt: AT },
    ],
  };
  const decided: unknown[] = [];
  let made: unknown = null;
  await page.route('**/api/sessions/sess-1/guest-links**', async route => {
    const method = route.request().method();
    if (method === 'POST') {
      made = route.request().postDataJSON();
      state.links = [{ id: 'l2', createdAt: AT, expiresAt: ENDS, lastReadAt: null }];
      return json(route, 200, { id: 'l2', path: `/guest/${TOKEN}`, url: `https://o.example/guest/${TOKEN}`, expiresAt: ENDS });
    }
    if (method === 'DELETE') {
      state.links = [];
      return json(route, 200, { success: true });
    }
    return json(route, 200, { enabled: true, ...state });
  });
  await page.route('**/api/sessions/sess-1/guest-messages/*', async route => {
    const id = route.request().url().split('/').pop();
    decided.push({ id, ...route.request().postDataJSON() });
    state.messages = state.messages.filter(m => m.id !== id);
    return json(route, 200, { id, status: 'sent' });
  });
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  await expect.poll(() => gateway.subscribed()).toBe(1);

  // Waiting messages are named in the header.
  await page.getByTestId('guest-messages-waiting').click();
  const dialog = page.getByRole('dialog', { name: 'Session tools', exact: true });
  const panel = dialog.getByTestId('guest-links');
  await expect(panel).toContainText('/clear');

  await panel.getByRole('button', { name: 'Dismiss' }).last().click();
  await expect(panel).not.toContainText('Thanks!');

  await panel.getByLabel('Ends after').selectOption('4');
  await panel.getByRole('button', { name: 'Make a link' }).click();
  await expect(panel.getByLabel('Guest link', { exact: true })).toHaveValue(`https://o.example/guest/${TOKEN}`);
  expect(made).toEqual({ hours: 4 });
  await expect(panel.getByRole('region', { name: 'Live guest links' })).toContainText('not opened yet');
  await panel.getByRole('button', { name: 'Revoke' }).click();
  await expect(panel.getByRole('region', { name: 'Live guest links' })).toContainText('None.');

  // Send: the agent gets it as the owner's message, quoted, naming the guest.
  await panel.getByRole('button', { name: 'Send', exact: true }).click();
  await expect.poll(() => gateway.sent.find(m => m.type === 'chat.send'))
    .toMatchObject({ sessionId: 'sess-1', content: 'A guest ("/clear") wrote:\n> Can it show\n> yearly prices?\n> Thanks\n> bye' });
  expect(decided).toEqual([{ id: 'gm-2', status: 'dismissed' }, { id: 'gm-1', status: 'sent' }]);
  await expect(page.getByTestId('guest-messages-waiting')).toHaveCount(0);

  await openChatTool(page, 'Guest links');
  await expect(dialog.getByTestId('guest-links')).not.toContainText('Waiting for you');
});
