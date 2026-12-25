import AxeBuilder from '@axe-core/playwright';
import { json, selectChatSession } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';

for (const form of ['path', 'absolute-url', 'file-url']) {
  test(`chat ${form} file links open authenticated session preview`, async ({ authenticatedPage: page }) => {
    const path = '/home/patrice/Fintus git/ssp-composer-java/.verify/demo-shared-runtime.log';
    const origin = String(test.info().project.use.baseURL);
    const href = form === 'path' ? path : form === 'file-url' ? `file://${encodeURI(path)}` : `${origin}${encodeURI(path)}`;
    await page.route('**/api/sessions/*/messages**', route => json(route, 200, { messages: [{ id: 'local-file-link', role: 'assistant', content: `[Demo log](<${href}>)\n\n[Agent](/agents/31b261cf)\n\n[External](https://example.com/home/report.log)`, createdAt: '2026-11-01T10:00:00Z' }] }));
    let requested: string | null = null;
    await page.route('**/api/sessions/sess-1/files?*', route => {
      requested = new URL(route.request().url()).searchParams.get('path');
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
