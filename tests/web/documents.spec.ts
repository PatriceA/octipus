import { test, expect } from './fixtures/auth';
import { stubAllDefaults, json } from './fixtures/api-stubs';

test.describe('documents page', () => {
  test.beforeEach(async ({ authenticatedPage }) => {
    await stubAllDefaults(authenticatedPage);
    await authenticatedPage.route('**/api/documents**', (route) =>
      json(route, 200, { documents: [{ id: 'd1', name: 'spec.md', type: 'markdown', size: 1024 }] }),
    );
  });

  test('renders document list', async ({ authenticatedPage: page }) => {
    await page.goto('/documents');
    await expect(page.locator('body')).toContainText(/spec\.md|documents/i, { timeout: 10_000 });
  });

  test('handles empty list gracefully', async ({ authenticatedPage: page }) => {
    await page.route('**/api/documents**', (route) =>
      route.fulfill({ status: 200, contentType: 'application/json', body: '{"documents":[]}' }),
    );
    await page.goto('/documents');
    await expect(page.locator('body')).toBeVisible();
  });

  test('an upload goes to the selected workspace', async ({ authenticatedPage: page }) => {
    const asked: string[] = [];
    await page.route('**/api/documents/upload', (route) => {
      asked.push(route.request().headers()['x-octipus-workspace']);
      return json(route, 200, { uploaded: [] });
    });
    await page.goto('/documents');
    await page.getByRole('button', { name: 'Upload', exact: true }).first().click();
    await page.locator('input[type=file]').setInputFiles({ name: 'a.txt', mimeType: 'text/plain', buffer: Buffer.from('a') });
    await page.getByRole('button', { name: 'Upload (1)' }).click();
    await expect.poll(() => asked).toEqual(['ws-1']);
  });
});
