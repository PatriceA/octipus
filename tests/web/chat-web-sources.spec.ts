import { json, openChatTool } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';

test('live search activity distinguishes snippets and keeps basic tool output', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  await page.goto('/chat?session=sess-1');
  await expect.poll(() => gateway.sent.some(message => message.type === 'subscribe' && message.resources?.includes('chat:inbox'))).toBe(true);
  gateway.event('agent.spawned', { agentId: 'live-research', role: 'research', model: 'test-model' }, 'sess-1');
  gateway.event('agent.action', {
    agentId: 'live-research',
    type: 'tool_call_complete',
    toolCallId: 'search',
    name: 'websearch__search',
    title: 'Used search',
    status: 'ok',
    result: {
      kind: 'text',
      text: '{"query":"Rust programming","results":[',
      truncated: true,
      webSources: {
        kind: 'snippets',
        warning: 'General search unavailable. Encyclopedia only.',
        rows: [
          { source: 2, title: 'Rust documentation', url: 'https://example.test/docs' },
          { source: 4, title: 'Unsafe link', url: 'javascript:alert(1)' },
          { source: 6, title: 'Link with credentials', url: 'https://user:secret@example.test/' },
        ],
      },
    },
  }, 'sess-1');

  const dialog = await openChatTool(page, 'Activity');
  const activity = dialog.getByRole('region', { name: 'Agent activity' });
  await activity.locator('summary').filter({ hasText: 'research' }).press('Enter');
  await activity.getByRole('button', { name: 'Used search', exact: true }).press('Enter');
  const snippets = activity.getByRole('region', { name: 'Search snippets' });
  const doc = snippets.getByRole('link', { name: 'Rust documentation' });
  await expect(doc).toHaveAttribute('href', 'https://example.test/docs');
  await expect(doc).toHaveAttribute('rel', 'noopener noreferrer');
  await expect(doc).toHaveAttribute('referrerpolicy', 'no-referrer');
  await expect(snippets.getByText('Source 2')).toBeVisible();
  await expect(snippets.getByText(/Encyclopedia only/)).toBeVisible();
  await expect(snippets.getByText('Unsafe link')).toBeVisible();
  await expect(snippets.getByText('Link with credentials')).toBeVisible();
  await expect(snippets.getByRole('link')).toHaveCount(1);
  await expect(activity.locator('pre')).toContainText('Rust programming');
});

test('replayed batch page reads keep later sources, dates, and individual failures', async ({ authenticatedPage: page }) => {
  await page.route('**/api/agents?sessionId=sess-1', route => json(route, 200, {
    agents: [{ id: 'page-reader', role: 'research', sessionId: 'sess-1', status: 'completed',
      createdAt: '2026-12-24T10:00:00Z', durationMs: 1800, model: 'test-model' }],
  }));
  await page.route('**/api/agents/page-reader/events?**', route => json(route, 200, {
    events: [{
      seq: 1,
      type: 'action',
      data: {
        type: 'tool_call_complete',
        toolCallId: 'read-batch',
        name: 'websearch__fetch_page',
        title: 'Used fetch_page',
        status: 'ok',
        result: {
          kind: 'text',
          text: '{"pages":[{"url":"https://example.test/archive","text":"Beginning of body',
          truncated: true,
          webSources: {
            kind: 'pages',
            rows: [
              { source: 1, url: 'https://example.test/archive' },
              { source: 2, title: 'Release notes', url: 'http://example.test/news', publishedAt: '2026-12-24', warning: 'Excerpt only' },
              { source: 3, error: 'HTTP 404' },
            ],
          },
        },
      },
    }],
    nextCursor: 1,
    hasMore: false,
  }));
  await page.goto('/chat?session=sess-1');
  const dialog = await openChatTool(page, 'Activity');
  const activity = dialog.getByRole('region', { name: 'Agent activity' });
  await activity.locator('summary').filter({ hasText: 'research' }).click();
  await activity.getByRole('button', { name: 'Used fetch_page', exact: true }).click();
  const reads = activity.getByRole('region', { name: 'Page reads' });
  await expect(reads.getByRole('link', { name: 'Release notes' })).toHaveAttribute('href', 'http://example.test/news');
  await expect(reads.locator('time')).toHaveAttribute('datetime', '2026-12-24');
  await expect(reads.getByText('Warning · Excerpt only')).toBeVisible();
  await expect(reads.getByText('Source 3')).toBeVisible();
  await expect(reads.getByText('Read failed · HTTP 404')).toBeVisible();
  await expect(activity.locator('pre')).toContainText('Beginning of body');
});
