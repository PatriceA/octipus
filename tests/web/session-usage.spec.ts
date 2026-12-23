import type { Page, Route } from '@playwright/test';
import { json } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';

const stats = {
  requestCount: 620,
  totalCost: 0.125,
  totalInputTokens: 2_400_800_000,
  totalOutputTokens: 22_800,
  cacheReadTokens: 1_000_000_000,
};

async function openUsage(page: Page) {
  await page.getByRole('button', { name: 'Session tools', exact: true }).click();
  const dialog = page.getByRole('dialog', { name: 'Session tools' });
  await dialog.getByRole('button', { name: 'Usage', exact: true }).click();
  return dialog.getByTestId('session-usage');
}

test('session usage loads on demand and keeps the last totals during failed refreshes', async ({ authenticatedPage: page }) => {
  await page.clock.install();
  await stubGateway(page);
  let requests = 0;
  let swarmRequests = 0;
  let pending: Route | undefined;
  await page.route('**/api/swarm/nodes?*', route => {
    swarmRequests++;
    return json(route, 200, { nodes: [] });
  });
  await page.route('**/api/models/usage/session/*', route => {
    requests++;
    if (requests === 2) { pending = route; return; }
    return json(route, 500, { error: 'Usage temporarily unavailable' });
  });
  await page.goto('/chat?session=sess-1');
  await expect(page.getByRole('button', { name: 'Session tools', exact: true })).toBeVisible();
  expect(requests).toBe(0);
  await expect(page.getByTestId('session-usage')).toHaveCount(0);
  const usage = await openUsage(page);
  await expect(usage).toContainText('Session usage unavailable');

  await page.clock.fastForward(15_001);
  await expect.poll(() => requests).toBe(2);
  await expect(usage).toContainText('Session usage unavailable');
  await expect(usage.getByRole('button', { name: 'Retrying…' })).toBeDisabled();

  await json(pending!, 200, { stats });
  await expect(usage.getByText('2,400,822,800', { exact: true })).toBeVisible();
  await expect(usage.getByText('620', { exact: true })).toBeVisible();
  await expect(usage.getByText('$0.125', { exact: true })).toBeVisible();
  await page.clock.fastForward(15_001);
  await expect(usage).toContainText('Update unavailable. Showing the last recorded usage.');
  await expect(usage.getByText('2,400,822,800', { exact: true })).toBeVisible();
  expect(swarmRequests).toBe(0);
});

test('missing usage and cost are visible without widening a phone conversation', async ({ authenticatedPage: page }) => {
  await page.route('**/api/models/usage/session/*', route => json(route, 200, {
    stats: { ...stats, unknownUsageRequests: 4, unknownCostRequests: 620, cacheCreationTokens: 987_654_321 },
  }));
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto('/chat?session=sess-1');
  const usage = await openUsage(page);
  await expect(usage.getByText('Missing token usage on 4 model requests.')).toBeVisible();
  await expect(usage.getByText('Missing cost on 620 model requests.')).toBeVisible();
  await expect(usage.getByText('Unavailable', { exact: true })).toBeVisible();
  await expect(usage.getByRole('heading', { name: 'Token breakdown' })).toBeVisible();
  await expect(usage.getByText('987,654,321', { exact: true })).toBeVisible();
  expect(await usage.evaluate(panel => panel.scrollWidth <= panel.clientWidth)).toBe(true);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
});
