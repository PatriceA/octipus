import type { Route } from '@playwright/test';
import { test, expect } from './fixtures/auth';
import { json, stubAllDefaults } from './fixtures/api-stubs';

/**
 * Group channels in the web UI, every /api call stubbed:
 *   - Settings → Connections → Channels: the owner's enrolments, remove one (no workspace picker);
 *   - Administration → Connections → Group channels: every enrolment with owner, paused state, revoke,
 *     and a channel's spend budget.
 *
 * Screenshots go to $GROUP_CHANNEL_SHOTS when set.
 */

const SHOTS = process.env.GROUP_CHANNEL_SHOTS;

const row = (over: Record<string, unknown>) => ({
  channelType: 'slack', label: null, ownerUserId: 'e2e-user-id', ownerName: 'e2etest', ownerActive: true,
  mode: 'mention', quietHoursStart: null, quietHoursEnd: null, timezone: 'UTC', maxUnpromptedPerDay: 8, minMinutesBetween: 60,
  lastUnpromptedAt: null, feedback: { up: 0, down: 0 },
  createdAt: '2026-10-01T09:00:00Z', updatedAt: '2026-10-01T09:00:00Z',
  ...over,
});

test.describe('group channels', () => {
  test('owner sees their enrolments and removes one', async ({ authenticatedPage: page }) => {
    let mine = [
      row({ id: 'g-release', channelId: 'C0RELEASE', label: '#release' }),
      row({ id: 'g-ops', channelId: 'C0OPS' }),
    ];
    const calls: Array<{ method: string; path: string; body?: unknown }> = [];
    await stubAllDefaults(page);
    await page.route(/\/api\/me\/group-channels/, async (route: Route) => {
      const req = route.request();
      const path = new URL(req.url()).pathname;
      const body = req.postDataJSON?.() ?? undefined;
      calls.push({ method: req.method(), path, body });
      const id = path.split('/').pop();
      if (req.method() === 'GET') return json(route, 200, { groupChannels: mine });
      if (req.method() === 'DELETE') {
        mine = mine.filter((g) => g.id !== id);
        return json(route, 200, { deleted: true });
      }
      return json(route, 404, { error: 'unexpected' });
    });

    await page.goto('/settings');
    const settings = page.locator('.settings-workspace');
    await settings.getByRole('link', { name: /^Connections/ }).click();
    await settings.getByRole('link', { name: /^Channels/ }).click();
    await expect(page).toHaveURL(/\/settings\?tab=channels$/);
    await expect(page.getByRole('heading', { name: 'Group channels' })).toBeVisible();
    await expect(page.getByText('#release')).toBeVisible();
    await expect(page.getByText('C0OPS')).toBeVisible();
    if (SHOTS) await page.screenshot({ path: `${SHOTS}/settings-group-channels.png`, fullPage: true });

    // No workspace to pick: the only control per channel is its mode.
    await expect(page.getByRole('combobox', { name: 'Mode' })).toHaveCount(2);
    await expect(page.getByRole('combobox', { name: /workspace/i })).toHaveCount(0);

    page.once('dialog', (d) => d.accept());
    await page.getByRole('button', { name: 'Remove from C0OPS' }).click();
    await expect(page.getByText('C0OPS')).toHaveCount(0);
    expect(calls.some((c) => c.method === 'DELETE' && c.path === '/api/me/group-channels/g-ops')).toBe(true);
  });

  test('owner switches a channel to listen mode with quiet hours', async ({ authenticatedPage: page }) => {
    let mine = [row({ id: 'g-release', channelId: 'C0RELEASE', label: '#release' })];
    const patches: unknown[] = [];
    await stubAllDefaults(page);
    await page.route(/\/api\/me\/group-channels/, async (route: Route) => {
      const req = route.request();
      if (req.method() === 'GET') return json(route, 200, { groupChannels: mine });
      if (req.method() === 'PATCH') {
        const body = req.postDataJSON() as Record<string, unknown>;
        patches.push(body);
        mine = mine.map((g) => ({ ...g, ...body }));
        return json(route, 200, { groupChannel: mine[0] });
      }
      return json(route, 404, { error: 'unexpected' });
    });

    await page.goto('/settings?tab=channels');
    const form = page.getByRole('form', { name: 'Mode for #release' });
    await expect(form.getByLabel('Quiet hours start')).toHaveCount(0); // mention mode: nothing else to set
    await form.getByRole('combobox', { name: 'Mode' }).selectOption('listen');
    await form.getByLabel('Quiet hours start').fill('20');
    await expect(form.getByText('Set both quiet-hour bounds, or neither.')).toBeVisible();
    await form.getByLabel('Quiet hours end').fill('8');
    await form.getByLabel('Time zone').fill('Europe/Berlin');
    await form.getByRole('button', { name: 'Save' }).click();
    await expect.poll(() => patches.length).toBe(1);
    expect(patches[0]).toEqual({
      mode: 'listen', quietHoursStart: 20, quietHoursEnd: 8, timezone: 'Europe/Berlin', maxUnpromptedPerDay: 8, minMinutesBetween: 60,
    });
    await expect(form.getByRole('button', { name: 'Save' })).toHaveCount(0);
    if (SHOTS) await page.screenshot({ path: `${SHOTS}/settings-group-channel-listen.png`, fullPage: true });
  });

  test('empty state explains how to enrol', async ({ authenticatedPage: page }) => {
    await stubAllDefaults(page);
    await page.route('**/api/me/group-channels', (route) => json(route, 200, { groupChannels: [] }));
    await page.goto('/settings?tab=channels');
    await expect(page.getByText('no group channels enrolled')).toBeVisible();
    await expect(page.getByText('@Octipus join')).toBeVisible();
  });

  test('admin sees every enrolment, a paused one, and revokes', async ({ authenticatedPage: page }) => {
    let all = [
      row({ id: 'g-release', channelId: 'C0RELEASE', label: '#release', ownerName: 'anna', mode: 'listen', feedback: { up: 3, down: 1 } }),
      row({ id: 'g-old', channelId: 'C0OLD', label: '#legacy', ownerName: 'carol', ownerActive: false }),
    ];
    await stubAllDefaults(page);
    await page.route(/\/api\/admin\/group-channels/, async (route: Route) => {
      const req = route.request();
      const id = new URL(req.url()).pathname.split('/').pop();
      if (req.method() === 'GET') return json(route, 200, { groupChannels: all });
      if (req.method() === 'DELETE') {
        all = all.filter((g) => g.id !== id);
        return json(route, 200, { deleted: true });
      }
      return json(route, 404, { error: 'unexpected' });
    });

    await page.goto('/admin?group=connections');
    await page.locator('.admin-workspace').getByRole('link', { name: /^Group channels/ }).click();
    await expect(page).toHaveURL(/\/admin\/group-channels$/);
    await expect(page.getByRole('heading', { name: 'Group channels', exact: true })).toBeVisible();
    await expect(page.getByText('enrolled by anna')).toBeVisible();
    await expect(page.getByText('paused (owner deactivated)')).toBeVisible();
    await expect(page.getByText('✅ 3 ❌ 1')).toBeVisible();
    await expect(page.getByRole('form', { name: 'Mode for #release' }).getByRole('combobox', { name: 'Mode' })).toHaveValue('listen');
    if (SHOTS) await page.screenshot({ path: `${SHOTS}/admin-group-channels.png`, fullPage: true });

    page.once('dialog', (d) => d.accept());
    await page.getByRole('button', { name: 'Revoke #legacy' }).click();
    await expect(page.getByText('#legacy')).toHaveCount(0);
  });

  test('admin sets a spend budget for a channel', async ({ authenticatedPage: page }) => {
    let budgets: Array<Record<string, unknown>> = [];
    const puts: Array<Record<string, unknown>> = [];
    await stubAllDefaults(page);
    await page.route(/\/api\/admin\/group-channels/, (route: Route) => json(route, 200, {
      groupChannels: [row({ id: 'g-release', channelId: 'C0RELEASE', label: '#release', ownerName: 'anna', budgets })],
    }));
    await page.route('**/api/admin/spend-budgets', async (route: Route) => {
      const req = route.request();
      if (req.method() !== 'PUT') return json(route, 404, { error: 'unexpected' });
      const body = req.postDataJSON() as Record<string, unknown>;
      puts.push(body);
      budgets = [{
        id: 'b1', userId: 'e2e-user-id', scopeKind: 'group_channel', scopeRef: 'g-release', scopeName: '#release',
        period: body.period, limitUsd: body.limitUsd, warnRatio: body.warnRatio, spentUsd: 12.5, estimatedUsd: 0,
        unmeasuredCalls: 0, unmeasured: false, percent: 25, state: 'ok', periodStart: '2026-10-01T00:00:00Z',
        resetsAt: '2026-11-01T00:00:00Z', pausedAt: null, warnedAt: null, updatedAt: '2026-10-01T10:00:00Z',
      }];
      return json(route, 200, budgets[0]);
    });

    await page.goto('/admin/group-channels');
    await expect(page.getByText('no spend budget')).toBeVisible();
    await page.getByRole('button', { name: 'Set a spend budget for #release' }).click();
    await page.getByLabel('Limit in USD').fill('50');
    await page.getByRole('button', { name: 'Save' }).click();
    await expect.poll(() => puts.length).toBe(1);
    expect(puts[0]).toMatchObject({ scopeKind: 'group_channel', scopeRef: 'g-release', period: 'month', limitUsd: 50, warnRatio: 0.8 });
    await expect(page.getByTestId('spend-budget')).toBeVisible();
    await expect(page.getByRole('button', { name: 'Remove the spend budget for #release' })).toBeVisible();
    if (SHOTS) await page.screenshot({ path: `${SHOTS}/admin-group-channel-budget.png`, fullPage: true });
  });

  test('the notification destinations tab loads (it was missing from the router)', async ({ authenticatedPage: page }) => {
    await stubAllDefaults(page);
    await page.route('**/api/admin/notification-destinations', (route) => json(route, 200, { destinations: [], channelTypes: ['slack'] }));
    await page.route('**/api/admin/orgs', (route) => json(route, 404, { error: 'not found' }));
    await page.goto('/admin/destinations');
    await expect(page.getByText('no shared destinations approved')).toBeVisible();
  });
});
