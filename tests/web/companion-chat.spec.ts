import { test, expect } from './fixtures/auth';
import { json, selectChatSession } from './fixtures/api-stubs';
import { stubGateway } from './fixtures/gateway';
import { STUB_USER, STUB_TOKEN } from './fixtures/auth';

const controller = 'companion-controller';
const settings = { enabled: true, modelName: 'DeepSeek supervisor', autonomy: 'coordinate', maxConcurrent: 2,
  dailyTokenBudget: 100000, turnTokenBudget: 64000, maxRepairAttempts: 2, quietHoursStart: 22, quietHoursEnd: 7,
  timezone: 'UTC', revision: 1, supervisorSessionId: controller };

async function setup(page: import('@playwright/test').Page, includeController = true) {
  await stubGateway(page);
  await page.route('**/api/companion/settings', route => json(route, 200, settings));
  await page.route('**/api/companion/goals', route => json(route, 200, { goals: [] }));
  await page.route('**/api/sessions', route => json(route, 200, { sessions: [
    { id: 'sess-1', title: 'Direct project work', status: 'active', updatedAt: new Date().toISOString(), messageCount: 1 },
    { id: 'sess-2', title: 'Companion chat', pinned: true, status: 'active', updatedAt: new Date().toISOString(), messageCount: 1 },
    ...(includeController ? [{ id: controller, title: 'Renamed conversation', pinned: false, status: 'active', updatedAt: new Date().toISOString(), messageCount: 1 }] : []),
  ] }));
  await page.route('**/api/sessions/*/messages**', route => json(route, 200, { messages: [] }));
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

test('a protected Companion can take a separate request without carrying over its draft or history', async ({ authenticatedPage: page }) => {
  await setup(page);
  const requestId = 'independent-request';
  const protectedReply = 'This conversation holds strictly confidential content (protection level 4), which stays on local models.';
  await page.route(`**/api/sessions/${controller}/messages?**`, route => json(route, 200, {
    messages: [{ id: 'protected-reply', role: 'assistant', content: protectedReply }],
  }));
  const creations: unknown[] = [];
  await page.route('**/api/sessions', route => {
    if (route.request().method() !== 'POST') return route.fallback();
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
  const input = panel.getByRole('textbox', { name: 'Your request' });
  await expect(input).toHaveValue('');
  await expect(panel.getByText(protectedReply)).toHaveCount(0);
  await input.fill(request);
  await panel.getByRole('button', { name: 'Send request' }).click();
  await expect(panel.getByRole('button', { name: 'Retry send' })).toBeVisible();
  await expect(input).toHaveValue('');
  await panel.getByRole('button', { name: 'Retry send' }).click();
  await expect(panel.getByText('I can check that.')).toBeVisible();
  expect(creations).toEqual([{ title: 'New Chat', channelType: 'webchat', channelId: expect.any(String) }]);
  expect(sent).toHaveLength(2);
  expect(sent[0]).toEqual({ sessionId: requestId, message: request, outputMode: 'inline', turnId: expect.any(String) });
  expect(sent[1]).toEqual(sent[0]);

  await panel.getByRole('button', { name: 'Back to Companion chat' }).click();
  await expect(panel.getByText(protectedReply)).toBeVisible();
  await expect(panel.getByRole('textbox', { name: 'Message Companion' })).toHaveValue('Draft about the protected work');
  await panel.getByRole('button', { name: 'Resume request' }).click();
  await expect(panel.getByText('I can check that.')).toBeVisible();
  await expect(page).toHaveURL(/session=sess-1$/);
  await input.fill('Also include the seller and total price.');
  await panel.getByRole('link', { name: 'Open full chat' }).click();
  await expect(page.locator(`[data-chat-session="${requestId}"]`).getByPlaceholder('Send a message or change direction...'))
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
