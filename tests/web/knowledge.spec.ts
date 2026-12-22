import { test, expect } from './fixtures/auth';
import { stubAllDefaults, stubKnowledge } from './fixtures/api-stubs';

test.describe('knowledge page', () => {
  test('loads and shows document list', async ({ authenticatedPage: page }) => {
    await stubAllDefaults(page);
    await page.goto('/knowledge');
    await expect(page.locator('body')).toContainText(/readme|documents|knowledge/i, { timeout: 10_000 });
  });

  test('readiness banner appears when /ready returns 503', async ({ authenticatedPage: page }) => {
    await stubAllDefaults(page);
    await stubKnowledge(page, { ready: false });
    await page.goto('/knowledge');
    // Expect some banner text indicating the KB is initializing / not ready.
    await expect(page.locator('body')).toContainText(/initializing|not ready|preparing|503/i, { timeout: 10_000 });
  });

  test('search with no results shows empty state', async ({ authenticatedPage: page }) => {
    await stubAllDefaults(page);
    await page.goto('/knowledge');
    const searchBox = page.getByRole('textbox', { name: 'Search knowledge base' });
    await searchBox.fill('nomatch');
    await searchBox.press('Enter');
    await expect(page.getByText('no results found', { exact: true })).toBeVisible();
  });

  test('search and filters fit a narrow window', async ({ authenticatedPage: page }) => {
    await page.setViewportSize({ width: 390, height: 840 });
    await page.goto('/knowledge');
    const search = page.getByRole('textbox', { name: 'Search knowledge base' });
    await search.fill('hello');
    await page.getByRole('combobox', { name: 'Source type' }).selectOption('code');
    await expect(search).toHaveValue('hello');
    expect((await search.boundingBox())!.width).toBeGreaterThan(180);
    const pane = page.getByRole('main', { name: 'Page content' });
    expect(await pane.evaluate(el => el.scrollWidth <= el.clientWidth + 1)).toBe(true);
  });
});
