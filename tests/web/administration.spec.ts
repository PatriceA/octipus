import AxeBuilder from '@axe-core/playwright';
import { expect, test, STUB_USER } from './fixtures/auth';
import { json } from './fixtures/api-stubs';

for (const theme of ['light', 'dark']) {
  test(`Administration is a distinct workspace with readable ${theme} styling`, async ({ authenticatedPage: page }) => {
    await page.addInitScript(theme => localStorage.setItem('octipus-theme', theme), theme);
    await page.route('**/api/admin/users', route => json(route, 200, { users: [
      { id: STUB_USER.id, username: 'Operator', email: 'operator@example.test', isAdmin: true, isActive: true, installModels: true, totpEnabled: true, createdAt: '2026-11-01T12:00:00Z', lastLoginAt: null },
      { id: 'alex', username: 'Alex', email: 'alex@example.test', isAdmin: false, isActive: true, installModels: false, totpEnabled: false, createdAt: '2026-11-01T12:00:00Z', lastLoginAt: null },
    ] }));
    await page.goto('/settings');
    await page.locator('.settings-workspace').getByRole('link', { name: 'Administration', exact: true }).click();
    await expect(page).toHaveURL(/\/admin$/);
    const admin = page.locator('.admin-workspace');
    await expect(admin.getByRole('heading', { name: 'Administration', exact: true })).toBeVisible();
    const categories = admin.getByRole('navigation', { name: 'Categories' });
    await expect(categories.getByRole('link')).toHaveCount(5);
    await categories.getByRole('link', { name: /^People & access/ }).click();
    const people = admin.getByRole('region', { name: 'People & access' });
    await people.getByRole('link', { name: /^Users/ }).click();
    await expect(page).toHaveURL(/\/admin\/users$/);
    await expect.poll(() => page.locator('tbody tr').last().evaluate(el => getComputedStyle(el).opacity)).toBe('1');
    const font = await page.locator('.admin-workspace').evaluate(el => getComputedStyle(el).fontFamily);
    expect(font).not.toMatch(/mono/i);
    const axe = await new AxeBuilder({ page }).include('.admin-workspace').withTags(['wcag2a', 'wcag2aa']).analyze();
    expect(axe.violations).toEqual([]);
    await admin.getByRole('link', { name: 'People & access', exact: true }).click();
    await expect(page.getByRole('heading', { name: 'People & access', exact: true })).toBeVisible();
    await page.screenshot({ path: `/tmp/octipus-administration-${theme}.png`, fullPage: true });
    await page.setViewportSize({ width: 390, height: 844 });
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
    await people.getByRole('link', { name: /^Users/ }).click();
    await expect(page.getByRole('heading', { name: 'Users', exact: true })).toBeVisible();
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
    await expect.poll(() => page.locator('tbody tr').last().evaluate(el => getComputedStyle(el).opacity)).toBe('1');
    const table = admin.getByRole('table', { name: 'Users', exact: true });
    const alex = table.getByRole('row', { name: /Alex/ });
    await expect(alex.getByRole('button', { name: 'Grant admin', exact: true })).toBeVisible();
    await expect(alex.getByRole('button', { name: 'Act as', exact: true })).toBeVisible();
    expect(await table.evaluate(el => el.parentElement!.scrollWidth <= el.parentElement!.clientWidth)).toBe(true);
    await admin.getByRole('button', { name: 'New user', exact: true }).click();
    await expect(admin.getByRole('textbox', { name: 'Username', exact: true })).toBeVisible();
    await admin.getByRole('button', { name: 'Cancel', exact: true }).click();
    await page.screenshot({ path: `/tmp/octipus-admin-users-mobile-${theme}.png`, fullPage: true });
  });
}

test('the narrow audit log keeps filters and long entry details within the record', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  const context = 'record-'.repeat(35);
  await page.route('**/api/admin/audit?**', route => {
    const action = new URL(route.request().url()).searchParams.get('action');
    return json(route, 200, { entries: action === 'permission_granted' ? [] : [{
      id: 'audit-1', action: 'user_created', userId: STUB_USER.id, resourceType: 'user',
      resourceId: 'target-user', details: { context }, ipAddress: null, createdAt: '2026-11-01T12:00:00Z',
    }] });
  });
  await page.goto('/admin/audit');
  const log = page.getByRole('table', { name: 'Audit log', exact: true });
  const row = log.getByRole('row', { name: /user_created/ });
  await expect(row.getByText('View details')).toBeVisible();
  await row.getByText('View details').click();
  await expect(row.getByText(context, { exact: false })).toBeVisible();
  expect(await log.evaluate(el => el.parentElement!.scrollWidth <= el.parentElement!.clientWidth)).toBe(true);
  await page.getByRole('textbox', { name: 'Action', exact: true }).fill('permission_granted');
  await expect(log.getByText('No matching entries')).toBeVisible();
  await expect(row).toHaveCount(0);
});

test('Administration search finds nested sections and retains the parent group', async ({ authenticatedPage: page }) => {
  await page.goto('/admin');
  const admin = page.locator('.admin-workspace');
  await admin.getByRole('searchbox').fill('sso');
  await admin.getByRole('link', { name: /^Single sign-on/ }).click();
  await expect(page).toHaveURL(/\/admin\/orgs\/sso$/);
  await admin.getByRole('link', { name: 'People & access', exact: true }).click();
  await expect(page).toHaveURL(/\/admin\?group=people$/);
});

test('non-admins have no Administration entry and cannot open its workspace', async ({ authenticatedPage: page }) => {
  await page.route('**/api/auth/me', route => json(route, 200, { ...STUB_USER, isAdmin: false }));
  const adminReads: string[] = [];
  page.on('request', request => { if (new URL(request.url()).pathname.startsWith('/api/admin/')) adminReads.push(request.url()); });
  await page.goto('/admin/users');
  await expect(page).toHaveURL(/\/$/);
  await expect(page.getByRole('link', { name: 'Administration', exact: true })).toHaveCount(0);
  expect(adminReads).toEqual([]);
  await page.goto('/settings');
  await expect(page.locator('.settings-workspace').getByRole('link', { name: 'Administration', exact: true })).toHaveCount(0);
});
