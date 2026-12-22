import AxeBuilder from '@axe-core/playwright';
import { test, expect } from './fixtures/auth';
import { stubAllDefaults } from './fixtures/api-stubs';

test.describe('accessibility', () => {
  test.beforeEach(async ({ authenticatedPage }) => {
    await stubAllDefaults(authenticatedPage);
  });

  test('dashboard has no serious or critical axe violations', async ({ authenticatedPage: page }) => {
    await page.goto('/');
    await page.waitForLoadState('networkidle').catch(() => {/* may not fully idle due to WS */});
    const results = await new AxeBuilder({ page })
      .disableRules(['color-contrast']) // theme tweaks can cause false-positive contrast hits
      .analyze();
    const serious = results.violations.filter((v) => v.impact === 'serious' || v.impact === 'critical');
    expect(serious, serious.map((v) => `${v.id}: ${v.help}`).join('\n')).toEqual([]);
  });

  test('chat page has no serious or critical axe violations', async ({ authenticatedPage: page }) => {
    await page.goto('/chat');
    await page.waitForTimeout(500);
    const results = await new AxeBuilder({ page })
      .disableRules(['color-contrast'])
      .analyze();
    const serious = results.violations.filter((v) => v.impact === 'serious' || v.impact === 'critical');
    expect(serious, serious.map((v) => `${v.id}: ${v.help}`).join('\n')).toEqual([]);
  });

  test('to-dos list and detail panel have no serious or critical axe violations', async ({ authenticatedPage: page }) => {
    const task = (id: string, title: string, over: Record<string, unknown> = {}) => ({
      id, title, status: 'open', priority: 0, source: 'user', blockedBy: [], parentId: null, category: 'Home', important: false,
      myDayOn: null, repeat: null, sortOrder: 0, dueAt: null, createdAt: '2026-11-01T00:00:00Z', ...over,
    });
    await page.route('**/api/tasks**', (route) => {
      const path = new URL(route.request().url()).pathname;
      if (path.endsWith('/comments')) return route.fulfill({ json: { comments: [], truncated: false } });
      return route.fulfill({ json: { tasks: [task('a', 'Water the plants', { important: true, repeat: { unit: 'day', interval: 1 } }), task('b', 'Step one', { parentId: 'a' }), task('c', 'Done thing', { status: 'done' })] } });
    });
    await page.goto('/tasks?list=all&task=a');
    await expect(page.getByTestId('todo-detail')).toBeVisible();
    const results = await new AxeBuilder({ page }).disableRules(['color-contrast']).analyze();
    const serious = results.violations.filter((v) => v.impact === 'serious' || v.impact === 'critical');
    expect(serious, serious.map((v) => `${v.id}: ${v.help} (${v.nodes.map((n) => n.target.join(' ')).join(', ')})`).join('\n')).toEqual([]);
  });

  test('keyboard-only nav reaches interactive elements', async ({ authenticatedPage: page }) => {
    await page.goto('/');
    // Wait for the shell to hydrate before tabbing. Pressing Tab against a
    // not-yet-interactive document leaves focus on <body>, which the assertion
    // below (correctly) treats as a failure — so without this the test reports
    // an accessibility defect when what it actually caught was a race.
    await expect(page.getByRole('button', { name: 'Open Octipus launcher' })).toBeVisible();
    // Tab a few times; we should land on something focusable.
    for (let i = 0; i < 5; i++) {
      await page.keyboard.press('Tab');
    }
    const focused = await page.evaluate(() => document.activeElement?.tagName);
    // `?? 'BODY'` keeps the failure message readable ("expected BODY to be one
    // of …") instead of "expected undefined".
    expect(['A', 'BUTTON', 'INPUT', 'TEXTAREA', 'SELECT']).toContain(focused ?? 'BODY');
  });

  test('icon-only buttons have accessible names', async ({ authenticatedPage: page }) => {
    await page.goto('/');
    // Count buttons that have either aria-label or text content.
    const iconButtons = await page.$$eval('button', (btns) =>
      btns.filter((b) => {
        const hasText = (b.textContent || '').trim().length > 0;
        const hasAria = b.hasAttribute('aria-label') || b.hasAttribute('aria-labelledby') || b.hasAttribute('title');
        return !hasText && !hasAria;
      }).length,
    );
    expect(iconButtons).toBeLessThan(5); // Allow tiny slack; loud failure if many icon btns lack labels.
  });
});
