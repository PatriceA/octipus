import AxeBuilder from '@axe-core/playwright';
import { json } from './fixtures/api-stubs';
import { expect, STUB_USER, test } from './fixtures/auth';

test('finds Internet & browser settings and refreshes saved results only on request', async ({ authenticatedPage: page }) => {
  const checkedAt = '2026-12-24T10:00:00.000Z';
  let probes = 0;
  await page.route('**/api/capabilities', route => json(route, 200, [
    { toolId: 'websearch', available: true, degraded: false, reason: probes ? null : 'Mwmbl. Run capability checks to test a live query.', checkedAt },
    { toolId: 'browser', available: probes > 0, degraded: false, reason: probes ? null : 'Chrome or Chromium was not found.', checkedAt },
  ]));
  await page.route('**/api/capabilities/probe', route => {
    expect(route.request().method()).toBe('POST');
    probes += 1;
    return json(route, 200, { count: 2, available: 2 });
  });

  await page.goto('/settings');
  await page.getByRole('searchbox', { name: 'Find a setting' }).fill('Chromium');
  await page.getByRole('link', { name: /^Internet & browser/ }).click();
  await expect(page.getByRole('heading', { name: 'Internet & browser', exact: true })).toBeVisible();
  const checks = page.getByRole('region', { name: 'Installation checks' });
  await expect(checks.getByText('Chrome or Chromium was not found.')).toBeVisible();
  await expect(checks.getByText('Untested', { exact: true })).toBeVisible();
  await expect(checks.getByText('Unavailable', { exact: true })).toBeVisible();
  await expect(page.getByText('SEARXNG_URL', { exact: true })).toBeVisible();
  await expect(page.getByText('OCTIPUS_CHROMIUM_PATH', { exact: true })).toBeVisible();
  await expect(page.getByText('The Octipus Docker image includes Chromium for the server browser.')).toBeVisible();
  const probe = checks.getByRole('button', { name: 'Run capability checks' });
  await expect(probe).toHaveAccessibleDescription(/Rust programming language documentation.*Mwmbl/);
  expect(probes).toBe(0);
  await probe.press('Enter');
  await expect(checks.getByRole('status')).toHaveText('Capability checks updated.');
  await expect(checks.getByText('Available', { exact: true })).toHaveCount(2);
  expect(probes).toBe(1);
  const audit = await new AxeBuilder({ page }).include('.settings-detail').analyze();
  expect(audit.violations).toEqual([]);
});

test('reports failed checks without reporting an unavailable browser', async ({ authenticatedPage: page }) => {
  await page.route('**/api/capabilities', route => json(route, 503, { error: 'Service unavailable' }));
  await page.route('**/api/capabilities/probe', route => json(route, 503, { error: 'Service unavailable' }));

  await page.goto('/settings?tab=internet-browser');
  const checks = page.getByRole('region', { name: 'Installation checks' });
  await expect(checks.getByRole('alert')).toContainText('Could not load saved capability checks.');
  await expect(checks.getByText('No result', { exact: true })).toHaveCount(2);
  await checks.getByRole('button', { name: 'Run capability checks' }).click();
  await expect(checks.getByRole('alert')).toContainText('Could not refresh capability checks.');
});

test('gives members setup guidance without requesting administrator checks', async ({ authenticatedPage: page }) => {
  await page.route('**/api/auth/me', route => json(route, 200, { ...STUB_USER, isAdmin: false }));
  const requests: string[] = [];
  await page.route('**/api/capabilities**', route => {
    requests.push(route.request().method());
    return json(route, 403, { error: 'Forbidden' });
  });

  await page.goto('/settings?tab=internet-browser');
  await expect(page.getByRole('heading', { name: 'Search and read public pages' })).toBeVisible();
  await expect(page.getByRole('link', { name: 'Browser extension setup guide' })).toBeVisible();
  await expect(page.getByRole('link', { name: 'Manage API tokens' })).toHaveAttribute('href', '/settings?tab=api-tokens');
  await expect(page.getByRole('button', { name: 'Run capability checks' })).toHaveCount(0);
  expect(requests).toEqual([]);
});
