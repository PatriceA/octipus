import { MODULES } from '../../src/modules';
import { test, expect } from './fixtures/auth';
import { json, selectChatSession } from './fixtures/api-stubs';
import { stubGateway } from './fixtures/gateway';
import { STUB_USER, STUB_TOKEN } from './fixtures/auth';

const controller = 'companion-controller';
const settings = { enabled: true, modelName: 'DeepSeek supervisor', autonomy: 'coordinate', maxConcurrent: 2,
  dailyTokenBudget: 100000, turnTokenBudget: 64000, maxRepairAttempts: 2, quietHoursStart: 22, quietHoursEnd: 7,
  timezone: 'UTC', revision: 1, supervisorSessionId: controller };

async function setup(page: import('@playwright/test').Page, includeController = true) {
  const gateway = await stubGateway(page);
  await page.route('**/api/companion/settings', route => json(route, 200, settings));
  await page.route('**/api/companion/goals', route => json(route, 200, { goals: [] }));
  await page.route('**/api/sessions', route => json(route, 200, { sessions: [
    { id: 'sess-1', title: 'Direct project work', status: 'active', updatedAt: new Date().toISOString(), messageCount: 1 },
    { id: 'sess-2', title: 'Companion chat', pinned: true, status: 'active', updatedAt: new Date().toISOString(), messageCount: 1 },
    ...(includeController ? [{ id: controller, title: 'Renamed conversation', pinned: false, status: 'active', updatedAt: new Date().toISOString(), messageCount: 1 }] : []),
  ] }));
  await page.route('**/api/sessions/*/messages**', route => json(route, 200, { messages: [] }));
  return gateway;
}

test('a rate-limited login check on reload keeps credentials and opens Companion after cooldown', async ({ authenticatedPage: page }) => {
  await setup(page);
  let checks = 0;
  await page.route('**/api/auth/me', route => {
    if (++checks === 1) return route.fulfill({ status: 429, headers: { 'Content-Type': 'application/json', 'Retry-After': '1' }, body: JSON.stringify({ error: 'Too many requests', retryAfter: 1 }) });
    return json(route, 200, STUB_USER);
  });
  await page.goto(`/chat?session=${controller}`);
  await expect(page.getByPlaceholder('Plan work, check progress, or park an idea...')).toBeVisible();
  expect(checks).toBeGreaterThan(1);
  expect(await page.evaluate(() => localStorage.getItem('auth_token'))).toBe(STUB_TOKEN);
  await expect(page).not.toHaveURL(/\/login/);
});

test('ordinary sessions stay conversation-only and the floating Companion opens its own chat', async ({ authenticatedPage: page }) => {
  await setup(page);
  await page.goto('/chat?session=sess-1');
  const current = page.locator('[data-desktop-pane="primary"]').getByTestId('current-session-title');
  await expect(current).toHaveText('Direct project work');
  await expect(page.getByRole('button', { name: 'Open Companion chat', exact: true })).toHaveCount(0);
  await expect(page.getByRole('region', { name: 'Companion chat identity' })).toHaveCount(0);
  await selectChatSession(page, 'sess-2');
  await expect(current).toHaveText('Companion chat');
  await expect(page.getByPlaceholder('Send a message or change direction...')).toBeVisible();

  await page.getByRole('button', { name: 'Open Octipus companion' }).click();
  const floating = page.getByRole('dialog', { name: 'Octipus companion' });
  await expect(floating.getByRole('textbox', { name: 'Message Companion' })).toBeVisible();
  await floating.getByRole('link', { name: 'Open full chat' }).click();
  const pane = page.locator(`[data-desktop-pane="side"] [data-chat-session="${controller}"]`);
  await expect(pane.getByPlaceholder('Plan work, check progress, or park an idea...')).toBeVisible();
  await expect(page).toHaveURL(/session=sess-2$/);
});

test('the floating Companion opens its saved chat outside the recent list, and Goals has no chat shortcut', async ({ authenticatedPage: page }) => {
  await setup(page, false);
  await page.goto('/companion');
  await expect(page.getByRole('heading', { name: 'Goals & reports', exact: true })).toBeVisible();
  await expect(page.getByRole('link', { name: /Open Companion chat/ })).toHaveCount(0);
  await page.getByRole('button', { name: 'Open Octipus companion' }).click();
  await page.getByRole('dialog', { name: 'Octipus companion' }).getByRole('link', { name: 'Open full chat' }).click();
  const conversation = page.locator(`[data-chat-session="${controller}"]`);
  await expect(conversation.getByTestId('current-session-title').or(page.locator('[data-desktop-pane="side"]').getByTestId('current-session-title'))).toHaveText('Companion chat');
  await expect(conversation.getByPlaceholder('Plan work, check progress, or park an idea...')).toBeVisible();
});

test('delayed initial workspace resolution preserves an explicit Companion outside the recent list', async ({ authenticatedPage: page }) => {
  await setup(page, false);
  let resolveWorkspace!: () => void;
  const workspaceReady = new Promise<void>(resolve => { resolveWorkspace = resolve; });
  await page.route('**/api/me/workspaces', async route => {
    await workspaceReady;
    return json(route, 200, { workspaces: [
      { id: 'ws-1', userId: 'e2e-user-id', slug: 'default', name: 'Default', isDefault: true },
    ] });
  });
  const historyScopes: Array<string | undefined> = [];
  await page.route(`**/api/sessions/${controller}/messages?**`, route => {
    historyScopes.push(route.request().headers()['x-octipus-workspace']);
    return json(route, 200, { messages: [
      { id: 'existing-companion-message', role: 'assistant', content: 'Companion history restored', createdAt: new Date().toISOString() },
    ] });
  });
  await page.goto(`/chat?session=${controller}`);
  // The session may be in another workspace: nothing opens before that is known.
  await expect(page.getByRole('main', { name: 'Page content' })).toHaveText('Opening…');
  expect(historyScopes).toEqual([]);
  resolveWorkspace();
  await expect(page.getByText('Companion history restored', { exact: true })).toBeVisible();
  expect(historyScopes.length).toBeGreaterThan(0);
  expect(historyScopes.every(scope => scope === 'ws-1')).toBe(true);
  await expect(page.getByPlaceholder('Plan work, check progress, or park an idea...')).toBeVisible();
  await expect(page).toHaveURL(new RegExp(`session=${controller}`));
});

test('floating Companion remains available on a phone without a session drawer', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await setup(page);
  await page.goto('/chat?session=sess-1');
  await expect(page.getByRole('button', { name: /Switch conversation/ })).toHaveCount(0);
  await page.getByRole('button', { name: 'Open Octipus companion' }).click();
  const floating = page.getByRole('dialog', { name: 'Octipus companion' });
  await expect(floating.getByRole('textbox', { name: 'Message Companion' })).toBeVisible();
  await floating.getByRole('link', { name: 'Open full chat' }).click();
  await expect(page.locator(`[data-chat-session="${controller}"]`).getByPlaceholder('Plan work, check progress, or park an idea...')).toBeVisible();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
});

test('New request stays with Companion without carrying over a protected draft or history', async ({ authenticatedPage: page }) => {
  await setup(page);
  const requestId = 'fresh-companion';
  const protectedReply = 'Protected history';
  await page.route(`**/api/sessions/${controller}/messages?**`, route => json(route, 200, {
    protectionLevel: 4, messages: [{ id: 'protected-reply', role: 'assistant', content: protectedReply }],
  }));
  const creations: unknown[] = [];
  await page.route('**/api/companion/settings', route => json(route, 200, {
    ...settings, supervisorSessionId: creations.length ? requestId : controller,
  }));
  await page.route(`**/api/sessions/${controller}/restart`, route => {
    creations.push(route.request().postDataJSON());
    return json(route, 200, { id: requestId });
  });
  const sent: unknown[] = [];
  const request = 'Check whether the MTT S180 96 GB is available to buy from Europe.';
  await page.route('**/api/chat', route => {
    sent.push(route.request().postDataJSON());
    if (sent.length === 1) return json(route, 502, { error: 'Connection lost' });
    return json(route, 200, { response: 'I can check that.', sessionId: requestId });
  });
  await page.route(`**/api/sessions/${requestId}/messages?**`, route => json(route, 200, {
    messages: sent.length > 1 ? [{ id: 'new-reply', role: 'assistant', content: 'I can check that.' }] : [],
  }));
  await page.goto('/chat?session=sess-1');
  await page.getByRole('button', { name: 'Open Octipus companion' }).click();
  const panel = page.getByRole('dialog', { name: 'Octipus companion' });
  await expect(panel.getByText(protectedReply)).toBeVisible();
  await panel.getByRole('textbox', { name: 'Message Companion' }).fill('Draft about the protected work');

  await panel.getByRole('button', { name: 'New request' }).click();
  const input = panel.getByRole('textbox', { name: 'Message Companion' });
  await expect(input).toHaveValue('');
  await expect(panel.getByText(protectedReply)).toHaveCount(0);
  await input.fill(request);
  await panel.getByRole('button', { name: 'Send to Companion' }).click();
  await expect(panel.getByRole('button', { name: 'Retry send' })).toBeVisible();
  await expect(input).toHaveValue('');
  await panel.getByRole('button', { name: 'Retry send' }).click();
  await expect(panel.getByText('I can check that.')).toBeVisible();
  expect(creations).toEqual([{ companion: true, deletePrevious: false }]);
  expect(sent).toHaveLength(2);
  expect(sent[0]).toEqual({ sessionId: requestId, message: request, outputMode: 'inline', turnId: expect.any(String) });
  expect(sent[1]).toEqual(sent[0]);

  await expect(page).toHaveURL(/session=sess-1$/);
  await input.fill('Also include the seller and total price.');
  await panel.getByRole('link', { name: 'Open full chat' }).click();
  await expect(page.locator(`[data-chat-session="${requestId}"]`).getByPlaceholder('Plan work, check progress, or park an idea...'))
    .toHaveValue('Also include the seller and total price.');
});

test('a direct new-session link creates work and stays selected after reload', async ({ authenticatedPage: page }) => {
  await setup(page);
  let created = false;
  const session = { id: 'direct-new', title: 'New Chat', status: 'active', updatedAt: new Date().toISOString(), messageCount: 0 };
  await page.route('**/api/sessions', route => {
    if (route.request().method() === 'POST') { created = true; return json(route, 200, session); }
    return json(route, 200, { sessions: created ? [session] : [] });
  });
  await page.goto('/chat?new=1');
  await page.getByRole('button', { name: 'Create Session', exact: true }).click();
  await expect(page.getByTestId('current-session-title')).toHaveText('New Chat');
  await expect(page).toHaveURL(/session=direct-new/);
  await page.reload();
  await expect(page.getByTestId('current-session-title')).toHaveText('New Chat');
  await expect(page.getByRole('region', { name: 'Companion chat identity' })).toHaveCount(0);
});

for (const emptyDestination of [false, true]) test(`workspace change to ${emptyDestination ? 'empty' : 'populated'} scope replaces the old Companion link and survives reload`, async ({ authenticatedPage: page }) => {
  await setup(page);
  await page.route('**/api/me/workspaces', route => json(route, 200, { workspaces: [
    { id: 'ws-1', userId: 'e2e-user-id', slug: 'default', name: 'Default', isDefault: true },
    { id: 'ws-2', userId: 'e2e-user-id', slug: 'other', name: 'Other project', isDefault: false },
  ] }));
  await page.route('**/api/companion/settings', route => json(route, 200,
    route.request().headers()['x-octipus-workspace'] === 'ws-2' ? { ...settings, supervisorSessionId: null, enabled: false } : settings));
  let finishDestination!: () => void;
  const destinationReady = new Promise<void>(resolve => { finishDestination = resolve; });
  const historyScopes: Array<string | undefined> = [];
  await page.route(`**/api/sessions/${controller}/messages?**`, route => {
    historyScopes.push(route.request().headers()['x-octipus-workspace']);
    return json(route, 200, { messages: [
      { id: 'previous-workspace-message', role: 'assistant', content: 'Previous workspace transcript', createdAt: new Date().toISOString() },
    ] });
  });
  await page.route('**/api/sessions', async route => {
    const next = route.request().headers()['x-octipus-workspace'] === 'ws-2';
    if (next) await destinationReady;
    return json(route, 200, { sessions: next
      ? (emptyDestination ? [] : [{ id: 'other-session', title: 'Other direct work', status: 'active', updatedAt: new Date().toISOString(), messageCount: 0 }])
      : [{ id: controller, title: 'Coordinator', status: 'active', updatedAt: new Date().toISOString(), messageCount: 1 }],
    });
  });
  await page.goto(`/chat?session=${controller}`);
  const previous = page.getByPlaceholder('Plan work, check progress, or park an idea...');
  await expect(page.getByText('Previous workspace transcript', { exact: true })).toBeVisible();
  await previous.fill('Unsent previous workspace draft');
  await page.getByRole('button', { name: /Switch workspace:/ }).click();
  await page.getByRole('button', { name: /Other project/ }).click();
  await expect(page.getByTestId('current-session-title')).toHaveText('Choose a conversation');
  await expect(page.getByText('Previous workspace transcript', { exact: true })).toHaveCount(0);
  await expect(page.getByPlaceholder('Open a session from the launcher')).toHaveValue('');
  await expect(page.getByRole('button', { name: 'Send message', exact: true })).toBeDisabled();
  finishDestination();
  const expectedTitle = emptyDestination ? 'Choose a conversation' : 'Other direct work';
  await expect(page.getByTestId('current-session-title')).toHaveText(expectedTitle);
  if (emptyDestination) await expect(page).not.toHaveURL(/session=/);
  else await expect(page).toHaveURL(/session=other-session/);
  expect(historyScopes).not.toContain('ws-2');
  await page.reload();
  await expect(page.getByTestId('current-session-title')).toHaveText(expectedTitle);
  await expect(page.getByRole('region', { name: 'Companion chat identity' })).toHaveCount(0);
});

for (const theme of ['light', 'dark']) test(`floating Companion has readable controls in ${theme} appearance`, async ({ authenticatedPage: page }) => {
  await page.addInitScript(theme => localStorage.setItem('octipus-theme', theme), theme);
  await setup(page);
  await page.goto('/chat?session=sess-1');
  await page.getByRole('button', { name: 'Open Octipus companion' }).click();
  const floating = page.getByRole('dialog', { name: 'Octipus companion' });
  await expect(floating.getByRole('textbox', { name: 'Message Companion' })).toBeVisible();
  const { default: AxeBuilder } = await import('@axe-core/playwright');
  const audit = await new AxeBuilder({ page }).include('.desktop-companion-dialog').withRules(['color-contrast']).analyze();
  expect(audit.violations, JSON.stringify(audit.violations.map(v => v.nodes))).toEqual([]);
});

test('deleting a protected chat needs confirmation and an error leaves it open', async ({ authenticatedPage: page }) => {
  await setup(page);
  await page.route('**/api/sessions/sess-1/messages?**', route => json(route, 200, {
    protectionLevel: 4, messages: [{ id: 'm', role: 'user', content: 'Keep until confirmed', createdAt: new Date().toISOString() }],
  }));
  const requests: unknown[] = [];
  await page.route('**/api/sessions/sess-1/restart', route => {
    requests.push(route.request().postDataJSON());
    return requests.length === 1 ? json(route, 409, { error: 'Stop the current turn first.' })
      : json(route, 200, { id: 'clean-chat', title: 'New Chat', status: 'active', messageCount: 0 });
  });
  await page.goto('/chat?session=sess-1');
  const remove = page.getByRole('button', { name: 'Delete this chat…' });
  await remove.click();
  const confirm = page.getByRole('group', { name: 'Delete previous conversation' });
  await confirm.getByRole('button', { name: 'Cancel' }).click();
  expect(requests).toEqual([]);
  await remove.click();
  await confirm.getByRole('button', { name: 'Delete chat and start fresh' }).click();
  await expect(page.getByText('Stop the current turn first.')).toBeVisible();
  await expect(page.getByText('Keep until confirmed', { exact: true })).toBeVisible();
  await confirm.getByRole('button', { name: 'Delete chat and start fresh' }).click();
  await expect(page).toHaveURL(/session=clean-chat/);
  expect(requests).toEqual(Array(2).fill({ companion: false, deletePrevious: true }));
  await expect(page.getByText('Keep until confirmed', { exact: true })).toHaveCount(0);
});

test('previous Companion history points to the current coordinator', async ({ authenticatedPage: page }) => {
  await setup(page);
  await page.route('**/api/sessions/sess-1/messages?**', route => json(route, 200, {
    protectionLevel: 4, previousCompanion: true, messages: [],
  }));
  await page.goto('/chat?session=sess-1');
  const current = page.getByRole('button', { name: 'Open current Companion' });
  await expect(current).toBeVisible();
  await expect(page.getByRole('button', { name: 'Start fresh' })).toHaveCount(0);
  await current.click();
  await expect(page.getByPlaceholder('Plan work, check progress, or park an idea...')).toBeVisible();
});

test('a protected full Companion chat starts fresh on a phone and keeps its identity after reload', async ({ authenticatedPage: page }) => {
  await setup(page);
  await page.setViewportSize({ width: 390, height: 844 });
  let current = controller;
  await page.route('**/api/companion/settings', route => json(route, 200, { ...settings, supervisorSessionId: current }));
  await page.route(`**/api/sessions/${controller}/messages?**`, route => json(route, 200, { protectionLevel: 4, messages: [] }));
  await page.route(`**/api/sessions/${controller}/restart`, route => {
    expect(route.request().postDataJSON()).toEqual({ companion: true, deletePrevious: false });
    current = 'next-companion';
    return json(route, 200, { id: current, title: 'Companion project coordination', status: 'active', messageCount: 0 });
  });
  await page.goto(`/chat?session=${controller}`);
  const input = page.getByPlaceholder('Plan work, check progress, or park an idea...');
  await input.fill('Sensitive unsent draft');
  await expect(page.getByText('Protected conversation.')).toBeVisible();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  await page.getByRole('button', { name: 'New request' }).click();
  await expect(page).toHaveURL(/session=next-companion/);
  await expect(input).toHaveValue('');
  await expect(page.getByText('Protected conversation.')).toHaveCount(0);
  await page.reload();
  await expect(input).toHaveValue('');
});

test('floating chat gives history the available space and keeps the composer in reach', async ({ authenticatedPage: page }) => {
  await setup(page);
  await page.setViewportSize({ width: 1280, height: 900 });
  const messages = Array.from({ length: 40 }, (_, i) => ({
    id: String(i), role: i % 2 ? 'assistant' : 'user', createdAt: new Date(1700000000000 + i * 1000).toISOString(),
    content: i === 0 ? 'First ' + 'x'.repeat(160) : i % 2 ? 'I checked the totals. Revenue grew by 8% compared with last quarter.\n\nThe biggest change came from renewals.' : 'Can you check the quarterly report?',
  }));
  await page.route(`**/api/sessions/${controller}/messages**`, route => json(route, 200, { messages }));
  await page.goto('/chat?session=sess-1');
  await page.getByRole('button', { name: 'Open Octipus companion' }).click();
  const panel = page.getByRole('dialog', { name: 'Octipus companion' });
  const log = panel.getByRole('log');
  const composer = panel.getByRole('textbox');
  await expect(log.getByText(/^I checked/).last()).toBeInViewport();
  expect(await log.evaluate(el => el.clientHeight)).toBeGreaterThan(450);
  expect(await panel.evaluate(el => el.clientWidth)).toBeGreaterThan(630);
  await log.evaluate(el => { el.scrollTop = 0; });
  await expect(log.getByText(/^First/)).toBeInViewport();
  await expect(composer).toBeInViewport({ ratio: 1 });
  await panel.getByRole('button', { name: 'Latest' }).click();
  await expect(log.getByText(/^I checked/).last()).toBeInViewport();
  await page.setViewportSize({ width: 390, height: 844 });
  await expect(composer).toBeInViewport({ ratio: 1 });
  await expect(log.getByText(/^I checked/).last()).toBeInViewport();
  expect(await log.evaluate(el => el.scrollWidth - el.clientWidth)).toBe(0);
});

test('floating Companion opens configured models beside the conversation without sending the request', async ({ authenticatedPage: page }) => {
  await setup(page);
  await page.route('**/api/models', route => json(route, 200, { models: [] }));
  const posted: string[] = [];
  page.on('request', request => {
    if (request.method() === 'POST' && request.url().endsWith('/api/chat')) posted.push(request.url());
  });
  await page.goto('/chat?session=sess-1');
  const dialog = page.getByRole('dialog', { name: 'Octipus companion' });
  const open = async (text: string) => {
    await page.getByRole('button', { name: 'Open Octipus companion' }).click();
    await dialog.getByRole('textbox').fill(text);
    await dialog.getByRole('button', { name: 'Send to Companion' }).click();
    await expect(dialog).toBeHidden();
  };
  await open('show me my  configured models');
  const models = page.getByText('Manage this installation’s providers, models and default fallback.');
  await expect(models).toBeVisible();
  await expect(page).toHaveURL(/session=sess-1$/);
  await open('Open /models');
  await expect(models).toHaveCount(1);
  expect(posted).toEqual([]);
});

test('full Companion chat opens a page on a phone', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await setup(page);
  await page.goto(`/chat?session=${controller}`);
  const box = page.getByPlaceholder('Plan work, check progress, or park an idea...');
  await box.fill('Could you open the Appearance page please?');
  await box.press('Enter');
  await expect(page).toHaveURL(/settings\?tab=appearance/);
  await expect(page.getByRole('group', { name: 'Character on this device' })).toBeVisible();
});

test('only explicit page requests navigate, never ordinary chat, generated replies or arbitrary links', async ({ authenticatedPage: page }) => {
  const gateway = await setup(page);
  await page.route('**/api/auth/me', route => json(route, 200, { ...STUB_USER, isAdmin: false }));
  const modules = MODULES.map(module => ({ ...module, on: module.id !== 'business', requiredBy: [] }));
  await page.route('**/api/modules', route => json(route, 200, { modules, enabled: modules.filter(module => module.on).map(module => module.id) }));
  await page.route('**/api/chat', route => json(route, 200, { response: 'Open /models' }));
  await page.goto('/chat?session=sess-1');
  const input = page.getByPlaceholder('Send a message or change direction...');
  await input.fill('open models');
  await input.press('Enter');
  await expect.poll(() => gateway.sent.some(m => m.type === 'chat.send' && m.sessionId === 'sess-1')).toBe(true);
  await page.getByRole('button', { name: 'Open Octipus companion' }).click();
  const panel = page.getByRole('dialog', { name: 'Octipus companion' });
  for (const text of ['show me my configured models and compare their costs', 'open https://example.com', 'open /models?delete=1', 'open /admin', 'open /cases']) {
    await panel.getByRole('textbox').fill(text);
    const sent = page.waitForRequest(request => request.url().endsWith('/api/chat') && request.postDataJSON().message === text);
    await panel.getByRole('button', { name: 'Send to Companion' }).click();
    await sent;
    await expect(panel).toBeVisible();
  }
  await expect(page).toHaveURL(/session=sess-1$/);
});

test('Companion opens installed launcher pages by name', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await setup(page);
  await page.route('**/api/plugin-ui', route => json(route, 200, {
    pages: [{ plugin: 'test-plugin', path: 'report/monthly', title: 'Monthly report' }], dashboards: [],
  }));
  await page.goto('/chat?session=sess-1');
  await page.getByRole('button', { name: 'Open Octipus companion' }).click();
  const panel = page.getByRole('dialog', { name: 'Octipus companion' });
  await panel.getByRole('textbox').fill('Open Monthly report');
  await panel.getByRole('button', { name: 'Send to Companion' }).click();
  await expect(page).toHaveURL(/\/plugins\/test-plugin\/report\/monthly$/);
});

test('My models opens personal choices separately from configured providers', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await setup(page);
  await page.goto(`/chat?session=${controller}`);
  const box = page.getByPlaceholder('Plan work, check progress, or park an idea...');
  await box.fill('Open My models');
  await box.press('Enter');
  await expect(page).toHaveURL(/settings\?tab=my-models$/);
});
