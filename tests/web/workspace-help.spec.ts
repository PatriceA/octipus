import AxeBuilder from '@axe-core/playwright';
import type { Page } from '@playwright/test';
import { MODULES } from '../../src/modules';
import { CAPABILITIES, CAPABILITY_INFO } from '../../src/shared/capabilities';
import { OPEN_HELP_TOPIC } from '../../web/components/help/open-help-topic';
import { json } from './fixtures/api-stubs';
import { expect, expectNoConsoleErrors, STUB_USER, test } from './fixtures/auth';

async function openHelp(page: Page) {
  await page.getByRole('button', { name: 'Help', exact: true }).click();
  const help = page.getByRole('dialog', { name: 'Help', exact: true });
  await expect(help).toBeVisible();
  return { help, search: help.getByRole('searchbox', { name: 'Search Help' }) };
}

test('Help follows the current work and links to the existing destinations', async ({ authenticatedPage: page, consoleErrors }) => {
  await page.goto('/documents');
  await expect(page.getByRole('heading', { name: 'Documents', exact: true })).toBeVisible();
  const { help, search } = await openHelp(page);
  await expect(search).toBeFocused();
  await expect(help.getByRole('heading', { name: 'Help for Documents' })).toBeVisible();

  await search.fill("find last month's report");
  await expect(help.getByText('Start a session or find earlier work', { exact: true })).toBeVisible();

  await search.fill('compare budget and actuals');
  await expect(help.getByText(/net \+€1,500/)).toBeVisible();
  await expect(help.getByRole('link', { name: 'Sessions', exact: true })).toHaveAttribute('href', '/chat');

  await search.fill('why is this waiting?');
  const approval = help.locator('details').filter({ hasText: 'Review a waiting approval' });
  await expect(approval).toBeVisible();
  if (await approval.getByRole('link', { name: 'Activity' }).count() === 0) await approval.locator('summary').click();
  await approval.getByRole('link', { name: 'Activity' }).click();
  await expect(help).toBeHidden();
  await expect(page).toHaveURL('/notifications');
  await expect(page.getByRole('heading', { name: 'Activity', exact: true })).toBeVisible();

  await openHelp(page);
  await search.fill('connect outlook');
  await expect(help.getByRole('link', { name: 'Mail', exact: true })).toHaveAttribute('href', '/email');
  await help.getByRole('link', { name: 'Accounts & services' }).click();
  await expect(page).toHaveURL('/settings?tab=integrations');
  await expect(page.getByText('Accounts & services', { exact: true }).first()).toBeVisible();
  expectNoConsoleErrors(consoleErrors);
});

test('phone Help can be opened and dismissed by keyboard, with focus restored', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 360, height: 640 });
  await page.goto('/settings?tab=appearance');
  const trigger = page.getByRole('button', { name: 'Help', exact: true });
  await trigger.focus();
  await page.keyboard.press('Enter');
  const help = page.getByRole('dialog', { name: 'Help', exact: true });
  const search = help.getByRole('searchbox', { name: 'Search Help' });
  await expect(search).toBeFocused();

  await search.fill('unmatched help text');
  await expect(help.getByRole('status')).toHaveText('No guides match this search.');
  await search.fill('');
  await search.press('Shift+Tab');
  await expect(help.getByRole('button', { name: 'Close Help' })).toBeFocused();
  await search.focus();
  await search.press('Tab');
  await expect(help.locator('summary').first()).toBeFocused();
  await page.keyboard.press('Enter');
  await expect(help.locator('details').first()).toHaveAttribute('open', '');

  const bounds = await help.boundingBox();
  expect(bounds).not.toBeNull();
  expect(bounds!.x).toBeGreaterThanOrEqual(0);
  expect(bounds!.x + bounds!.width).toBeLessThanOrEqual(360);
  expect(bounds!.y + bounds!.height).toBeLessThanOrEqual(640);
  expect(await help.evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);
  expect((await new AxeBuilder({ page }).include('dialog[open]').analyze()).violations).toEqual([]);

  await page.keyboard.press('Escape');
  await expect(help).toBeHidden();
  await expect(trigger).toBeFocused();
});

test('Help follows an active side window and can open a specific guide', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto('/settings?tab=appearance');
  await page.getByRole('button', { name: 'Open Octipus launcher' }).click();
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  await launcher.getByRole('searchbox').fill('documents');
  await launcher.getByRole('button', { name: 'Open Documents beside', exact: true }).click();
  await expect(page.getByRole('region', { name: 'Documents pane' })).toBeVisible();
  await expect(page).toHaveURL('/settings?tab=appearance');
  const { help } = await openHelp(page);
  await expect(help.getByRole('heading', { name: 'Help for Documents' })).toBeVisible();
  await page.keyboard.press('Escape');

  await page.getByLabel('Session list density').focus();
  await openHelp(page);
  await expect(help.getByRole('heading', { name: 'Help for Documents' })).toHaveCount(0);
  await page.keyboard.press('Escape');
  await page.getByRole('region', { name: 'Documents pane' }).getByRole('heading', { name: 'Documents', exact: true }).click();
  await page.evaluate(event => window.dispatchEvent(new CustomEvent(event, { detail: 'finance' })), OPEN_HELP_TOPIC);
  await expect(help.getByText('Compare budget and actuals', { exact: true })).toBeVisible();
  await expect(help.getByText(/net \+€1,500/)).toBeVisible();
  await page.setViewportSize({ width: 390, height: 844 });
  await help.getByRole('searchbox').fill('why is this waiting?');
  const approval = help.locator('details').filter({ hasText: 'Review a waiting approval' });
  if (await approval.getByRole('link', { name: 'Activity' }).count() === 0) await approval.locator('summary').click();
  await approval.getByRole('link', { name: 'Activity' }).click();
  await expect(page.getByRole('heading', { name: 'Activity', exact: true })).toBeVisible();
});

test('members only see guides and links for enabled modules and configured capabilities', async ({ authenticatedPage: page }) => {
  await page.route('**/api/auth/me', route => json(route, 200, { ...STUB_USER, isAdmin: false }));
  const modules = MODULES.map(module => ({ ...module, on: !['business', 'inbox'].includes(module.id), requiredBy: [] }));
  const capabilities = CAPABILITIES.map(id => ({ id, title: CAPABILITY_INFO[id].title, on: id !== 'embedding', setupHref: CAPABILITY_INFO[id].setupHref }));
  await page.route('**/api/modules', route => json(route, 200, { modules, enabled: modules.filter(module => module.on).map(module => module.id), capabilities }));

  await page.goto('/documents');
  await expect(page.getByRole('heading', { name: 'Documents', exact: true })).toBeVisible();
  const { help, search } = await openHelp(page);
  await expect(help.getByText('Set up a missing feature for your installation')).toHaveCount(0);
  await search.fill('connect outlook');
  await expect(help.getByRole('status')).toContainText('No guides match');
  await search.fill('contact or record');
  await expect(help.getByRole('status')).toContainText('No guides match');
  await search.fill('compose email draft');
  await expect(help.getByRole('link', { name: 'Mail', exact: true })).toHaveAttribute('href', '/mail');
  await search.fill('find uploaded document');
  await expect(help.getByRole('link', { name: 'Documents', exact: true })).toHaveAttribute('href', '/documents');
  await expect(help.getByRole('link', { name: 'Knowledge', exact: true })).toHaveCount(0);

  await help.getByRole('button', { name: 'Close Help' }).click();
  await page.evaluate(event => window.dispatchEvent(new CustomEvent(event, { detail: 'enable-feature' })), OPEN_HELP_TOPIC);
  await expect(help.getByRole('status')).toHaveText('This guide is unavailable in the current workspace.');
  await expect(help.getByText('Set up a missing feature for your installation')).toHaveCount(0);
});

test('a shared viewer gets read guidance without edit or owner links', async ({ authenticatedPage: page }) => {
  await page.route('**/api/auth/me', route => json(route, 200, { ...STUB_USER, isAdmin: false }));
  await page.route('**/api/spaces', route => json(route, 200, { spaces: [{
    id: 'help-shared', name: 'Office', slug: 'office', role: 'viewer', memberCount: 2, archivedAt: null,
    createdBy: 'owner', createdAt: '2026-12-29T00:00:00Z', funding: 'own', sponsorUserId: null, sponsorModels: [],
  }] }));
  await page.goto('/documents?workspace=help-shared');
  await expect(page.getByRole('button', { name: /Switch workspace/ })).toContainText('Office');
  const { help, search } = await openHelp(page);
  await expect(help.getByText('Find an uploaded document', { exact: true })).toBeVisible();
  await expect(help.getByText('Attach a file or add it to Documents', { exact: true })).toHaveCount(0);
  await expect(help.getByText('Compare budget and actuals', { exact: true })).toHaveCount(0);
  await expect(help.getByText('Connect Outlook or Gmail', { exact: true })).toHaveCount(0);
  await search.fill('missing workspace or tool access');
  await expect(help.getByRole('link', { name: 'Permissions', exact: true })).toHaveAttribute('href', '/permissions');
  await expect(help.getByRole('link', { name: 'Manage this space' })).toHaveCount(0);
});

test('every guide link opens an existing page in a fully enabled personal workspace', async ({ authenticatedPage: page, consoleErrors }) => {
  await page.route('**/api/cases?**', route => json(route, 200, []));
  await page.route(/\/api\/contacts(?:\?.*)?$/, route => json(route, 200, []));
  await page.route('**/api/record-types', route => json(route, 200, []));
  await page.route('**/api/mail/accounts', route => json(route, 200, []));
  await page.route('**/api/health/features', route => json(route, 200, {
    features: [{ key: 'test', name: 'Test feature', topic: 'chat', required: false, help: 'Test', configured: true }],
  }));
  await page.route('**/api/settings/execution-environments', route => json(route, 200, {
    environments: [], userId: STUB_USER.id, machine: 'Test host', account: 'e2etest',
    credentials: [], legacy: { sandbox: 'off', note: '' },
  }));
  await page.goto('/settings?tab=appearance');
  await expect(page.getByLabel('Session list density')).toBeVisible();
  const { help } = await openHelp(page);
  await expect(help.getByText('Set up a missing feature for your installation')).toBeVisible();
  await expect(help.locator('details')).toHaveCount(14);
  for (const summary of await help.locator('summary').all()) await summary.click();
  const hrefs = await help.getByRole('link').evaluateAll(links => [...new Set(links.map(link => link.getAttribute('href') ?? ''))].sort());
  expect(hrefs).toEqual([
    '/agents/history', '/agents/triggers', '/cases', '/chat', '/contacts', '/documents', '/email', '/hooks', '/knowledge',
    '/models', '/notifications', '/onboarding?view=examples&task=finance', '/permissions', '/records', '/secrets', '/settings?tab=environments', '/settings?tab=health',
    '/settings?tab=integrations', '/settings?tab=mailboxes', '/settings?tab=modules', '/settings?tab=security', '/topics',
  ]);
  await help.getByRole('button', { name: 'Close Help' }).click();
  for (const href of hrefs) {
    await test.step(href, async () => {
      await page.goto(href);
      await expect(page.getByRole('main', { name: 'Page content' })).toBeVisible();
      const marker = href.includes('view=examples') ? page.getByRole('heading', { name: 'Try a sample task' })
        : href === '/chat' ? page.getByRole('button', { name: 'Attach files' })
        : page.getByRole('navigation', { name: 'Page location' });
      await expect(marker).toBeAttached();
      if (href === '/chat') await expect(page).toHaveURL(url => url.pathname === href);
      else await expect(page).toHaveURL(href);
      await expect(page.getByText('loading…', { exact: true })).toBeHidden();
      await expect(page.getByRole('heading', { name: /Something went wrong|Page not found/ })).toHaveCount(0);
    });
  }
  expectNoConsoleErrors(consoleErrors);
});

test('a shared editor can draft mail but cannot manage mailboxes', async ({ authenticatedPage: page }) => {
  await page.route('**/api/auth/me', route => json(route, 200, { ...STUB_USER, isAdmin: false }));
  await page.route('**/api/spaces', route => json(route, 200, { spaces: [{
    id: 'help-shared', name: 'Office', slug: 'office', role: 'editor', memberCount: 2, archivedAt: null,
    createdBy: 'owner', createdAt: '2026-12-29T00:00:00Z', funding: 'own', sponsorUserId: null, sponsorModels: [],
  }] }));
  await page.goto('/documents?workspace=help-shared');
  await expect(page.getByRole('button', { name: /Switch workspace/ })).toContainText('Office');
  const { help, search } = await openHelp(page);
  await search.fill('IMAP');
  await expect(help.getByText('Connect an IMAP or POP3 mailbox', { exact: true })).toHaveCount(0);
  await search.fill('compose email draft');
  await expect(help.getByRole('link', { name: 'Mail', exact: true })).toBeVisible();
});

test('Sessions in Help opens the searchable list', async ({ authenticatedPage: page }) => {
  await page.goto('/');
  const { help, search } = await openHelp(page);
  await search.fill("find last month's report");
  await help.getByRole('link', { name: 'Sessions', exact: true }).click();
  await expect(help).toBeHidden();
  await expect(page.getByRole('searchbox', { name: 'Search sessions' })).toBeVisible();
});
