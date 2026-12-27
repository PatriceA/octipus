import { expect, test } from './fixtures/auth';
import { json } from './fixtures/api-stubs';

const createdAt = '2026-12-01T10:00:00.000Z';
const chat = Array.from({ length: 250 }, (_, n) => ({ id: `m${n}`, role: n % 2 ? 'assistant' : 'user', content: `Line ${n} of the trip`, createdAt: new Date(Date.parse(createdAt) + n * 60_000).toISOString() }));

test('a search in Sessions finds messages and opens the chat at one on an older page', async ({ authenticatedPage: page }) => {
  const queries: string[] = [];
  let failing = true;
  const session = (id: string, title: string) => ({ id, title, status: 'active', updatedAt: createdAt, messageCount: 250, tokenCount: 0 });
  await page.route('**/api/sessions', route => json(route, 200, { sessions: [session('plans', 'Trip plans'), session('sess-1', 'Release notes')] }));
  await page.route('**/api/sessions/search?**', route => {
    queries.push(new URL(route.request().url()).searchParams.get('q') ?? '');
    if (failing) return json(route, 500, { error: 'database down' });
    return json(route, 200, { hasMore: true, results: [
      { session: session('old', 'Lisbon'), count: 5, messages: [{ id: 'm20', role: 'user', createdAt, snippet: [{ text: 'Line 20 of the ', match: false }, { text: 'trip', match: true }] }] },
      // Its name is in the list above already.
      { session: session('plans', 'Trip plans'), count: 0, messages: [] },
    ] });
  });
  await page.route('**/api/sessions/old/messages?**', route => {
    const before = new URL(route.request().url()).searchParams.get('before');
    const end = before ? chat.findIndex(message => message.id === before) : chat.length;
    const start = Math.max(0, end - 100);
    return json(route, 200, { messages: chat.slice(start, end), hasMore: start > 0, nextCursor: start > 0 ? chat[start].id : null });
  });
  await page.goto('/');
  await page.getByRole('navigation', { name: 'Workspace dock' }).getByRole('link', { name: 'Sessions', exact: true }).click();
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  const found = launcher.getByRole('region', { name: 'In conversations' });
  await launcher.getByRole('searchbox', { name: 'Search sessions' }).pressSequentially('trip');
  await expect(found).toContainText('Could not search the conversations: database down');
  // One request for the word, not one for each letter.
  expect(queries).toEqual(['trip']);
  failing = false;
  await found.getByRole('button', { name: 'Try again' }).click();
  await expect(found.locator('mark')).toHaveText('trip');
  await expect(found).toContainText('5 messages');
  await expect(found).toContainText('Add a word to narrow the search.');
  await expect(found).not.toContainText('Trip plans');
  await found.getByRole('button', { name: /Line 20 of the trip/ }).click();

  const timeline = page.getByTestId('chat-timeline');
  const message = timeline.locator('[data-message-id="m20"]');
  await expect(message).toBeInViewport();
  await expect(message).toHaveClass(/outline-primary/);
  await expect(timeline.locator('[data-message-id="m249"]')).not.toBeInViewport();
});
