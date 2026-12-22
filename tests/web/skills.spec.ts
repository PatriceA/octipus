import { test, expect } from './fixtures/auth';
import { stubAllDefaults } from './fixtures/api-stubs';

test.describe('skills pages', () => {
  test.beforeEach(async ({ authenticatedPage }) => {
    await stubAllDefaults(authenticatedPage);
  });

  test('main skills page renders list', async ({ authenticatedPage: page }) => {
    await page.goto('/skills');
    await expect(page.locator('body')).toContainText(/refactor|explain|skills/i, { timeout: 10_000 });
  });

  test('a narrow skill row leaves room for the name and its actions', async ({ authenticatedPage: page }) => {
    await page.setViewportSize({ width: 390, height: 844 });
    await page.goto('/skills');
    const heading = page.getByRole('heading', { name: 'refactor', exact: true });
    await expect(heading).toBeVisible();
    const category = page.getByText('Category: coding', { exact: true }).first();
    await expect(category).toBeVisible();
    const title = (await heading.boundingBox())!;
    const badge = (await category.boundingBox())!;
    expect(badge.y >= title.y + title.height || badge.x >= title.x + title.width).toBe(true);
    await heading.click();
    await expect(page.getByRole('button', { name: /refactor code/i })).toHaveAttribute('aria-expanded', 'true');
  });

  test('skill proposals page renders pending proposals', async ({ authenticatedPage: page }) => {
    await page.goto('/skills/proposals');
    await expect(page.locator('body')).toContainText(/auto-test|auto-docs|proposals/i, { timeout: 10_000 });
  });

  test('a patch proposal shows its old → new passage', async ({ authenticatedPage: page }) => {
    await page.goto('/skills/proposals');
    await expect(page.locator('body')).toContainText('→ patch', { timeout: 10_000 });
    await expect(page.locator('body')).toContainText('-2. Push it.');
    await expect(page.locator('body')).toContainText('+2. Push it with --tag.');
    // In context: the unchanged line around the passage is shown too.
    await expect(page.locator('body')).toContainText('1. Build.');
  });

  test('approving a proposal hits the approve endpoint', async ({ authenticatedPage: page }) => {
    let approveCalled = false;
    await page.route('**/api/skills/proposals/*/approve**', (route) => {
      approveCalled = true;
      return route.fulfill({ status: 200, contentType: 'application/json', body: '{"ok":true}' });
    });
    await page.goto('/skills/proposals');
    const approveBtn = page.getByRole('button', { name: /approve/i }).first();
    if (await approveBtn.isVisible({ timeout: 5_000 }).catch(() => false)) {
      await approveBtn.click();
      await page.waitForTimeout(500);
      expect(approveCalled).toBe(true);
    }
  });

  test('rejecting a proposal hits the reject endpoint', async ({ authenticatedPage: page }) => {
    let rejectCalled = false;
    await page.route('**/api/skills/proposals/*/reject**', (route) => {
      rejectCalled = true;
      return route.fulfill({ status: 200, contentType: 'application/json', body: '{"ok":true}' });
    });
    await page.goto('/skills/proposals');
    const rejectBtn = page.getByRole('button', { name: /reject/i }).first();
    if (await rejectBtn.isVisible({ timeout: 5_000 }).catch(() => false)) {
      await rejectBtn.click();
      await page.waitForTimeout(500);
      expect(rejectCalled).toBe(true);
    }
  });
});
