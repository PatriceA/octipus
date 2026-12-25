import AxeBuilder from '@axe-core/playwright';
import { json, selectChatSession } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';

for (const form of ['path', 'absolute-url', 'file-url']) {
  test(`chat ${form} file links open authenticated session preview`, async ({ authenticatedPage: page }) => {
    const path = '/home/patrice/Fintus git/ssp-composer-java/.verify/demo-shared-runtime.log';
    const origin = String(test.info().project.use.baseURL);
    const href = form === 'path' ? path : form === 'file-url' ? `file://${encodeURI(path)}` : `${origin}${encodeURI(path)}`;
    await page.route('**/api/sessions/*/messages**', route => json(route, 200, { messages: [{ id: 'local-file-link', role: 'assistant', content: `[Demo log](<${href}>)\n\n[Agent](/agents/31b261cf)\n\n[External](https://example.com/home/report.log)`, createdAt: '2026-11-01T10:00:00Z' }] }));
    await page.route('**/api/sessions/sess-1/files/access?*', route => json(route, 200, {
      readable: new URL(route.request().url()).searchParams.get('path') === path,
    }));
    let requested: string | null = null;
    await page.route('**/api/sessions/sess-1/files?*', route => {
      const query = new URL(route.request().url()).searchParams;
      requested = query.get('path');
      return json(route, 200, { type: 'text', path, content: 'synthetic demo evidence', version: 'test-version', size: 23, modifiedAt: '2026-11-01T10:00:00Z' });
    });
    await page.goto('/chat'); await selectChatSession(page, 'sess-1');
    await expect(page.getByRole('link', { name: 'Agent', exact: true })).toHaveAttribute('href', '/agents/31b261cf');
    await expect(page.getByRole('link', { name: 'External', exact: true })).toHaveAttribute('href', 'https://example.com/home/report.log');
    await page.getByRole('button', { name: 'Demo log', exact: true }).click();
    await expect(page.locator('.workspace-file-view .cm-content')).toContainText('synthetic demo evidence');
    expect(requested).toBe(path); expect(new URL(page.url()).pathname).toBe('/chat');
  });
}

for (const theme of ['light', 'dark']) {
  test(`${theme} chat code and file diffs have readable contrast`, async ({ authenticatedPage: page }) => {
    await page.addInitScript(theme => localStorage.setItem('octipus-theme', theme), theme);
    await page.emulateMedia({ reducedMotion: 'reduce' });
    const path = '/home/patrice/demo.txt';
    await page.route('**/api/sessions/sess-1/messages**', route => json(route, 200, { messages: [{
      id: 'contrast-fixture', role: 'assistant', createdAt: '2026-12-24T10:00:00Z',
      content: ['Run `status` to check.', '', '```sh', 'status --verbose', '```', '', `[Open demo](<${path}>)`].join('\n'),
    }] }));
    await page.route('**/api/sessions/sess-1/files/access?*', route => json(route, 200, {
      readable: new URL(route.request().url()).searchParams.get('path') === path,
    }));
    await page.route('**/api/sessions/sess-1/files?*', route => json(route, 200, {
      type: 'text', path, content: 'context line\nold line\nlast line', version: 'v1',
    }));
    async function checkContrast(selector: string) {
      const result = await new AxeBuilder({ page }).include(selector).withRules(['color-contrast']).analyze();
      expect(result.violations.flatMap(rule => rule.nodes.map(node => node.failureSummary))).toEqual([]);
    }

    await page.goto('/chat?session=sess-1');
    await expect(page.locator('html')).toHaveCSS('color-scheme', theme);
    await expect(page.getByRole('button', { name: 'Copy code' })).toBeVisible();
    await checkContrast('[data-testid="assistant-message-body"]');

    await page.getByRole('button', { name: 'Open demo' }).click();
    const file = page.locator('.workspace-file-view');
    await file.getByRole('button', { name: 'Edit', exact: true }).click();
    await file.locator('.cm-content').fill('context line\nnew line\nlast line');
    await file.getByRole('button', { name: 'Diff', exact: true }).click();
    await expect(file.getByText('context line', { exact: false })).toBeVisible();
    await expect(file.getByText('old line', { exact: false })).toBeVisible();
    await expect(file.getByText('new line', { exact: false })).toBeVisible();
    await checkContrast('.workspace-file-view pre');
  });
}

test('a session report opens and links into a private pilot home stay plain text', async ({ authenticatedPage: page }) => {
  const name = 'eval-2026-12-25T19-45-12.json';
  const share = `/home/patrice/session/reports/${name}`;
  const source = `/home/octifit/results/${name}`;
  const adjacent = '/home/octifit/results/other.json';
  const report = '{"suite":"qwen4-baseline","passed":12}';
  await page.route('**/api/sessions/sess-1/messages**', route => json(route, 200, { messages: [{
    id: 'report-share', role: 'assistant', createdAt: '2026-12-25T19:46:00Z',
    content: `[Shared report](<${share}>) · [Pilot original](<${source}>) · [Another pilot file](<${adjacent}>)`,
  }] }));
  let shareChecks = 0;
  await page.route('**/api/sessions/sess-1/files/access?*', route => {
    const readable = new URL(route.request().url()).searchParams.get('path') === share;
    if (readable && ++shareChecks === 1) {
      return route.fulfill({ status: 429, headers: { 'Retry-After': '1' }, json: { error: 'Too many requests' } });
    }
    return json(route, 200, { readable });
  });
  const opened: string[] = [];
  await page.route('**/api/sessions/sess-1/files?*', route => {
    const query = new URL(route.request().url()).searchParams;
    const path = query.get('path') ?? '';
    opened.push(path);
    if (path !== share) return json(route, 403, { error: 'Permission denied' });
    return json(route, 200, { type: 'text', path, content: report, version: 'report-v1' });
  });

  await page.goto('/chat?session=sess-1');
  const timeline = page.getByTestId('chat-timeline');
  await expect(timeline.getByText('Pilot original (unavailable in this session)', { exact: true })).toBeVisible();
  await expect(timeline.getByText('Another pilot file (unavailable in this session)', { exact: true })).toBeVisible();
  await expect(timeline.getByRole('button', { name: /Pilot original|Another pilot file/ })).toHaveCount(0);
  await timeline.getByRole('button', { name: 'Shared report', exact: true }).click();
  await expect(page.locator('.workspace-file-view .cm-content')).toHaveText(report);
  expect(shareChecks).toBe(2);
  expect(opened).toEqual([share]);
});
