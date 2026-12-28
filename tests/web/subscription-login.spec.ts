import type { Page } from '@playwright/test';
import { json, stubAllDefaults } from './fixtures/api-stubs';
import { expect, STUB_USER, test } from './fixtures/auth';

/**
 * The notices about CLI subscription logins (docs/CLI-AGENTS.md, "Subscription
 * logins and provider terms"): who sees which text, and that nothing is blocked.
 */

const cli = (name: string, modelId: string, cliAgent: Record<string, unknown> = {}, over: Record<string, unknown> = {}) => ({
  id: name, name, provider: 'cli', modelId, isEnabled: true, isDefault: false,
  supportsVision: false, supportsTools: false, supportsStreaming: false,
  contextWindow: 200_000, maxTokens: 16_384, topics: [], priority: 80,
  costPerInputToken: 0, costPerOutputToken: 0, metadata: { cliAgent }, ...over,
});
const CLAUDE = cli('claude', 'cli/claude-code');
const account = (id: string, over: Record<string, unknown> = {}) => ({
  id, username: id, email: null, isAdmin: false, isActive: true, installModels: false,
  totpEnabled: false, createdAt: '2026-12-01T12:00:00Z', lastLoginAt: null, ...over,
});
const ME = account(STUB_USER.id, { isAdmin: true, installModels: true });
const notice = (page: Page) => page.getByRole('note', { name: 'Shared subscription login' });

async function stub(page: Page, models: unknown[], users: unknown[]) {
  await stubAllDefaults(page);
  await page.route('**/api/models', (route) => json(route, 200, { models }));
  await page.route('**/api/models/cli/status', (route) => json(route, 200, { tools: [] }));
  await page.route('**/api/admin/users', (route) => json(route, 200, { users }));
}

test('one account sees the plain information on a CLI model and no warning', async ({ authenticatedPage: page }) => {
  await stub(page, [CLAUDE, cli('codex-key', 'cli/codex', { inheritApiKeys: true }), cli('glm', 'cli/glm')], [ME, account('gone', { isActive: false, installModels: true })]);
  const asked = page.waitForResponse('**/api/admin/users');
  await page.goto('/models');
  await asked;
  const info = page.getByRole('button', { name: /^About the .* login$/ });
  await expect(info).toHaveCount(1); // not for a model on the server's API keys, nor for GLM's own key
  const text = page.getByText('Claude Code runs on the login of this machine.');
  await expect(text).toBeHidden();
  await info.click();
  await expect(text).toBeVisible();
  await expect(notice(page)).toHaveCount(0);
});

test('a second account on the install models brings the warning, and dismissing it is remembered', async ({ authenticatedPage: page }) => {
  let models = [CLAUDE, cli('vibe', 'cli/vibe')];
  await stub(page, models, [ME, account('alex', { installModels: true })]);
  await page.route('**/api/models', (route) => json(route, 200, { models }));
  await page.goto('/models');
  await expect(notice(page)).toContainText('Claude Code and Mistral Vibe');
  await expect(notice(page)).toContainText('The terms of Anthropic do not allow making a personal account available to others');
  await expect(notice(page)).toContainText('Check whether the terms of Mistral allow this.');
  await expect(notice(page).getByRole('link')).toHaveAttribute('href', /CLI-AGENTS\.md#subscription-logins-and-provider-terms$/);
  await notice(page).getByRole('button', { name: 'Dismiss' }).click();
  await expect(notice(page)).toHaveCount(0);

  await page.reload();
  await expect(page.getByRole('heading', { name: 'vibe' })).toBeVisible();
  await expect(notice(page)).toHaveCount(0);

  models = [...models, cli('codex', 'cli/codex')];
  await page.reload();
  await expect(notice(page)).toContainText('Codex CLI');
});

test('a model shared with spaces warns although nobody else has the install models', async ({ authenticatedPage: page }) => {
  await stub(page, [cli('codex', 'cli/codex', { sharedUse: true }), CLAUDE], [ME, account('alex')]);
  await page.goto('/models');
  await expect(notice(page)).toContainText('your login for Codex CLI.');
  await expect(notice(page)).not.toContainText('Claude Code');
});

test('the Users page warns while an account is created and still creates it', async ({ authenticatedPage: page }) => {
  await stub(page, [CLAUDE], [ME]);
  let created: unknown;
  await page.route('**/api/admin/users', (route) => {
    if (route.request().method() !== 'POST') return json(route, 200, { users: [ME] });
    created = route.request().postDataJSON();
    return json(route, 201, account('alex', { installModels: true }));
  });
  await page.goto('/admin/users');
  await expect(page.getByRole('table', { name: 'Users' })).toBeVisible();
  await expect(notice(page)).toHaveCount(0);
  await page.getByRole('button', { name: 'New user', exact: true }).click();
  await expect(notice(page)).toContainText('Claude Code');
  await page.getByRole('textbox', { name: 'Username', exact: true }).fill('alex');
  await page.getByRole('button', { name: 'Create', exact: true }).click();
  await expect.poll(() => created).toMatchObject({ username: 'alex' });
});

test('a backup on the same login gets a note and is saved as chosen', async ({ authenticatedPage: page }) => {
  await stub(page, [CLAUDE, cli('claude-2', 'cli/claude'), cli('claude-key', 'cli/claude', { inheritApiKeys: true }), cli('codex', 'cli/codex')], [ME]);
  await page.route('**/api/topics', (route) => json(route, 200, { topics: [{
    value: 'build', label: 'Build', description: 'Code', kind: 'text', primaryModel: 'claude', backupModel: null,
    executorModel: null, temperature: null, maxTokens: null,
  }] }));
  let saved: unknown;
  await page.route('**/api/topics/build/binding', (route) => { saved = route.request().postDataJSON(); return json(route, 200, {}); });
  await page.route('**/api/topics/build/config', (route) => json(route, 200, {}));
  await page.goto('/topics');
  const card = page.getByTestId('topic-build');
  const backup = card.getByLabel('Backup');
  const same = page.getByTestId('same-login-build');
  await backup.selectOption('codex');
  await expect(same).toHaveCount(0);
  await backup.selectOption('claude-key');
  await expect(same).toHaveCount(0);
  await backup.selectOption('claude-2');
  await expect(same).toContainText('this machine\'s Claude Code login');
  await card.getByRole('button', { name: 'Save', exact: true }).first().click();
  await expect.poll(() => saved).toEqual({ primaryModel: 'claude', backupModel: 'claude-2' });
});

test('My models says what each CLI takes and accepts a Claude token', async ({ authenticatedPage: page }) => {
  await stub(page, [], [ME]);
  let sent: unknown;
  await page.route('**/api/me/models', (route) => {
    if (route.request().method() === 'POST') { sent = route.request().postDataJSON(); return json(route, 201, { model: {} }); }
    return json(route, 200, { models: [], providers: ['anthropic', 'cli'], topics: ['build'] });
  });
  await page.goto('/settings?tab=my-models');
  const form = page.getByRole('form', { name: 'Add a model' });
  await expect(form.getByLabel('API key')).toBeVisible();
  await expect(form.getByRole('link')).toHaveCount(0);
  await form.getByLabel('Provider').selectOption('cli');
  await expect(form).toContainText('can be Claude Code (cli/claude-code) or Codex (cli/codex)');
  await form.getByLabel('Model id').fill('cli/codex');
  await expect(form).toContainText('Use an OpenAI API key or sign in with your own ChatGPT account.');
  await form.getByLabel('Model id').fill('cli/claude-code');
  await expect(form).toContainText('An API key avoids the question.');
  await form.getByLabel('Short name').fill('mine');
  await form.getByLabel('Claude token or Anthropic API key').fill('sk-ant-oat01-test');
  await form.getByRole('button', { name: 'Add model' }).click();
  await expect.poll(() => sent).toMatchObject({ provider: 'cli', modelId: 'cli/claude-code', key: 'sk-ant-oat01-test' });
});

test('an Antigravity model offers every sign-in, with the information on the Google login', async ({ authenticatedPage: page }) => {
  const saved: Array<Record<string, unknown>> = [];
  let model = cli('agy', 'cli/antigravity', { effort: 'low' });
  await stub(page, [], [ME]);
  await page.route('**/api/models', (route) => json(route, 200, { models: [model] }));
  await page.route('**/api/models/agy', (route) => {
    const { metadata } = route.request().postDataJSON() as { metadata: { cliAgent: Record<string, unknown> } };
    saved.push(metadata.cliAgent);
    model = cli('agy', 'cli/antigravity', metadata.cliAgent);
    return json(route, 200, model);
  });
  await page.goto('/models');
  const choose = async (before: RegExp, next: RegExp) => {
    await page.getByTitle('Edit model').click();
    const signIn = page.getByRole('group', { name: 'Sign-in' });
    await expect(signIn.getByRole('radio')).toHaveCount(3);
    await expect(signIn.getByRole('radio', { name: before })).toBeChecked();
    const info = signIn.getByRole('button', { name: 'About the Antigravity login' });
    await info.click();
    await expect(signIn.getByText('Google permits running the unmodified Antigravity CLI from other tools.')).toBeVisible();
    await signIn.getByRole('radio', { name: next }).check();
    await page.getByRole('button', { name: 'Save Changes' }).click();
    await expect(signIn).toHaveCount(0);
  };
  const onCard = page.getByRole('button', { name: 'About the Antigravity login' });
  await expect(onCard).toHaveCount(1);
  await choose(/^Google account/, /^Google Cloud/);
  await expect(onCard).toHaveCount(0); // no subscription behind it any more
  await choose(/^Google Cloud/, /^Gemini API key/);
  await choose(/^Gemini API key/, /^Google account/);
  await expect(onCard).toHaveCount(1);
  expect(saved).toEqual([
    { effort: 'low', inheritApiKeys: false, signIn: 'google-cloud' },
    { effort: 'low', inheritApiKeys: true },
    { effort: 'low', inheritApiKeys: false },
  ]);
});
