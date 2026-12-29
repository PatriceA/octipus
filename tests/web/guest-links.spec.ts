import { json, openChatTool } from './fixtures/api-stubs';
import { expect, expectNoConsoleErrors, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';

const TOKEN = 'T'.repeat(43);

test('a guest reads the conversation without signing in and leaves a message', async ({ unauthenticatedPage: page, consoleErrors }) => {
  const sent: { token: string | undefined; authorization: string | undefined; body: unknown }[] = [];
  const outside: string[] = [];
  page.on('request', request => {
    if (request.url().includes('outside.example')) outside.push(request.url());
  });
  let waiting: { text: string; at: string }[] = [];
  let dead = false;
  await page.route('**/api/guest/session', route => {
    expect(route.request().headers()['x-octipus-guest']).toBe(TOKEN);
    expect(route.request().headers().authorization).toBeUndefined();
    return dead
      ? json(route, 404, { error: 'This link does not work. It may have expired or been turned off.' })
      : json(route, 200, {
        title: 'Trip plan',
        expiresAt: '2026-12-02T10:00:00.000Z',
        truncated: false,
        waiting,
        messages: [
          { from: 'owner', text: 'Where shall we go?', at: '2026-12-01T10:00:00.000Z' },
          { from: 'assistant', text: 'To **Lisbon**. ![map](https://outside.example/pixel.png)', at: '2026-12-01T10:01:00.000Z' },
        ],
      });
  });
  await page.route('**/api/guest/messages', route => {
    const headers = route.request().headers();
    sent.push({ token: headers['x-octipus-guest'], authorization: headers.authorization, body: route.request().postDataJSON() });
    waiting = [{ text: 'Can we go in May?', at: '2026-12-01T11:00:00.000Z' }];
    return json(route, 200, { success: true });
  });

  await page.goto(`/guest#${TOKEN}`);
  await expect(page.getByRole('heading', { name: 'Trip plan' })).toBeVisible();
  await expect(page.getByRole('list', { name: 'Messages' })).toContainText('To Lisbon.');
  await expect(page.locator('meta[name="robots"]')).toHaveAttribute('content', 'noindex, nofollow');
  await expect(page.locator('meta[name="referrer"]')).toHaveAttribute('content', 'no-referrer');
  // The picture in the answer is a link, not loaded.
  await expect(page.getByRole('img')).toHaveCount(0);

  await page.getByLabel('Leave a message').fill('Can we go in May?');
  await page.getByRole('button', { name: 'Send to the owner' }).click();
  await expect(page.getByText('Guest · waiting for the owner')).toBeVisible();
  await expect(page.getByLabel('Leave a message')).toHaveValue('');
  expect(sent).toEqual([{ token: TOKEN, authorization: undefined, body: { content: 'Can we go in May?' } }]);
  expect(outside).toEqual([]);

  // Turned off: what was on screen goes with it.
  dead = true;
  await page.reload();
  await expect(page.getByRole('alert')).toContainText('This link does not work.');
  await expect(page.getByText('Lisbon')).toHaveCount(0);
  expectNoConsoleErrors(consoleErrors);
});

test('the owner makes a link, turns it off, and sends or dismisses what a guest left', async ({ authenticatedPage: page }) => {
  await stubGateway(page);
  await page.route('**/api/sessions/sess-1/messages**', route => json(route, 200, { messages: [
    { id: 'm1', role: 'user', content: 'Where shall we go?', createdAt: '2026-12-01T10:00:00Z' },
  ] }));
  let links: unknown[] = [];
  let waiting = [
    { id: 'g1', content: 'Can we go in May?', createdAt: '2026-12-01T11:00:00.000Z' },
    { id: 'g2', content: 'buy my things', createdAt: '2026-12-01T11:01:00.000Z' },
  ];
  const writes: string[] = [];
  await page.route('**/api/sessions/sess-1/guest-links**', route => {
    const method = route.request().method();
    if (method === 'GET') return json(route, 200, { links, notice: 'Anyone who has the link can read this conversation.', unavailable: null });
    writes.push(`${method} ${new URL(route.request().url()).pathname.replace(/^.*sess-1\//, '')}`);
    links = method === 'POST' ? [{ id: 'l1', createdAt: '2026-12-01T10:00:00.000Z', expiresAt: '2026-12-02T10:00:00.000Z', lastReadAt: null }] : [];
    return json(route, 200, method === 'POST' ? { id: 'l1', path: `/guest#${TOKEN}`, url: null } : { success: true });
  });
  await page.route('**/api/sessions/sess-1/guest-messages**', route => {
    const method = route.request().method();
    if (method === 'GET') return json(route, 200, { messages: waiting, linked: true });
    const path = new URL(route.request().url()).pathname.replace(/^.*sess-1\//, '');
    writes.push(`${method} ${path}`);
    waiting = waiting.filter(message => !path.includes(message.id));
    return json(route, method === 'POST' ? 202 : 200, { success: true });
  });

  await page.goto('/chat?session=sess-1');
  const guests = page.getByRole('region', { name: 'Guest messages' });
  await expect(guests).toContainText('Can we go in May?');
  await expect(guests).toContainText('with your tools and permissions');
  await guests.getByRole('listitem').filter({ hasText: 'buy my things' }).getByRole('button', { name: 'Dismiss' }).click();
  await expect(guests).not.toContainText('buy my things');
  await guests.getByRole('button', { name: 'Send to the assistant' }).click();
  await expect(guests).toHaveCount(0);

  const dialog = await openChatTool(page, 'Share');
  await expect(dialog).toContainText('Anyone who has the link can read this conversation.');
  await dialog.getByRole('button', { name: 'Create a link for 24 hours' }).click();
  await expect(dialog.getByLabel('Your link. Copy it now: it is not shown again.')).toHaveValue(new RegExp(`/guest#${TOKEN}$`));
  await dialog.getByRole('button', { name: 'Turn off' }).click();
  await expect(dialog.getByLabel(/Your link/)).toHaveCount(0);
  expect(writes).toEqual(['DELETE guest-messages/g2', 'POST guest-messages/g1/send', 'POST guest-links', 'DELETE guest-links/l1']);
});
