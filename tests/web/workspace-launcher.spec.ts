import { test, expect, STUB_USER, FULLSTACK } from './fixtures/auth';
import { json } from './fixtures/api-stubs';
import { MODULES } from '../../src/modules';

test('desktop preview persists and the launcher opens the matching settings panel', async ({ authenticatedPage: page }) => {
  await page.goto('/settings?tab=appearance');
  const layout = page.getByLabel('Workspace layout');
  await expect(layout).toHaveValue('classic');
  await layout.selectOption('desktop');
  await expect(page.getByRole('navigation', { name: 'Workspace dock' })).toBeVisible();

  await page.getByRole('link', { name: 'Desktop', exact: true }).click();
  await expect(page.getByRole('heading', { name: /^Good (morning|afternoon|evening)/ })).toBeVisible();
  await page.getByRole('button', { name: 'Show empty ocean' }).click();
  await expect(page.getByRole('heading', { name: /^Good / })).toBeHidden();
  await page.getByRole('button', { name: 'Show workspace' }).click();
  await expect(page.getByRole('heading', { name: /^Good / })).toBeVisible();

  await page.reload();
  await expect(page.getByRole('button', { name: 'Open Octipus launcher' })).toBeVisible();
  await page.keyboard.press('Control+k');
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  const search = launcher.getByRole('searchbox', { name: 'Search destinations' });
  await expect(search).toBeFocused();
  await search.fill('workspace layout');
  await search.press('Enter');
  await expect(page).toHaveURL(/\/settings\?tab=appearance$/);
  await expect(launcher).toBeHidden();

  await layout.selectOption('classic');
  await expect(page.getByRole('navigation', { name: 'Workspace dock' })).toBeHidden();
  await page.reload();
  await expect(layout).toHaveValue('classic');
});

test('phone launcher scopes navigation to available destinations and restores focus', async ({ authenticatedPage: page }) => {
  test.skip(!!FULLSTACK, 'Overrides the member role and installed apps in the browser fixture');
  await page.setViewportSize({ width: 390, height: 844 });
  await page.route('**/api/auth/me', route => json(route, 200, { ...STUB_USER, isAdmin: false }));
  const modules = MODULES.map(module => ({ ...module, on: !['business', 'inbox'].includes(module.id), requiredBy: [] }));
  await page.route('**/api/modules', route => json(route, 200, { modules, enabled: modules.filter(module => module.on).map(module => module.id) }));
  await page.route('**/api/companion/settings', route => json(route, 200, { enabled: false }));
  await page.route('**/api/plugin-ui', route => json(route, 200, {
    pages: [{ plugin: 'test-plugin', path: 'report/monthly', title: 'Monthly report' }],
    dashboards: [{ plugin: 'test-plugin', id: 'overview', title: 'Plugin overview' }],
  }));

  await page.goto('/settings?tab=appearance');
  await page.getByLabel('Workspace layout').selectOption('desktop');
  const trigger = page.getByRole('button', { name: 'Open Octipus launcher' });
  await trigger.click();
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  await expect(launcher.getByText('Default · Personal')).toBeVisible();
  await expect(launcher.getByRole('button', { name: /Administration/ })).toHaveCount(0);

  const search = launcher.getByRole('searchbox');
  await search.fill('rooms');
  await expect(launcher.getByText('No destinations match.')).toBeVisible();
  await search.fill('cases');
  await expect(launcher.getByText('No destinations match.')).toBeVisible();
  await search.fill('mail');
  await expect(launcher.getByRole('link', { name: 'Mail', exact: true })).toHaveAttribute('href', '/mail');
  await search.fill('marketplace');
  await expect(launcher.getByText('No destinations match.')).toBeVisible();
  await search.fill('outputs');
  await expect(launcher.getByRole('link', { name: 'To-dos · Assigned to me' })).toHaveAttribute('href', '/my-work');
  await search.fill('');
  await launcher.getByRole('button', { name: /^Apps/ }).click();
  await expect(launcher.getByRole('link', { name: 'Monthly report' })).toHaveAttribute('href', '/plugins/test-plugin/report/monthly');
  await expect(launcher.getByRole('link', { name: 'Plugin overview' })).toHaveAttribute('href', '/dashboards/test-plugin/overview');
  await launcher.getByRole('button', { name: 'Apps', exact: true }).click();
  await expect(launcher.getByRole('link', { name: 'Today' })).toBeVisible();

  await page.keyboard.press('Escape');
  await expect(launcher).toBeHidden();
  await expect(trigger).toBeFocused();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
});

test('launcher creation shortcuts use the existing to-do and note editors', async ({ authenticatedPage: page }) => {
  await page.goto('/settings?tab=appearance');
  await page.getByLabel('Workspace layout').selectOption('desktop');
  const trigger = page.getByRole('button', { name: 'Open Octipus launcher' });
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });

  await trigger.click();
  await launcher.getByRole('button', { name: 'Add to-do', exact: true }).click();
  await expect(page.getByRole('dialog', { name: 'Add a to-do' })).toBeVisible();
  await page.keyboard.press('Escape');

  await trigger.click();
  await launcher.getByRole('button', { name: 'New note', exact: true }).click();
  await expect(page).toHaveURL(/\/notes$/);
  await expect(page.getByTestId('note-editor').getByRole('textbox')).toBeVisible();
});

test('side panes use live routes, survive reload and remain available on a phone', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  if (!FULLSTACK) await page.route('**/api/graph', route => json(route, 200, { nodes: [], edges: [] }));
  await page.goto('/settings?tab=appearance');
  await page.getByLabel('Workspace layout').selectOption('desktop');
  const trigger = page.getByRole('button', { name: 'Open Octipus launcher' });
  await trigger.click();
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  await launcher.getByRole('searchbox').fill('notes');
  await launcher.getByRole('button', { name: 'Open Notes beside', exact: true }).click();

  const notes = page.getByRole('region', { name: 'Notes pane' });
  await expect(notes.getByRole('heading', { name: 'Notes', exact: true })).toBeVisible();
  await expect(page).toHaveURL(/\/settings\?tab=appearance$/);
  await notes.getByRole('button', { name: 'Graph view' }).click();
  await expect(page).toHaveURL(/\/settings\?tab=appearance$/);
  await notes.getByRole('button', { name: 'Focus Notes' }).click();
  await expect(page.getByLabel('Workspace layout')).toBeHidden();
  await page.keyboard.press('Escape');
  await expect(page.getByLabel('Workspace layout')).toBeVisible();

  await page.reload();
  await expect(notes).toBeVisible();
  await expect(notes.getByRole('navigation', { name: 'Page location' })).toContainText('Graph');
  await page.setViewportSize({ width: 390, height: 844 });
  await expect(notes).toBeHidden();
  await page.getByRole('button', { name: 'Notes', exact: true }).click();
  await expect(notes).toBeVisible();
  await notes.getByRole('button', { name: 'Close Notes pane' }).click();
  await expect(notes).toBeHidden();
  await expect(page.getByLabel('Workspace layout')).toBeVisible();
});

test('the desktop companion can be turned off and navigation remains available', async ({ authenticatedPage: page }) => {
  await page.goto('/settings?tab=appearance');
  await page.getByLabel('Workspace layout').selectOption('desktop');
  const bubble = page.getByRole('button', { name: 'Open Octipus companion' });
  await bubble.click();
  const panel = page.getByRole('dialog', { name: 'Octipus companion' });
  await expect(panel.getByRole('link', { name: 'Goals & reports' })).toBeVisible();
  await panel.getByRole('button', { name: 'Close companion' }).click();
  await page.getByLabel('Show companion on this device').uncheck();
  await expect(bubble).toBeHidden();
  await page.getByRole('button', { name: 'Open Octipus launcher' }).click();
  await expect(page.getByRole('dialog', { name: 'Octipus launcher' })).toBeVisible();
});

test('quick capture persists a to-do through the Rust API', async ({ authenticatedPage: page }) => {
  test.skip(!FULLSTACK, 'Requires the disposable Rust database');
  await page.goto('/settings?tab=appearance');
  await page.getByLabel('Workspace layout').selectOption('desktop');
  await page.getByRole('button', { name: 'Open Octipus launcher' }).click();
  await page.getByRole('dialog', { name: 'Octipus launcher' }).getByRole('button', { name: 'Add to-do', exact: true }).click();
  const quickAdd = page.getByRole('dialog', { name: 'Add a to-do' });
  await quickAdd.getByRole('textbox').fill('Review workspace launch');
  await quickAdd.getByRole('button', { name: 'Add', exact: true }).click();
  await expect(quickAdd).toBeHidden();
  await page.goto('/tasks?list=all');
  await expect(page.getByText('Review workspace launch', { exact: true })).toBeVisible();
  await page.reload();
  await expect(page.getByText('Review workspace launch', { exact: true })).toBeVisible();
});

test('free placement, keyboard movement, and snap persist in the current workspace', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto('/settings?tab=appearance');
  await page.getByLabel('Workspace layout').selectOption('desktop');
  await page.getByRole('button', { name: 'Open Octipus launcher' }).click();
  await page.getByRole('button', { name: 'Open To-dos beside', exact: true }).click();

  const layout = page.getByLabel('Pane layout');
  await layout.selectOption('floating');
  const pane = page.getByRole('region', { name: 'To-dos pane' });
  await pane.getByLabel('Snap To-dos').selectOption('left');
  const left = await pane.evaluate(element => element.getBoundingClientRect().left);
  const move = pane.getByRole('button', { name: 'Move To-dos' });
  await move.press('ArrowRight');
  const moved = await pane.evaluate(element => element.getBoundingClientRect().left);
  expect(moved).toBeGreaterThan(left);

  await page.reload();
  await expect(layout).toHaveValue('floating');
  await expect.poll(() => pane.evaluate(element => element.getBoundingClientRect().left)).toBeCloseTo(moved, 0);
});

test('the launcher reopens an unsent session and its draft before the first turn', async ({ authenticatedPage: page }) => {
  await page.goto('/settings?tab=appearance');
  await page.getByLabel('Workspace layout').selectOption('desktop');
  const dock = page.getByRole('navigation', { name: 'Workspace dock' });
  await dock.getByRole('link', { name: 'Desktop', exact: true }).click();
  await page.getByRole('link', { name: 'Start a session', exact: true }).click();
  const newSession = page.waitForResponse(response => {
    const url = new URL(response.url());
    return url.pathname === '/api/sessions' && response.request().method() === 'POST' && response.ok();
  });
  await page.getByRole('button', { name: 'Create Session', exact: true }).click();
  const { id } = await (await newSession).json() as { id: string };
  const draftRoute = new URL(`/chat?session=${encodeURIComponent(id)}`, page.url()).href;
  await expect(page).toHaveURL(draftRoute);
  const composer = page.getByPlaceholder('Send a message or change direction...');
  await composer.fill('Draft for the release discussion');
  await dock.getByRole('link', { name: 'Desktop', exact: true }).click();
  await page.getByRole('link', { name: 'Continue your draft', exact: true }).click();
  await expect(page).toHaveURL(draftRoute);
  await expect(composer).toHaveValue('Draft for the release discussion');
  await dock.getByRole('button', { name: 'Open Octipus launcher' }).click();
  await page.getByRole('dialog', { name: 'Octipus launcher' }).getByRole('button', { name: 'New session', exact: true }).click();
  await expect(page).toHaveURL(draftRoute);
  await expect(page.getByRole('button', { name: 'Create Session', exact: true })).toBeHidden();
  await expect(composer).toHaveValue('Draft for the release discussion');

  if (FULLSTACK) {
    await page.getByRole('button', { name: 'Send message', exact: true }).click();
    const timeline = page.getByTestId('chat-timeline');
    await expect(timeline.getByText('Conformance fake reply.', { exact: true })).toBeVisible({ timeout: 20_000 });
    await page.reload();
    await expect(page.getByTestId('chat-timeline').getByText('Draft for the release discussion', { exact: true })).toBeVisible();
  }
});

test('off-screen Notes cannot run a desktop keyboard command', async ({ authenticatedPage: page }) => {
  test.skip(!!FULLSTACK, 'Counts calls at the browser fixture');
  let dailyPosts = 0;
  await page.route('**/api/notes/daily', route => {
    if (route.request().method() === 'POST') dailyPosts++;
    return json(route, 500, { error: 'Unexpected daily-note request' });
  });
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto('/settings?tab=appearance');
  await page.getByLabel('Workspace layout').selectOption('desktop');
  await page.getByRole('button', { name: 'Open Octipus launcher' }).click();
  await page.getByRole('dialog', { name: 'Octipus launcher' }).getByRole('searchbox').fill('notes');
  await page.getByRole('button', { name: 'Open Notes beside', exact: true }).click();
  const notes = page.getByRole('region', { name: 'Notes pane' });
  await expect(notes.getByRole('heading', { name: 'Notes', exact: true })).toBeVisible();

  await page.setViewportSize({ width: 390, height: 844 });
  await expect(notes).toBeHidden();
  await page.getByRole('main', { name: 'Page content' }).focus();
  await page.keyboard.press('t');
  expect(dailyPosts).toBe(0);
  await page.getByRole('button', { name: 'Notes', exact: true }).click();
  await expect(notes).toBeVisible();
  await notes.getByRole('button', { name: 'Restore split view' }).focus();
  await page.keyboard.press('t');
  await expect.poll(() => dailyPosts).toBe(1);
});
