import { test, expect, STUB_USER, FULLSTACK } from './fixtures/auth';
import { json } from './fixtures/api-stubs';
import { stubGateway } from './fixtures/gateway';
import { MODULES } from '../../src/modules';

test('Desktop is the sole layout even with an old Classic preference', async ({ authenticatedPage: page }) => {
  await page.addInitScript(() => localStorage.setItem('octipus-workspace-layout', JSON.stringify({ state: { layout: 'classic', sessionDensity: 'compact' }, version: 0 })));
  await page.goto('/');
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
  await search.fill('appearance');
  await search.press('Enter');
  await expect(page).toHaveURL(/\/settings\?tab=appearance$/);
  await expect(launcher).toBeHidden();

  await expect(page.getByLabel('Workspace layout')).toHaveCount(0);
  await expect(page.getByLabel('Session list density')).toHaveValue('compact');
  await page.reload();
  await expect(page.getByRole('navigation', { name: 'Workspace dock' })).toBeVisible();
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
  await launcher.getByRole('button', { name: 'Browse all', exact: true }).click();
  await launcher.getByRole('button', { name: /^Apps/ }).click();
  await expect(launcher.getByRole('link', { name: 'Monthly report' })).toHaveAttribute('href', '/plugins/test-plugin/report/monthly');
  await expect(launcher.getByRole('link', { name: 'Plugin overview' })).toHaveAttribute('href', '/dashboards/test-plugin/overview');
  await launcher.getByRole('button', { name: 'Back to launcher' }).click();
  await expect(launcher.getByRole('button', { name: 'Apps', exact: true })).toBeFocused();
  await launcher.getByRole('button', { name: 'Back to launcher' }).click();
  await expect(launcher.getByRole('link', { name: 'Today' })).toBeVisible();

  await page.keyboard.press('Escape');
  await expect(launcher).toBeHidden();
  await expect(trigger).toBeFocused();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
});

test('launcher creation shortcuts use the existing to-do and note editors', async ({ authenticatedPage: page }) => {
  await page.goto('/settings?tab=appearance');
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

test('the dock adds a window on a phone and switches back to the address-bar page', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto('/settings?tab=appearance');
  const dock = page.getByRole('navigation', { name: 'Workspace dock' });
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  await dock.getByRole('button', { name: 'Add a window' }).click();
  await launcher.getByRole('searchbox').fill('notes');
  await launcher.getByRole('link', { name: 'Notes', exact: true }).click();
  const notes = page.getByRole('region', { name: 'Notes pane' });
  await expect(notes).toBeVisible();
  await expect(page).toHaveURL(/\/settings\?tab=appearance$/);
  await dock.getByRole('button', { name: 'Open windows' }).click();
  await launcher.getByRole('button', { name: 'Appearance', exact: true }).click();
  await expect(notes).toBeHidden();

  await dock.getByRole('button', { name: 'Open Octipus launcher' }).click();
  await launcher.getByRole('button', { name: 'Settings', exact: true }).click();
  await launcher.getByRole('button', { name: 'Personal', exact: true }).click();
  await expect(launcher.getByRole('link', { name: 'Appearance', exact: true }))
    .toHaveAttribute('href', '/settings?tab=appearance');
});

test('side panes use live routes, survive reload and remain available on a phone', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  if (!FULLSTACK) await page.route('**/api/graph', route => json(route, 200, { nodes: [], edges: [] }));
  await page.goto('/settings?tab=appearance');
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
  await expect(page.getByLabel('Session list density')).toBeHidden();
  await page.keyboard.press('Escape');
  await expect(page.getByLabel('Session list density')).toBeVisible();

  await page.reload();
  await expect(notes).toBeVisible();
  await expect(notes.getByRole('navigation', { name: 'Page location' })).toContainText('Graph');
  await page.setViewportSize({ width: 390, height: 844 });
  await expect(notes).toBeHidden();
  await page.getByRole('button', { name: 'Open windows' }).click();
  await page.getByRole('button', { name: 'Notes', exact: true }).click();
  await expect(notes).toBeVisible();
  await notes.getByRole('button', { name: 'Close Notes pane' }).click();
  await expect(notes).toBeHidden();
  await expect(page.getByLabel('Session list density')).toBeVisible();
});

test('the desktop companion can be turned off and navigation remains available', async ({ authenticatedPage: page }) => {
  await page.goto('/settings?tab=appearance');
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

test('split and free placement work without a secure-context UUID helper', async ({ authenticatedPage: page }) => {
  // Plain HTTP on a LAN exposes getRandomValues, but not randomUUID.
  await page.addInitScript(() => Object.defineProperty(crypto, 'randomUUID', { configurable: true, value: undefined }));
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto('/settings?tab=appearance');
  await page.getByRole('button', { name: 'Open Octipus launcher' }).click();
  await page.getByRole('button', { name: 'Open To-dos beside', exact: true }).click();

  const layout = page.getByLabel('Pane layout');
  const pane = page.getByRole('region', { name: 'To-dos pane' });
  await expect(pane).toBeVisible();
  const primary = page.locator('[data-desktop-pane="primary"]');
  await expect.poll(async () => {
    const [mainBounds, sideBounds] = await Promise.all([primary.boundingBox(), pane.boundingBox()]);
    return !!mainBounds && !!sideBounds && mainBounds.x + mainBounds.width <= sideBounds.x + 1;
  }).toBe(true);
  await expect(page).toHaveURL(/\/settings\?tab=appearance$/);
  await layout.selectOption('floating');
  await pane.getByRole('button', { name: 'Snap To-dos' }).click();
  await page.getByRole('dialog', { name: 'Place To-dos' }).getByRole('button', { name: 'Left half' }).click();
  const left = await pane.evaluate(element => element.getBoundingClientRect().left);
  const move = pane.getByRole('button', { name: 'Move To-dos' });
  await move.press('ArrowRight');
  const moved = await pane.evaluate(element => element.getBoundingClientRect().left);
  expect(moved).toBeGreaterThan(left);

  await page.reload();
  await expect(layout).toHaveValue('floating');
  await expect.poll(() => pane.evaluate(element => element.getBoundingClientRect().left)).toBeCloseTo(moved, 0);
});

test('three windows share the desk, can be rearranged, and keep their free position', async ({ authenticatedPage: page }) => {
  test.skip(!!FULLSTACK, 'Uses launcher fixtures for two existing sessions');
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto('/');
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  const openLauncher = page.getByRole('button', { name: 'Open Octipus launcher' });
  for (const title of ['First chat', 'Second chat']) {
    await page.getByRole('link', { name: 'Sessions', exact: true }).click();
    await launcher.getByRole('button', { name: new RegExp(`Open conversation ${title}`) }).click();
  }
  const dock = page.getByRole('navigation', { name: 'Workspace dock' });
  const layout = dock.getByLabel('Pane layout');
  await layout.selectOption('floating');
  const first = page.getByRole('region', { name: 'First chat pane' });
  const second = page.getByRole('region', { name: 'Second chat pane' });

  await openLauncher.click();
  await launcher.getByRole('searchbox').fill('all settings');
  await launcher.getByRole('link', { name: 'All settings', exact: true }).click();
  await expect(page).toHaveURL(/\/$/);
  const settings = page.getByRole('region', { name: 'All settings pane' });
  await expect(settings.getByRole('heading', { name: 'Settings', exact: true })).toBeVisible();
  await expect(settings).toHaveAttribute('data-floating', 'true');

  const frames = () => Promise.all([first, second, settings].map(pane => pane.boundingBox()));
  const disjoint = async () => {
    const rects = await frames();
    return rects.every((left, index) => left && rects.slice(index + 1).every(right => right && (
      left.x + left.width <= right.x || right.x + right.width <= left.x
      || left.y + left.height <= right.y || right.y + right.height <= left.y
    )));
  };
  await expect.poll(disjoint).toBe(true);
  const [main, upper, lower] = await frames();
  expect(main!.x + main!.width).toBeLessThan(upper!.x);
  expect(upper!.y + upper!.height).toBeLessThan(lower!.y);

  const snap = settings.getByRole('button', { name: 'Snap All settings' });
  const preview = page.getByTestId('desktop-snap-preview');
  await snap.click();
  const chooser = page.getByRole('dialog', { name: 'Place All settings' });
  await expect(chooser.getByRole('group', { name: 'Thirds' })).toBeVisible();
  const left = chooser.getByRole('group', { name: 'Stack on the left' }).getByRole('button', { name: 'Upper left' });
  await left.hover();
  await expect(preview).toBeVisible();
  const leftPreview = await preview.boundingBox();
  await left.click();
  await expect(chooser).toBeHidden();
  await expect(preview).toBeHidden();
  expect(await settings.boundingBox()).toEqual(leftPreview);
  await expect(layout).toHaveValue('floating');
  await expect.poll(disjoint).toBe(true);

  const move = settings.getByRole('button', { name: 'Move All settings' });
  await move.press('ArrowRight');
  await expect(layout).toHaveValue('floating');
  const floatingBounds = await frames();
  expect(floatingBounds[2]!.x).toBeGreaterThan(leftPreview!.x);
  await layout.selectOption('tiles');
  expect(await settings.boundingBox()).toEqual(leftPreview);
  await layout.selectOption('floating');
  expect(await frames()).toEqual(floatingBounds);
  await page.reload();
  await expect(layout).toHaveValue('floating');
  await expect.poll(frames).toEqual(floatingBounds);

  const handle = (await move.boundingBox())!;
  const desk = (await page.locator('.desktop-pane-grid').boundingBox())!;
  await page.mouse.move(handle.x + handle.width / 2, handle.y + handle.height / 2);
  await page.mouse.down();
  await page.mouse.move(desk.x + desk.width - 4, desk.y + desk.height * 0.75, { steps: 10 });
  await expect(preview).toBeVisible();
  const rightPreview = await preview.boundingBox();
  await page.mouse.up();
  await expect(preview).toBeHidden();
  expect(await settings.boundingBox()).toEqual(rightPreview);
  await expect(layout).toHaveValue('floating');
  await expect.poll(disjoint).toBe(true);
  await layout.selectOption('tiles');
  await layout.selectOption('floating');
  expect(await settings.boundingBox()).toEqual(rightPreview);

  await settings.getByRole('button', { name: 'Close All settings pane' }).click();
  await expect(settings).toHaveCount(0);
  await expect(first).toBeVisible();
  await expect(second).toBeVisible();

  await openLauncher.click();
  await launcher.getByRole('searchbox').fill('all settings');
  await launcher.getByRole('button', { name: 'Open All settings beside', exact: true }).click();
  await settings.getByRole('button', { name: 'Open All settings as full page' }).click();
  const fullPage = page.locator('[data-desktop-pane="primary"]');
  await expect(page).toHaveURL(/\/settings$/);
  await fullPage.getByRole('link', { name: /^Connections/ }).click();
  await expect(page).toHaveURL(/\/settings\?group=connections$/);
  await expect(first).toBeHidden();
  await expect(second).toBeHidden();
  await fullPage.getByRole('button', { name: 'Close All settings pane' }).click();
  await expect(page).toHaveURL(/\/$/);
  await expect(settings).toHaveCount(0);
  await expect(first).toBeVisible();
  await expect(second).toBeVisible();
});

test('the launcher reopens an unsent session and its draft before the first turn', async ({ authenticatedPage: page }) => {
  if (!FULLSTACK) await page.route('**/api/sessions/sess-new/messages?**', route => json(route, 200, { messages: [] }));
  await page.goto('/');
  const dock = page.getByRole('navigation', { name: 'Workspace dock' });
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  const openNewSession = async () => {
    await dock.getByRole('button', { name: 'Open Octipus launcher' }).click();
    await launcher.getByRole('button', { name: 'New session', exact: true }).click();
  };
  await openNewSession();
  const newSession = page.waitForResponse(response => {
    const url = new URL(response.url());
    return url.pathname === '/api/sessions' && response.request().method() === 'POST' && response.ok();
  });
  await page.getByRole('button', { name: 'Create Session', exact: true }).click();
  await newSession;
  await expect(page).toHaveURL(/\/$/);
  const pane = page.locator('[data-desktop-pane="side"]').filter({ has: page.getByTestId('current-session-title') });
  const composer = pane.getByPlaceholder('Send a message or change direction...');
  await composer.fill('Draft for the release discussion');
  await pane.getByRole('button', { name: /^Close .* pane$/ }).click();
  await page.getByRole('link', { name: 'Continue your draft', exact: true }).click();
  await expect(page).toHaveURL(/\/$/);
  await expect(composer).toHaveValue('Draft for the release discussion');
  await pane.getByRole('button', { name: /^Close .* pane$/ }).click();
  await openNewSession();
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
  await page.getByRole('button', { name: 'Open Octipus launcher' }).click();
  await page.getByRole('dialog', { name: 'Octipus launcher' }).getByRole('searchbox').fill('notes');
  await page.getByRole('button', { name: 'Open Notes beside', exact: true }).click();
  const notes = page.getByRole('region', { name: 'Notes pane' });
  await expect(notes.getByRole('heading', { name: 'Notes', exact: true })).toBeVisible();

  await page.setViewportSize({ width: 390, height: 844 });
  await expect(notes).toBeVisible();
  await notes.getByRole('button', { name: 'Show current page' }).click();
  await expect(notes).toBeHidden();
  await page.getByRole('main', { name: 'Page content' }).focus();
  await page.keyboard.press('t');
  expect(dailyPosts).toBe(0);
  await page.getByRole('button', { name: 'Open windows' }).click();
  await page.getByRole('button', { name: 'Notes', exact: true }).click();
  await expect(notes).toBeVisible();
  await notes.getByRole('button', { name: 'Show current page' }).focus();
  await page.keyboard.press('t');
  await expect.poll(() => dailyPosts).toBe(1);
});

test('two sessions open in independent windows and remain available on a phone', async ({ authenticatedPage: page }) => {
  test.skip(!!FULLSTACK, 'Supplies two live sessions and distinct histories through browser fixtures');
  await page.addInitScript(() => Object.defineProperty(crypto, 'randomUUID', { value: undefined }));
  const gateway = await stubGateway(page);
  await page.setViewportSize({ width: 1440, height: 900 });
  const now = new Date().toISOString();
  for (const [id, content] of [['sess-1', 'Planning the launch'], ['sess-2', 'Reviewing the release']]) {
    await page.route(`**/api/sessions/${id}/messages?**`, route => json(route, 200, {
      messages: [{ id, role: 'user', content, createdAt: now }],
    }));
  }
  await page.goto('/');
  const dock = page.getByRole('navigation', { name: 'Workspace dock' });
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  const openSession = async (title: string) => {
    await dock.getByRole('link', { name: 'Sessions', exact: true }).click();
    await launcher.getByRole('button', { name: new RegExp(`Open conversation ${title}`) }).click();
  };
  await openSession('First chat');
  await openSession('Second chat');

  const first = page.getByRole('region', { name: 'First chat pane' });
  const second = page.getByRole('region', { name: 'Second chat pane' });
  await expect(first.getByRole('group', { name: 'Conversation header' }).getByRole('heading', { name: 'First chat' })).toBeVisible();
  await expect(first.getByRole('navigation', { name: 'Page location' })).toHaveCount(0);
  await expect(first.getByTestId('chat-timeline')).toContainText('Planning the launch');
  await expect(second.getByTestId('chat-timeline')).toContainText('Reviewing the release');
  await expect(first.getByTestId('chat-timeline')).not.toContainText('Reviewing the release');
  await expect(second.getByTestId('chat-timeline')).not.toContainText('Planning the launch');
  await expect(page.getByRole('searchbox', { name: 'Search sessions' })).toHaveCount(0);
  await expect(page).toHaveURL(/\/$/);
  const composer = (pane: typeof first) => pane.getByPlaceholder('Send a message or change direction...');
  await composer(first).fill('First draft');
  await composer(second).fill('Second draft');

  await page.setViewportSize({ width: 390, height: 844 });
  await expect(second).toBeVisible();
  await expect(first).toBeHidden();
  await dock.getByRole('button', { name: 'Open Octipus launcher' }).click();
  await launcher.getByRole('region', { name: 'Off-screen panes' }).getByRole('button', { name: 'First chat', exact: true }).click();
  await expect(first).toBeVisible();
  await expect(second).toBeHidden();
  await expect(composer(first)).toHaveValue('First draft');

  await page.setViewportSize({ width: 1440, height: 900 });
  await expect(first).toBeVisible();
  await expect(second).toBeVisible();
  await expect(composer(second)).toHaveValue('Second draft');
  await first.getByRole('button', { name: 'Send message', exact: true }).click();
  await second.getByRole('button', { name: 'Send message', exact: true }).click();
  await expect.poll(() => gateway.sent.filter(frame => frame.type === 'chat.send').map(frame => [frame.sessionId, frame.content])).toEqual([
    ['sess-1', 'First draft'], ['sess-2', 'Second draft'],
  ]);
  const sentTurns = gateway.sent.filter(frame => frame.type === 'chat.send').map(frame => frame.turnId);
  expect(new Set(sentTurns).size).toBe(2);
  expect(sentTurns.every(id => typeof id === 'string' && id.length > 0)).toBe(true);
  expect(gateway.sent.filter(frame => frame.type === 'subscribe' && frame.resources?.includes('chat:inbox'))).toHaveLength(1);

  gateway.event('chat.delta', { agentId: 'launch-agent', iteration: 0, delta: 'Launching the product' }, 'sess-1');
  gateway.event('chat.delta', { agentId: 'release-agent', iteration: 0, delta: 'Reviewing the changes' }, 'sess-2');
  const firstStream = first.locator('[data-streaming]');
  const secondStream = second.locator('[data-streaming]');
  await expect(firstStream).toContainText('Launching the product');
  await expect(secondStream).toContainText('Reviewing the changes');
  await expect(firstStream).not.toContainText('Reviewing the changes');
  await expect(secondStream).not.toContainText('Launching the product');

  gateway.event('chat.response', { turnId: sentTurns[0], response: { response: 'Launch plan ready' } }, 'sess-1');
  await expect(first.getByTestId('chat-timeline')).toContainText('Launch plan ready');
  await expect(secondStream).toContainText('Reviewing the changes');
  await first.getByRole('button', { name: 'Close First chat pane' }).click();
  await expect(first).toHaveCount(0);
  expect(gateway.sent.some(frame => frame.type === 'unsubscribe' && frame.resources?.includes('chat:inbox'))).toBe(false);
  gateway.event('chat.response', { turnId: sentTurns[1], response: { response: 'Release review ready' } }, 'sess-2');
  await expect(second.getByTestId('chat-timeline')).toContainText('Release review ready');

  await openSession('First chat');
  await page.reload();
  await expect(first.getByTestId('current-session-title')).toHaveText('First chat');
  await expect(second.getByTestId('current-session-title')).toHaveText('Second chat');
});

test('an upload finishing in a hidden conversation keeps its draft without sending', async ({ authenticatedPage: page }) => {
  test.skip(!!FULLSTACK, 'Controls when the attachment upload completes');
  const gateway = await stubGateway(page);
  await page.setViewportSize({ width: 1440, height: 900 });
  let finishUpload!: () => void;
  const uploadReady = new Promise<void>(resolve => { finishUpload = resolve; });
  await page.route('**/api/sessions/sess-2/attachments', async route => {
    await uploadReady;
    return json(route, 200, { uploaded: [{ path: 'input.txt', name: 'input.txt' }] });
  });
  await page.goto('/');
  const dock = page.getByRole('navigation', { name: 'Workspace dock' });
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  for (const title of ['First chat', 'Second chat']) {
    await dock.getByRole('link', { name: 'Sessions', exact: true }).click();
    await launcher.getByRole('button', { name: new RegExp(`Open conversation ${title}`) }).click();
  }

  const first = page.getByRole('region', { name: 'First chat pane' });
  const second = page.getByRole('region', { name: 'Second chat pane', includeHidden: true });
  const draft = second.getByPlaceholder('Send a message or change direction...');
  await draft.fill('Review this attachment');
  await second.locator('input[type="file"]').setInputFiles({
    name: 'input.txt', mimeType: 'text/plain', buffer: Buffer.from('Example input'),
  });
  await second.getByRole('combobox', { name: 'Attachment sensitivity' }).selectOption('1');
  const upload = page.waitForRequest(request => request.url().endsWith('/sessions/sess-2/attachments'));
  await second.getByRole('button', { name: 'Send message', exact: true }).click();
  await upload;
  await first.getByRole('button', { name: 'Focus First chat' }).click();
  await expect(second).toBeHidden();
  finishUpload();
  await expect(draft).toHaveValue('Review this attachment');
  expect(gateway.sent.some(frame => frame.type === 'chat.send')).toBe(false);

  await first.getByRole('button', { name: 'Restore split view' }).click();
  await expect(second.getByText('input.txt', { exact: true })).toBeVisible();
  await second.getByRole('button', { name: 'Send message', exact: true }).click();
  await expect.poll(() => gateway.sent.some(frame => frame.type === 'chat.send' && frame.sessionId === 'sess-2')).toBe(true);
});

test('two Rust sessions reopen from the launcher and closing a window keeps its session', async ({ authenticatedPage: page }) => {
  test.skip(!FULLSTACK, 'Requires the disposable Rust server');
  await page.setViewportSize({ width: 1440, height: 900 });
  const headers = { Authorization: `Bearer ${FULLSTACK?.token}` };
  const suffix = Date.now().toString(36);
  const titles = [`Workspace review ${suffix}`, `Release notes ${suffix}`];
  const sessionIds: string[] = [];
  for (const [index, title] of titles.entries()) {
    const response = await page.request.post('/api/sessions', {
      headers,
      data: { title, channelType: 'webchat', channelId: `window-test-${suffix}-${index}` },
    });
    await expect(response).toBeOK();
    sessionIds.push((await response.json()).id as string);
  }

  await page.goto('/');
  const dock = page.getByRole('navigation', { name: 'Workspace dock' });
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  for (const title of titles) {
    await dock.getByRole('link', { name: 'Sessions', exact: true }).click();
    await launcher.getByRole('searchbox', { name: 'Search sessions' }).fill(title);
    await launcher.getByRole('button', { name: new RegExp(`^Open conversation ${title}`) }).click();
  }

  const first = page.getByRole('region', { name: `${titles[0]} pane` });
  const second = page.getByRole('region', { name: `${titles[1]} pane` });
  await expect(first.getByTestId('current-session-title')).toHaveText(titles[0]);
  await expect(second.getByTestId('current-session-title')).toHaveText(titles[1]);
  await expect(page).toHaveURL(/\/$/);
  await second.getByRole('button', { name: 'Session tools' }).click();
  const tools = page.getByRole('dialog', { name: 'Session tools' });
  await tools.getByRole('button', { name: 'Usage', exact: true }).click();
  await expect(tools.getByTestId('session-usage')).toContainText('No session usage recorded');
  await tools.getByRole('button', { name: 'Close session tools' }).click();
  await second.getByRole('button', { name: `Close ${titles[1]} pane` }).click();
  await expect(second).toHaveCount(0);
  await expect(first).toBeVisible();

  const stored = await page.request.get(`/api/sessions/${sessionIds[1]}`, { headers });
  await expect(stored).toBeOK();
  expect(await stored.json()).toMatchObject({ title: titles[1], status: 'active' });
});
