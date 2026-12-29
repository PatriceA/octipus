import AxeBuilder from '@axe-core/playwright';
import { MODULES } from '../../src/modules';
import { buildPlan, TEXT_LANES } from '../../src/shared/onboarding/plan';
import type { OnboardingState } from '../../src/shared/onboarding/types';
import { test, expect, STUB_USER } from './fixtures/auth';
import { json, stubAllDefaults, workspaceProject } from './fixtures/api-stubs';

/** A fresh install, as its admin sees it. */
const fresh = (): OnboardingState => ({
  isAdmin: true,
  setupComplete: false,
  models: { chatAssigned: false, backgroundAssigned: false, textReady: false, embeddingReady: false, verifySeparate: false, names: [], modelConfigs: {}, providersWithKey: [], byTopic: {} },
  cliTools: [{ name: 'Claude Code', modelId: 'cli/claude-code', available: true }],
  ollama: { url: 'http://localhost:11434', reachable: false },
  workspaces: [{ id: 'w1', name: 'Personal', slug: 'personal', kind: 'personal', isDefault: true }],
  mailbox: null,
  oauthClients: { google: true, microsoft: false },
  channels: { configured: [], linked: [] },
  heartbeat: { serverEnabled: false, enabled: false, watchEmail: false, intervalMinutes: null, timezone: 'UTC' },
  permissions: { tasksWrite: 'ASK', messagingSend: 'ASK' },
  standingInstructions: false,
  roleAgents: [],
  pipelineTemplates: [{ id: 'tpl-research', name: 'Research & Analysis' }],
  mcpServers: [],
  workspaceRoot: null,
  // Every module on, as on an install from before modules (docs/MODULES.md).
  modules: { enabled: MODULES.map((m) => m.id), byUseCase: {} },
  progress: {},
});

const configuredModels = (overrides: Partial<OnboardingState['models']> = {}): OnboardingState['models'] => ({
  ...fresh().models, chatAssigned: true, backgroundAssigned: true, textReady: true, embeddingReady: true, ...overrides,
});

const SETUP_PATHS = /\/api\/(settings\/(batch|heartbeat\.enabled|ollama\.url|setup-complete)|models\/test|models|topics\/(assign-all|[^/]+\/binding)|tools\/permissions|heartbeat\/me|tasks\/role-agents|me\/workspaces|onboarding\/standing-instructions|auth\/oauth\/google\/authorize|modules\/enable|admin\/users)$/;

test.describe('onboarding guide', () => {
  let state: ReturnType<typeof fresh>;
  let calls: Array<{ method: string; path: string; body: unknown }>;
  let progress: unknown[];

  test.beforeEach(async ({ authenticatedPage: page }) => {
    await stubAllDefaults(page);
    state = fresh();
    calls = [];
    progress = [];
    await page.route('**/api/onboarding', (route) => route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(state) }));
    await page.route('**/api/onboarding/progress', async (route) => {
      if (route.request().method() === 'GET') return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(state.progress) });
      const body = route.request().postDataJSON();
      if (body.completed) state.progress = { ...state.progress, completedAt: '2026-10-22T12:00:00Z' };
      if (body.completed === false) delete state.progress.completedAt;
      progress.push(body);
      if (body.dismissed) state.progress = { ...state.progress, dismissed: true };
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(state.progress) });
    });
    await page.route(SETUP_PATHS, async (route) => {
      const req = route.request();
      const path = new URL(req.url()).pathname.replace(/^.*\/api/, '');
      // Only what the guide writes (and the sign-in start); the app's own reads go to the default stubs.
      if (req.method() === 'GET' && !path.endsWith('/authorize')) return route.fallback();
      const input = req.postData() ? req.postDataJSON() : undefined;
      calls.push({ method: req.method(), path, body: input });
      if (path === '/settings/batch') state.models.providersWithKey.push(...Object.keys(input.settings).map((key) => key.split('.')[0]));
      if (path === '/models') {
        state.models.names.push(input.name);
        state.models.modelConfigs = { ...state.models.modelConfigs, [input.name]: { provider: input.provider, modelId: input.modelId, enabled: true, connectionOverride: false } };
        if (input.provider === 'ollama') state.models.ollamaModels = {
          ...state.models.ollamaModels, [input.name]: { modelId: input.modelId, endpoint: input.endpoint, enabled: true },
        };
      }
      if (path === '/topics/assign-all') {
        state.models.byTopic = Object.fromEntries(TEXT_LANES.map((lane) => [lane, input.model]));
        Object.assign(state.models, { chatAssigned: true, backgroundAssigned: true, textReady: true });
      }
      if (path === '/settings/heartbeat.enabled') state.heartbeat.serverEnabled = input.value;
      if (path === '/tools/permissions' && input.toolId === 'tasks') state.permissions.tasksWrite = input.level;
      if (path === '/tools/permissions' && input.toolId === 'messaging') state.permissions.messagingSend = input.level;
      if (path === '/tasks/role-agents') state.roleAgents.push(input);
      const lane = /^\/topics\/([^/]+)\/binding$/.exec(path)?.[1];
      if (lane) state.models.byTopic[lane] = input.primaryModel;
      if (path === '/modules/enable') state.modules.enabled.push(...input.ids);
      if (path === '/settings/setup-complete') state.setupComplete = true;
      const body = path === '/models/test' ? { success: true, message: 'ok' } : path.endsWith('/authorize') ? { url: 'about:blank' } : { ok: true };
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(body) });
    });
  });

  test('a first visit: pick a use case, answer, review, and it sets things up', async ({ authenticatedPage: page }) => {
    await page.goto('/');
    const guide = page.getByTestId('onboarding');
    // The companion hosts it: it greets, and cheers what you add.
    const companion = guide.getByTestId('guide-companion');
    await expect(guide.getByTestId('guide-line')).toContainText("Tell me what we'll do together");
    await expect(companion).toHaveAttribute('data-state', 'idle');
    await guide.getByRole('checkbox', { name: /Run my company/ }).click();
    await expect(companion).toHaveAttribute('data-state', 'done');
    await expect(guide.getByTestId('guide-line')).toContainText('Run my company, lovely');
    await expect(companion).toHaveAttribute('data-state', 'listening');
    await guide.getByRole('button', { name: 'Continue' }).click();

    // Models: an Anthropic key.
    await expect(guide.locator('[data-section="models"]')).toBeVisible();
    await guide.locator('[data-question="models.key"] input').fill('sk-ant-test');
    // One section at a time: models, areas, chat, then the company.
    await guide.getByRole('button', { name: 'Next' }).click();
    await expect(guide.locator('[data-section="areas"]')).toBeVisible();
    await guide.getByRole('button', { name: 'Your company' }).click();
    await guide.locator('[data-question="company.name"] input').fill('Acme Design');
    await guide.locator('[data-question="company.about"] textarea').fill('A small design studio.');
    await guide.getByRole('radio', { name: /Every 30 minutes/ }).click();
    await guide.getByRole('button', { name: 'Mailbox and calendar' }).click();
    await guide.getByRole('button', { name: 'See my plan' }).click();

    const list = guide.getByRole('list', { name: 'What the guide will do' });
    await expect(list).toContainText('Store your Anthropic (Claude) API key');
    await expect(list).toContainText('Assign it to all five text lanes');
    await expect(list).toContainText('Connect your Google account');
    await expect(list).toContainText('Check your inbox every 30 minutes');
    await expect(list).toContainText('Turn on an agent for your ideas');
    // Secrets never go to the saved progress.
    expect(JSON.stringify(progress)).not.toContain('sk-ant-test');

    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    // The sign-in waits for the person; skip it.
    const connect = guide.locator('[data-step="connect:mailbox"]');
    await expect(connect).toHaveAttribute('data-status', 'waiting');
    // It waits for you, and says so.
    await expect(companion).toHaveAttribute('data-state', 'waiting');
    await expect(guide.getByTestId('guide-line')).toContainText('Your turn');
    await connect.getByRole('button', { name: 'Skip' }).click();
    await expect(guide.getByRole('status')).toContainText('skipped');

    expect(calls.find((c) => c.path === '/settings/batch')?.body).toEqual({ settings: { 'anthropic.apiKey': 'sk-ant-test' } });
    expect(calls.find((c) => c.path === '/topics/assign-all')?.body).toEqual({ model: 'anthropic claude-sonnet-5-5' });
    expect(calls.find((c) => c.path === '/tasks/role-agents')?.body).toEqual({ role: 'general', enabled: true, pipelineTemplate: 'tpl-research' });
    expect(String((calls.find((c) => c.path === '/onboarding/standing-instructions')?.body as { body: string }).body)).toContain('About Acme Design');
    // The inbox watch depended on the skipped sign-in: not turned on.
    expect(calls.some((c) => c.path === '/heartbeat/me')).toBe(false);
    await expect(guide.locator('[data-step="heartbeat:me"]')).toHaveAttribute('data-status', 'skipped');
    expect(progress.at(-1)).toMatchObject({ completed: false });
    // What was left can be finished from here: the plan comes back with it.
    await guide.getByRole('button', { name: 'Finish the rest' }).click();
    const again = guide.getByRole('list', { name: 'What the guide will do' });
    await expect(again).toContainText('Connect your Google account');
    // The role's server state confirms it was enabled during the last run.
    await expect(again).not.toContainText('Turn on an agent for your ideas');
    await expect(guide.getByRole('list', { name: 'Already set up' })).toContainText('The general agent is already enabled');
    if (process.env.ONBOARDING_SCREENSHOT) await page.screenshot({ path: process.env.ONBOARDING_SCREENSHOT, fullPage: true });
  });

  test('what is already set up is said, and not done again', async ({ authenticatedPage: page }) => {
    Object.assign(state, {
      models: configuredModels(),
      heartbeat: { ...state.heartbeat, serverEnabled: true },
      roleAgents: [{ role: 'research', enabled: true, pipelineTemplate: 'tpl-research' }],
      permissions: { tasksWrite: 'ALLOW', messagingSend: 'ASK' },
    });
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    await guide.getByRole('checkbox', { name: /Research and knowledge/ }).click();
    await guide.getByRole('button', { name: 'Continue' }).click();
    await expect(guide).toContainText('All five have a primary model.');
    await guide.getByRole('button', { name: 'Research', exact: true }).click();
    await expect(guide).toContainText('The research agent is already on.');
    await guide.getByRole('button', { name: 'See my plan' }).click();
    const list = guide.getByRole('list', { name: 'What the guide will do' });
    await expect(list).not.toContainText('research agent');
    await expect(list).toContainText('Mark the setup as done');
    // What was there before is listed as found, not silently dropped.
    const found = guide.getByRole('list', { name: 'Already set up' });
    await expect(found).toContainText('All five text lanes have a primary model');
    await expect(found).toContainText('Document search already has a model');
    await expect(found).toContainText('The research agent is already enabled');
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect(guide.locator('[data-step="role:research"]')).toHaveAttribute('data-status', 'done');
    expect(calls.some((c) => c.path === '/tasks/role-agents')).toBe(false);
  });

  test('finished before: the home page only links to it, and reads nothing more', async ({ authenticatedPage: page }) => {
    state.progress = { completedAt: '2026-10-01T09:00:00Z' };
    const fullReads: string[] = [];
    page.on('request', (r) => { if (new URL(r.url()).pathname === '/api/onboarding') fullReads.push(r.url()); });
    await page.goto('/');
    await expect(page.getByRole('link', { name: 'Setup guide' })).toBeVisible();
    expect(fullReads).toEqual([]);
  });

  test('finishing on the home page keeps the guide there for the next thing', async ({ authenticatedPage: page }) => {
    state.models = configuredModels();
    await page.goto('/');
    const guide = page.getByTestId('onboarding');
    await guide.getByRole('checkbox', { name: /Research and knowledge/ }).click();
    await guide.getByRole('button', { name: 'Continue' }).click();
    await guide.getByRole('button', { name: 'Research', exact: true }).click();
    await guide.getByRole('button', { name: 'See my plan' }).click();
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await guide.getByRole('button', { name: 'Set up something else' }).click();
    await expect(guide.getByRole('checkbox', { name: /Build software/ })).toBeVisible();
  });

  test('the plan review picks modules: the use case\'s are ticked, another can be added', async ({ authenticatedPage: page }) => {
    state.models = configuredModels();
    state.modules = {
      enabled: ['recall'],
      byUseCase: { research: [{ id: 'artifacts', title: 'Live artifacts' }, { id: 'recall', title: 'Recall' }] },
      available: MODULES.map((m) => ({ id: m.id, title: m.title, description: m.description })),
    } as typeof state.modules;
    await page.goto('/');
    const guide = page.getByTestId('onboarding');
    await guide.getByRole('checkbox', { name: /Research and knowledge/ }).click();
    await guide.getByRole('button', { name: 'Continue' }).click();
    await guide.getByRole('button', { name: 'Research', exact: true }).click();
    await guide.getByRole('button', { name: 'See my plan' }).click();
    const picker = guide.getByTestId('module-picker');
    await expect(picker.getByRole('checkbox', { name: 'Live artifacts' })).toBeChecked();
    // Research is the research plugin now, which the guide does not offer.
    await expect(picker.getByRole('checkbox', { name: 'Research jobs' })).toHaveCount(0);
    // On already: shown, and the guide does not switch it off.
    await expect(picker.getByRole('checkbox', { name: 'Recall' })).toBeDisabled();
    const business = picker.getByRole('checkbox', { name: 'Cases, contacts and records' });
    await expect(business).not.toBeChecked();
    await business.check();
    await expect(guide.locator('[data-plan-step="modules"]')).toContainText('Cases, contacts and records');
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect.poll(() => calls.find((c) => c.path === '/modules/enable')?.body).toEqual({ ids: ['artifacts', 'business'] });
  });

  test('images and audio: skipped by default, and planned when chosen', async ({ authenticatedPage: page }) => {
    state.models = configuredModels({ names: ['openai gpt-4o-mini'], providersWithKey: ['openai'] });
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    await guide.getByRole('checkbox', { name: /Build software/ }).click();
    await guide.getByRole('button', { name: 'Continue' }).click();
    await guide.getByRole('button', { name: 'Images & audio' }).click();
    const section = guide.locator('[data-section="media"]');
    await expect(section.locator('[data-question="media.images"]').getByRole('radio', { name: 'No' })).toBeChecked();
    await expect(section.getByRole('radio', { name: 'Not now' })).toBeChecked();
    await guide.getByRole('button', { name: 'Issue tracker' }).click();
    await guide.getByRole('button', { name: 'See my plan' }).click();
    const skipped = guide.getByRole('list', { name: 'What the guide will do' });
    await expect(skipped).not.toContainText('generate images');
    await expect(skipped).not.toContainText('speech to text');

    await guide.getByRole('button', { name: 'Change answers' }).click();
    await guide.getByRole('button', { name: 'Images & audio' }).click();
    await section.locator('[data-question="media.images"]').getByRole('radio', { name: 'Yes' }).click();
    await expect(section.getByRole('radio', { name: /OpenAI \(gpt-image-1\)/ })).toBeChecked();
    // The OpenAI key is already stored: no key asked.
    await expect(section.locator('[data-question="media.imageKey"]')).toHaveCount(0);
    await section.getByRole('radio', { name: /Yes, on this server/ }).click();
    await guide.getByRole('button', { name: 'Issue tracker' }).click();
    await guide.getByRole('button', { name: 'See my plan' }).click();
    const list = guide.getByRole('list', { name: 'What the guide will do' });
    await expect(list).toContainText('Add gpt-image-1 for drawing images');
    await expect(list).toContainText('Use gpt-image-1 to generate images');
    await expect(list).toContainText('Start installing faster-whisper (on this server) for speech to text');
    await expect(list).toContainText('Start installing Kokoro (on this server) for text to speech');
  });

  test('putting it away leaves a link on the home page', async ({ authenticatedPage: page }) => {
    await page.goto('/');
    await page.getByRole('button', { name: 'Put the setup guide away' }).click();
    await expect(page.getByRole('link', { name: 'Setup guide' })).toBeVisible();
    expect(progress).toContainEqual({ dismissed: true });
  });
  for (const theme of ['light', 'dark']) {
    test(`${theme} onboarding keeps choices and setup steps readable`, async ({ authenticatedPage: page }) => {
      await page.addInitScript(theme => localStorage.setItem('octipus-theme', theme), theme);
      await page.emulateMedia({ reducedMotion: 'reduce' });
      await page.goto('/onboarding');
      await expect(page.locator('html')).toHaveCSS('color-scheme', theme);
      await expect(page.getByRole('main', { name: 'Page content' })).toHaveCSS(
        'background-image', theme === 'light' ? 'none' : /desktop-ocean\.webp/,
      );
      const guide = page.getByTestId('onboarding');
      const basics = guide.getByRole('button', { name: 'Start with the basics' });
      await expect(basics).toBeVisible();
      await expect(basics).not.toHaveCSS('background-color', 'rgba(0, 0, 0, 0)');

      async function checkContrast() {
        const result = await new AxeBuilder({ page }).include('main[aria-label="Page content"]').withRules(['color-contrast']).analyze();
        expect(result.violations.flatMap(rule => rule.nodes.map(node => ({ target: node.target, detail: node.failureSummary })))).toEqual([]);
      }

      await guide.getByRole('checkbox', { name: /Run my company/ }).click();
      await checkContrast();
      await basics.click();
      await guide.getByRole('button', { name: 'See my plan' }).click();
      await expect(guide.getByRole('alert')).toContainText('API key');
      await checkContrast();
      await guide.locator('[data-question="models.key"] input').fill('test-key');
      await guide.getByRole('button', { name: 'See my plan' }).click();
      await expect(guide.getByRole('list', { name: 'What the guide will do' })).toBeVisible();
      await checkContrast();
    });
  }

  test('the centered basic route validates credentials and leads to a first chat', async ({ authenticatedPage: page }) => {
    await page.setViewportSize({ width: 1440, height: 1000 });
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    await expect(guide).toBeVisible();
    await expect(page.getByRole('link', { name: 'Back to Desktop' })).toHaveAttribute('href', '/');
    if (process.env.ONBOARDING_SCREENSHOT) await page.screenshot({ path: '/tmp/octipus-onboarding-start.png', fullPage: true });
    const parent = await page.getByRole('main', { name: 'Page content' }).boundingBox();
    const bounds = await guide.boundingBox();
    expect(bounds!.width).toBeLessThan(1000);
    expect(Math.abs((bounds!.x + bounds!.width / 2) - (parent!.x + parent!.width / 2))).toBeLessThan(2);
    await guide.getByRole('button', { name: 'Start with the basics' }).focus();
    await page.keyboard.press('Space');
    await expect(guide.getByRole('heading', { name: 'AI models' })).toBeFocused();
    await expect(guide.getByRole('button', { name: 'Areas of work' })).toHaveCount(0);
    const apiSource = guide.getByRole('radio', { name: 'With an API key' });
    const cliSource = guide.getByRole('radio', { name: /^Through a coding CLI/ });
    await apiSource.focus();
    await page.keyboard.press('ArrowRight');
    await expect(cliSource).toBeFocused();
    await expect(cliSource).toBeChecked();
    await page.keyboard.press('ArrowLeft');
    await expect(apiSource).toBeChecked();
    await guide.getByRole('button', { name: 'See my plan' }).click();
    const error = guide.getByRole('alert');
    await expect(error).toContainText('API key');
    await expect(error).toBeFocused();
    const keyInput = guide.getByLabel('Paste the API key', { exact: true });
    await expect(keyInput).toHaveAttribute('aria-invalid', 'true');
    await expect(keyInput).toHaveAccessibleDescription(/Add your provider’s API key/);
    await guide.locator('[data-question="models.key"] input').fill('old-provider-key');
    await guide.getByRole('radio', { name: 'OpenAI', exact: true }).click();
    await expect(guide.locator('[data-question="models.key"] input')).toHaveValue('');
    await expect(guide.locator('[data-question="models.modelId"] input')).toHaveValue('gpt-4o-mini');
    await guide.locator('[data-question="models.key"] input').fill('test-key');
    await guide.getByRole('button', { name: 'See my plan' }).click();
    if (process.env.ONBOARDING_SCREENSHOT) await page.screenshot({ path: '/tmp/octipus-onboarding-basics.png', fullPage: true });
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect(guide.getByRole('link', { name: 'Ask something else' })).toBeVisible();
    expect(calls.findIndex((c) => c.path === '/models/test')).toBeLessThan(calls.findIndex((c) => c.path === '/topics/assign-all'));
    await expect.poll(() => progress.at(-1)).toMatchObject({ completed: true });
    expect(JSON.stringify(progress)).not.toContain('test-key');
    await page.setViewportSize({ width: 390, height: 844 });
    await expect(guide).toBeVisible();
    await page.evaluate(() => { localStorage.setItem('octipus-theme', 'dark'); window.dispatchEvent(new Event('octipus-theme-change')); });
    await expect(page.locator('html')).toHaveClass(/dark/);
    await expect(guide.getByRole('link', { name: 'Ask something else' })).toHaveCSS('background-color', 'rgb(156, 215, 199)');
    await expect(guide.getByRole('button', { name: 'Set up something else' })).toHaveCSS('color', 'rgb(224, 233, 237)');
    if (process.env.ONBOARDING_SCREENSHOT) await page.screenshot({ path: '/tmp/octipus-onboarding-mobile-dark.png', fullPage: true });
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
  });

  test('the end offers first tasks that fit what is set up now', async ({ authenticatedPage: page }) => {
    state.models.chatAssigned = true;
    state.models.names = ['main'];
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    await guide.getByRole('checkbox', { name: /Build software/ }).click();
    await guide.getByRole('button', { name: 'Continue' }).click();
    const plan = guide.getByRole('button', { name: 'See my plan' });
    while (!(await plan.isVisible())) await guide.getByRole('button', { name: 'Next' }).click();
    await plan.click();
    // The run connects the folder; the mailbox stays unconnected.
    (state as { workspaceRoot: string | null }).workspaceRoot = '/home/me/code';
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    const tasks = guide.getByRole('list', { name: 'First tasks' });
    while (!(await tasks.isVisible())) {
      const skip = guide.getByRole('button', { name: /Skip|Later/ }).first();
      if (await skip.isVisible()) await skip.click();
      await page.waitForTimeout(50);
    }
    await expect(tasks.getByRole('link')).toHaveCount(4);
    await expect(tasks).toContainText('Explain one of my projects');
    await expect(tasks).toContainText('Fix one open issue');
    await expect(tasks).not.toContainText('Brief me on today');
    const href = new URL(await tasks.getByRole('link', { name: /Plan my week/ }).getAttribute('href') ?? '', 'http://x');
    expect(href.pathname).toBe('/chat');
    expect(href.searchParams.get('new')).toBe('1');
    expect(href.searchParams.get('prompt')).toMatch(/^Help me plan my week/);
    await expect(guide.getByRole('link', { name: 'Ask something else' })).toBeVisible();
  });

  test('a failed model check blocks assignment and completion', async ({ authenticatedPage: page }) => {
    await page.route('**/api/models/test', (route) => route.fulfill({ json: { success: false, error: 'Provider rejected the API key. Check your account.' } }));
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    await guide.getByRole('button', { name: 'Start with the basics' }).click();
    await guide.locator('[data-question="models.key"] input').fill('bad-key');
    await guide.getByRole('button', { name: 'See my plan' }).click();
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect(guide.getByRole('heading', { name: 'Nearly there' })).toBeVisible();
    await expect(guide.locator('[data-step="test:main"]')).toHaveAttribute('data-status', 'failed');
    expect(calls.some((c) => c.path === '/topics/assign-all')).toBe(false);
    expect(calls.some((c) => c.path === '/settings/setup-complete')).toBe(false);
    await expect.poll(() => progress.at(-1)).toMatchObject({ completed: false });
  });

  test('an everyday-only model supports chat while other lanes and search are off', async ({ authenticatedPage: page }) => {
    state.models = { ...fresh().models, chatAssigned: true, byTopic: { everyday: 'main' }, connection: { provider: 'openai', modelId: 'main' } };
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    await guide.getByRole('button', { name: 'Start with the basics' }).click();
    await expect(guide).toContainText('Some lanes lack a primary model.');
    await expect(guide).toContainText('Off. An embedding model is needed.');
    await guide.getByRole('button', { name: 'See my plan' }).click();
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect(guide.getByRole('heading', { name: 'Done' })).toBeVisible();
    await expect(guide).toContainText('The selected model answered its connection test.');
    await expect(guide).toContainText('Background lane unassigned.');
    expect(calls.some((call) => call.path === '/topics/assign-all')).toBe(false);
  });

  for (const override of [{ endpoint: 'http://127.0.0.1:9/v1' }, { apiKeyRef: 'env:TEST_MODEL_KEY' }]) {
    test(`keeping a preset with a ${Object.keys(override)[0]} override leaves its connection untested`, async ({ authenticatedPage: page }) => {
      state.setupComplete = true;
      state.models = { ...fresh().models, chatAssigned: true, connection: { provider: 'openai', modelId: 'main', ...override } };
      await page.goto('/onboarding');
      const guide = page.getByTestId('onboarding');
      await guide.getByRole('button', { name: 'Start with the basics' }).click();
      await guide.getByRole('button', { name: 'See my plan' }).click();
      await expect(guide.getByRole('list', { name: 'Already set up' })).toContainText('This connection stays untested');
      await guide.getByRole('button', { name: 'Recheck setup' }).click();
      await expect(guide.getByRole('heading', { name: 'Done' })).toBeVisible();
      await expect(guide).toContainText('Chat connection untested in this run.');
      expect(calls).toEqual([]);
    });
  }

  test('a kept connection changed during the probe cannot finish setup', async ({ authenticatedPage: page }) => {
    state.models = { ...fresh().models, chatAssigned: true, connection: { provider: 'openai', modelId: 'main' } };
    await page.route('**/api/models/test', (route) => {
      delete state.models.connection;
      return route.fulfill({ json: { success: true } });
    });
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    await guide.getByRole('button', { name: 'Start with the basics' }).click();
    await guide.getByRole('button', { name: 'See my plan' }).click();
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect(guide.getByRole('heading', { name: 'Nearly there' })).toBeVisible();
    await expect(guide.locator('[data-step="check:setup"]')).toContainText('The saved chat connection changed');
    expect(calls.some((call) => call.path === '/settings/setup-complete')).toBe(false);
  });

  for (const existing of [
    { source: 'API', name: 'anthropic claude-sonnet-5-5', saved: { provider: 'openai', modelId: 'claude-sonnet-5-5', enabled: true, connectionOverride: false } },
    { source: 'CLI', name: 'Claude Code CLI', saved: { provider: 'cli', modelId: 'cli/codex', enabled: true, connectionOverride: false } },
    { source: 'unknown', name: 'anthropic claude-sonnet-5-5', saved: undefined },
  ]) {
    test(`an existing ${existing.source} row with an unconfirmed identity blocks reuse`, async ({ authenticatedPage: page }) => {
      state.models.names = [existing.name];
      state.models.providersWithKey = ['anthropic'];
      if (existing.saved) state.models.modelConfigs = { [existing.name]: existing.saved };
      await page.goto('/onboarding');
      const guide = page.getByTestId('onboarding');
      await guide.getByRole('button', { name: 'Start with the basics' }).click();
      if (existing.source === 'CLI') await guide.getByRole('radio', { name: /Through a coding CLI/ }).click();
      await guide.getByRole('button', { name: 'See my plan' }).click();
      await expect(guide.getByRole('list', { name: 'Needs action' })).toContainText(`Review the existing model "${existing.name}"`);
      await guide.getByRole('button', { name: 'Recheck setup' }).click();
      await expect(guide.getByRole('heading', { name: 'Nearly there' })).toBeVisible();
      expect(calls).toEqual([]);
    });
  }

  test('a matching enabled API row can be tested and reused', async ({ authenticatedPage: page }) => {
    const name = 'anthropic claude-sonnet-5-5';
    state.models.names = [name];
    state.models.providersWithKey = ['anthropic'];
    state.models.modelConfigs = { [name]: { provider: 'anthropic', modelId: 'claude-sonnet-5-5', enabled: true, connectionOverride: false } };
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    await guide.getByRole('button', { name: 'Start with the basics' }).click();
    await guide.getByRole('button', { name: 'See my plan' }).click();
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect(guide.getByRole('heading', { name: 'Done' })).toBeVisible();
    expect(calls.some((call) => call.path === '/models')).toBe(false);
    expect(calls.find((call) => call.path === '/topics/assign-all')?.body).toEqual({ model: name });
  });

  test('a member goes directly to a draft and can reopen the guide from Home', async ({ authenticatedPage: page }) => {
    state.isAdmin = false;
    state.models.chatAssigned = true;
    await page.route('**/api/auth/me', (route) => json(route, 200, { ...STUB_USER, isAdmin: false, installModels: true }));
    let created = false;
    const session = { id: 'first-task', title: 'New Chat', status: 'active', updatedAt: new Date().toISOString(), messageCount: 0 };
    await page.route('**/api/sessions', (route) => {
      if (route.request().method() === 'POST') {
        created = true;
        return json(route, 200, session);
      }
      return json(route, 200, { sessions: created ? [session] : [] });
    });
    const sent: string[] = [];
    page.on('request', (request) => { if (request.method() === 'POST' && /\/api\/(chat|sessions\/[^/]+\/messages)/.test(request.url())) sent.push(request.url()); });
    page.on('websocket', (socket) => socket.on('framesent', ({ payload }) => { if (String(payload).includes('chat.send')) sent.push(String(payload)); }));
    // A laptop viewport and the effective CSS viewport at 150% browser zoom.
    await page.setViewportSize({ width: 1366, height: 768 });
    await page.goto('/');
    const start = page.getByRole('button', { name: 'Start a chat' });
    const reopen = page.getByRole('link', { name: 'Getting started', exact: true });
    await expect(start).toBeInViewport({ ratio: 1 });
    await expect(reopen).toBeInViewport({ ratio: 1 });
    await page.setViewportSize({ width: 911, height: 512 });
    await expect(start).toBeInViewport({ ratio: 1 });
    await expect(reopen).toBeInViewport({ ratio: 1 });
    await reopen.focus();
    await page.keyboard.press('Enter');
    await expect(page.getByRole('heading', { name: 'Getting started' })).toBeFocused();
    const guide = page.getByTestId('onboarding');
    await expect(guide.getByRole('heading', { name: 'Try your first task' })).toBeVisible();
    await expect(guide).toContainText('Your account has a chat model assigned.');
    await expect(guide.getByRole('button', { name: 'Start with the basics' })).toHaveCount(0);
    await expect(guide.getByRole('link', { name: 'Topic assignments' })).toHaveCount(0);
    await expect(guide.getByRole('link', { name: 'Accounts & services' })).toHaveAttribute('href', '/settings?tab=integrations');
    await expect(guide.getByRole('link', { name: 'Workspace setup' })).toHaveAttribute('href', '/workspace-setup');
    const first = guide.getByRole('list', { name: 'First tasks' }).getByRole('link', { name: /^Plan my week/ });
    const href = new URL(await first.getAttribute('href') ?? '', 'http://x');
    expect(href.pathname).toBe('/chat');
    expect(href.searchParams.get('new')).toBe('1');
    expect(href.searchParams.get('prompt')).toMatch(/^Help me plan my week/);
    await first.click();
    await page.getByRole('button', { name: 'Create Session', exact: true }).click();
    await expect(page.getByRole('textbox', { name: /message/i })).toHaveValue(/^Help me plan my week/);
    expect(sent).toEqual([]);
    expect(calls).toEqual([]);
    expect(progress).toEqual([]);
  });

  test('a member with no model sees who can help and rechecks after access is granted', async ({ authenticatedPage: page }) => {
    state.isAdmin = false;
    await page.route('**/api/auth/me', (route) => json(route, 200, { ...STUB_USER, isAdmin: false, installModels: true }));
    await page.setViewportSize({ width: 911, height: 512 });
    await page.goto('/');
    const help = page.getByRole('link', { name: 'Get help starting a chat' });
    await expect(help).toBeInViewport({ ratio: 1 });
    await expect(page.getByRole('button', { name: 'Start a chat' })).toHaveCount(0);
    await help.click();
    const guide = page.getByTestId('onboarding');
    await expect(guide).toContainText('Ask your Octipus administrator to give your account a chat model.');
    const models = guide.getByRole('link', { name: 'My models' });
    await expect(models).toHaveAttribute('href', '/settings?tab=my-models');
    await expect(guide.getByRole('list', { name: 'First tasks' })).toHaveCount(0);
    await models.click();
    await expect(page.getByRole('heading', { name: 'My models' })).toBeVisible();
    await page.goBack();
    await expect(guide.getByRole('heading', { name: 'Chat needs a model' })).toBeVisible();
    state.models.chatAssigned = true;
    await guide.getByRole('button', { name: 'Recheck chat access' }).click();
    await expect(guide.getByRole('heading', { name: 'Try your first task' })).toBeFocused();
    await expect(guide.getByRole('list', { name: 'First tasks' })).toBeVisible();
    expect(calls).toEqual([]);
    expect(progress).toEqual([]);
  });

  test('a member restricted to personal models gets their own setup action', async ({ authenticatedPage: page }) => {
    state.isAdmin = false;
    await page.route('**/api/auth/me', (route) => json(route, 200, { ...STUB_USER, isAdmin: false, installModels: false }));
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    await expect(guide).toContainText('Add a model in My models and select the everyday lane');
    await expect(guide.getByRole('link', { name: 'My models' })).toHaveAttribute('href', '/settings?tab=my-models');
    await expect(guide).not.toContainText('Ask your Octipus administrator');
  });

  test('a new sign-in loads personal model access before showing recovery advice', async ({ unauthenticatedPage: page }) => {
    let signedIn = false;
    const user = { ...STUB_USER, isAdmin: false };
    await page.route('**/api/**', (route) => json(route, 200, {}));
    await stubAllDefaults(page);
    await page.route('**/api/auth/me', (route) => signedIn ? json(route, 200, { ...user, installModels: false }) : json(route, 401, { error: 'Not authenticated' }));
    await page.route('**/api/auth/login', (route) => {
      signedIn = true;
      return json(route, 200, { token: 'member-session', user, returnTo: '/onboarding' });
    });
    await page.route('**/api/onboarding', (route) => json(route, 200, { ...fresh(), isAdmin: false }));
    await page.goto('/login?returnTo=%2Fonboarding');
    await page.getByPlaceholder('alice').fill(user.username);
    await page.getByPlaceholder('••••••••').first().fill('Test password from fixture');
    await page.locator('form').getByRole('button', { name: /sign in/i }).click();
    const guide = page.getByTestId('onboarding');
    await expect(guide).toContainText('Your account uses its own models.');
    await expect(guide).not.toContainText('Ask your Octipus administrator to give your account a chat model');
  });

  test('personal mailboxes opened from a shared space use the personal workspace', async ({ authenticatedPage: page }) => {
    state.isAdmin = false;
    const space = { id: 'team', slug: 'team', name: 'Team', role: 'editor', memberCount: 2, archivedAt: null, createdBy: null, createdAt: '2026-12-01T00:00:00Z', funding: 'own', sponsorUserId: null, sponsorModels: [] };
    await page.addInitScript(() => localStorage.setItem('octipus.activeWorkspace', 'team'));
    await page.route('**/api/auth/me', (route) => json(route, 200, { ...STUB_USER, isAdmin: false }));
    await page.route('**/api/spaces', (route) => json(route, 200, { spaces: [space] }));
    await page.route('**/api/spaces/team', (route) => json(route, 200, space));
    const mailScopes: Array<string | undefined> = [];
    await page.route('**/api/mail/accounts', (route) => {
      mailScopes.push(route.request().headers()['x-octipus-workspace']);
      return json(route, 200, []);
    });
    await page.goto('/onboarding');
    const mail = page.getByTestId('onboarding').getByRole('link', { name: 'Mailboxes' });
    await expect(mail).toHaveAttribute('href', '/settings?tab=mailboxes&workspace=ws-1');
    await mail.click();
    await expect(page.getByRole('heading', { name: 'Mailboxes' })).toBeVisible();
    await expect(page.getByRole('button', { name: 'Add mailbox' })).toBeVisible();
    expect(mailScopes).toEqual(['ws-1']);
  });

  test('ordinary chat uses the workspace role model before its everyday default', async ({ authenticatedPage: page }) => {
    state.isAdmin = false;
    await page.route('**/api/auth/me', (route) => json(route, 200, { ...STUB_USER, isAdmin: false }));
    let modelAvailable = true;
    await page.route('**/api/me/workspaces/ws-1/project', (route) => json(route, 200, workspaceProject('ws-1', { models: [
      { scope: 'topic', name: 'everyday', slot: 'primary', modelName: 'Workspace everyday', available: true, reason: null },
      { scope: 'role', name: 'general', slot: 'primary', modelName: 'Workspace chat', available: modelAvailable, reason: modelAvailable ? null : 'The model was disabled.' },
    ] })));
    await page.goto('/');
    await expect(page.getByRole('button', { name: 'Start a chat' })).toBeVisible();
    await page.getByRole('link', { name: 'Getting started', exact: true }).click();
    const guide = page.getByTestId('onboarding');
    await expect(guide).toContainText('Your workspace has a chat model assigned.');
    await expect(guide.getByRole('list', { name: 'First tasks' })).toBeVisible();
    modelAvailable = false;
    state.models.chatAssigned = true;
    await page.reload();
    const error = guide.getByRole('alert');
    await expect(error).toContainText('The model was disabled.');
    await expect(error.getByRole('link', { name: 'Workspace setup' })).toHaveAttribute('href', '/workspace-setup');
    await expect(guide.getByRole('list', { name: 'First tasks' })).toHaveCount(0);
    await expect(guide.getByRole('link', { name: 'Open chat' })).toBeVisible();
  });

  test('a failed workspace model read keeps chat reachable', async ({ authenticatedPage: page }) => {
    state.isAdmin = false;
    await page.route('**/api/auth/me', (route) => json(route, 200, { ...STUB_USER, isAdmin: false }));
    await page.route('**/api/me/workspaces/ws-1/project', (route) => json(route, 500, { error: 'Workspace models are unavailable' }));
    await page.goto('/');
    await expect(page.getByRole('button', { name: 'Start a chat' })).toBeVisible();
    await page.getByRole('link', { name: 'Getting started', exact: true }).click();
    const guide = page.getByTestId('onboarding');
    await expect(guide.getByRole('alert')).toContainText('Workspace models are unavailable');
    await expect(guide.getByRole('link', { name: 'Open chat' })).toBeVisible();
  });

  test('an assigned model with expired credentials cannot make setup complete', async ({ authenticatedPage: page }) => {
    state.models = configuredModels({ connection: { provider: 'openai', modelId: 'main' } });
    await page.route('**/api/models/test', (route) => route.fulfill({ json: { success: false, error: 'Credentials expired' } }));
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    await guide.getByRole('button', { name: 'Start with the basics' }).click();
    await guide.getByRole('button', { name: 'See my plan' }).click();
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect(guide.getByRole('heading', { name: 'Nearly there' })).toBeVisible();
    await expect(guide).toContainText('Model assigned. Model connection check failed.');
    await expect(guide).toContainText('Credentials expired');
    await expect(guide.getByRole('list', { name: 'First tasks' })).toHaveCount(0);
    expect(calls.some((call) => call.path === '/settings/setup-complete')).toBe(false);
  });

  test('search readiness needs a passing self-check', async ({ authenticatedPage: page }) => {
    state.models = configuredModels();
    await page.route('**/api/knowledge/readiness', (route) => route.fulfill({ status: 503, json: { ready: false, reason: 'Embedding provider is offline' } }));
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    await guide.getByRole('button', { name: 'Start with the basics' }).click();
    await guide.getByRole('button', { name: 'See my plan' }).click();
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect(guide.getByRole('heading', { name: 'Nearly there' })).toBeVisible();
    await expect(guide).toContainText('Embedding model assigned. The self-check did not pass.');
    await expect(guide.locator('[data-step="check:setup"]')).toContainText('Embedding provider is offline');
    expect(calls.some((call) => call.path === '/settings/setup-complete')).toBe(false);
  });

  test('an administrator sees a module prerequisite, then rechecks when it is resolved', async ({ authenticatedPage: page }) => {
    state.models = configuredModels();
    state.progress.answers = { 'research.roleAgent': false };
    state.modules = { enabled: [], byUseCase: { research: [{ id: 'artifacts', title: 'Live artifacts' }] },
      available: [{ id: 'artifacts', title: 'Live artifacts', description: 'Compose artifacts', blocked: 'A required service is offline.' }] };
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    await guide.getByRole('checkbox', { name: /Research and knowledge/ }).click();
    await guide.getByRole('button', { name: 'Continue' }).click();
    await guide.getByRole('button', { name: 'Research', exact: true }).click();
    await expect(guide.getByRole('heading', { name: 'Research', exact: true })).toBeFocused();
    await expect(guide.getByRole('navigation', { name: 'Setup steps' })).not.toContainText('✓');
    await expect(guide).toContainText('0 sections reviewed');
    await guide.getByRole('button', { name: 'See my plan' }).click();
    const action = guide.getByRole('list', { name: 'Needs action' });
    await expect(action).toContainText('A required service is offline.');
    await expect(action.getByRole('link', { name: 'Modules' })).toHaveAttribute('href', '/settings?tab=modules');
    await expect(guide.getByRole('list', { name: 'Already set up' })).not.toContainText('Live artifacts');
    let release = () => {};
    const response = new Promise<void>((resolve) => { release = resolve; });
    const failCheck = async (route: Parameters<typeof json>[0]) => {
      await response;
      return json(route, 503, { error: 'Could not read the current setup' });
    };
    await page.route('**/api/onboarding', failCheck);
    try {
      await guide.getByRole('button', { name: 'Recheck setup' }).click();
      await expect(guide.locator('[data-step="check:setup"]')).toHaveAttribute('data-status', 'running');
      await expect(guide.locator('[data-step="modules:artifacts"]')).toHaveAttribute('data-status', 'blocked');
      const done = await guide.locator('[data-step][data-status="done"]').count();
      await expect(guide.getByText(new RegExp(`^${done} of \\d+ done$`))).toBeVisible();
    } finally {
      release();
    }
    await expect(guide.getByRole('heading', { name: 'Nearly there' })).toBeVisible();
    await expect(guide.locator('[data-step="modules:artifacts"]')).toHaveAttribute('data-status', 'blocked');
    await expect(guide.locator('[data-step="check:setup"]')).toContainText('Could not read the current setup');
    await expect.poll(() => progress.at(-1)).toMatchObject({ completed: false });
    expect(calls.some((call) => call.path === '/modules/enable' || call.path === '/settings/setup-complete')).toBe(false);
    await page.unroute('**/api/onboarding', failCheck);
    state.modules.available = [{ id: 'artifacts', title: 'Live artifacts', description: 'Compose artifacts' }];
    await guide.getByRole('button', { name: 'Finish the rest' }).click();
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect(guide.getByRole('heading', { name: 'Done' })).toBeVisible();
    await expect.poll(() => progress.at(-1)).toMatchObject({ completed: true });
  });

  test('the member guide respects the disabled mailbox and chat channels', async ({ authenticatedPage: page }) => {
    state.isAdmin = false;
    state.models = configuredModels();
    state.mailbox = 'google';
    const disabled = new Set(['inbox', 'mail', 'channels']);
    const modules = MODULES.map((module) => ({ ...module, on: !disabled.has(module.id), requiredBy: [] }));
    state.modules.enabled = modules.filter((module) => module.on).map((module) => module.id);
    await page.route('**/api/auth/me', (route) => json(route, 200, { ...STUB_USER, isAdmin: false }));
    await page.route('**/api/modules', (route) => json(route, 200, { modules, enabled: state.modules.enabled, capabilities: [] }));
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    const tasks = guide.getByRole('list', { name: 'First tasks' });
    await expect(tasks.getByRole('link')).toHaveCount(2);
    await expect(tasks).not.toContainText('Brief me on today');
    await expect(guide.getByRole('link', { name: 'Mailboxes' })).toHaveCount(0);
    await expect(guide.getByRole('link', { name: 'Channels' })).toHaveCount(0);
    await expect(guide.getByRole('link', { name: 'Modules' })).toHaveCount(0);
    expect(calls).toEqual([]);
    expect(progress).toEqual([]);
  });

  for (const keepChat of [false, true]) {
    test(`confirms a CLI build override ${keepChat ? 'while keeping chat' : 'after assigning an API chat model'}`, async ({ authenticatedPage: page }) => {
      if (keepChat) state.models = { ...fresh().models, chatAssigned: true, byTopic: { everyday: 'existing chat' } };
      state.progress.answers = { 'dev.roleAgent': false, 'models.verify': false };
      await page.goto('/onboarding');
      const guide = page.getByTestId('onboarding');
      await guide.getByRole('checkbox', { name: /Build software/ }).click();
      await guide.getByRole('button', { name: 'Continue' }).click();
      if (!keepChat) await guide.locator('[data-question="models.key"] input').fill('test-key');
      await guide.getByRole('button', { name: 'Issue tracker' }).click();
      await guide.getByRole('button', { name: 'See my plan' }).click();
      await guide.getByRole('button', { name: 'Go, set it up' }).click();
      await expect(guide.getByRole('heading', { name: 'Done' })).toBeVisible();
      expect(state.models.byTopic.build).toBe('Claude Code CLI');
      expect(state.models.byTopic.everyday).toBe(keepChat ? 'existing chat' : 'anthropic claude-sonnet-5-5');
    });
  }

  test('an enabled role with a denied tasks permission stays blocked until that permission is allowed', async ({ authenticatedPage: page }) => {
    state.models = configuredModels();
    state.heartbeat.serverEnabled = true;
    state.permissions.tasksWrite = 'DENY';
    state.roleAgents = [{ role: 'research', enabled: true, pipelineTemplate: 'tpl-research' }];
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    await guide.getByRole('checkbox', { name: /Research and knowledge/ }).click();
    await guide.getByRole('button', { name: 'Continue' }).click();
    await guide.getByRole('button', { name: 'Research', exact: true }).click();
    await guide.getByRole('button', { name: 'See my plan' }).click();
    const action = guide.getByRole('list', { name: 'Needs action' });
    await expect(action).toContainText('The current permission is DENY');
    await expect(action.getByRole('link', { name: 'Permissions' })).toHaveAttribute('href', '/permissions');
    await guide.getByRole('button', { name: 'Recheck setup' }).click();
    await expect(guide.getByRole('heading', { name: 'Nearly there' })).toBeVisible();
    await expect(guide.locator('[data-step="check:setup"]')).toContainText('Tasks → Write set to Allow');
    expect(calls.some((call) => call.path === '/tools/permissions' || call.path === '/settings/setup-complete')).toBe(false);
    state.permissions.tasksWrite = 'ALLOW';
    await guide.getByRole('button', { name: 'Finish the rest' }).click();
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect(guide.getByRole('heading', { name: 'Done' })).toBeVisible();
  });

  test('product-only calendar setup requires the inbox module and withholds the briefing when it is off', async ({ authenticatedPage: page }) => {
    state.isAdmin = false;
    state.models = configuredModels();
    state.heartbeat.serverEnabled = true;
    state.mailbox = 'google';
    state.modules.enabled = state.modules.enabled.filter((id) => id !== 'inbox');
    state.progress.answers = { 'product.roleAgent': false, 'product.calendar': true };
    await page.route('**/api/auth/me', (route) => json(route, 200, { ...STUB_USER, isAdmin: false }));
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    await expect(guide.getByRole('list', { name: 'First tasks' })).not.toContainText('Brief me on today');
    await guide.getByRole('link', { name: 'Personal setup guide' }).click();
    await expect(guide.getByRole('button', { name: 'Start with the basics' })).toHaveCount(0);
    await expect(guide.getByRole('button', { name: 'Import your setup' })).toHaveCount(0);
    await guide.getByRole('checkbox', { name: /Product management/ }).click();
    await guide.getByRole('button', { name: 'Continue' }).click();
    await guide.getByRole('button', { name: 'Mailbox and calendar' }).click();
    await guide.getByRole('button', { name: 'See my plan' }).click();
    await expect(guide.getByRole('list', { name: 'Needs action' })).toContainText('Turn on Email inbox');
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect(guide.getByRole('heading', { name: 'Nearly there' })).toBeVisible();
    await expect(guide.locator('[data-step="heartbeat:me"]')).toHaveAttribute('data-status', 'skipped');
    await expect(guide.getByTestId('module-picker')).toHaveCount(0);
    expect(calls.some((call) => call.path === '/heartbeat/me')).toBe(false);
  });

  test('the CLI connection check discloses a test message and possible usage charges', async ({ authenticatedPage: page }) => {
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    await guide.getByRole('button', { name: 'Start with the basics' }).click();
    await guide.getByRole('radio', { name: /Through a coding CLI/ }).click();
    await guide.getByRole('button', { name: 'See my plan' }).click();
    await expect(guide.locator('[data-plan-step="test:main"]')).toContainText('Sends a short test message through the selected connection. Provider usage charges may apply.');
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect(guide.getByRole('heading', { name: 'Done' })).toBeVisible();
    await expect(guide).toContainText('The selected model answered its connection test.');
  });

  test('a successful assignment response requires confirmation from the server', async ({ authenticatedPage: page }) => {
    await page.route('**/api/topics/assign-all', (route) => route.fulfill({ json: { ok: true } }));
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    await guide.getByRole('button', { name: 'Start with the basics' }).click();
    await guide.locator('[data-question="models.key"] input').fill('test-key');
    await guide.getByRole('button', { name: 'See my plan' }).click();
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect(guide.getByRole('heading', { name: 'Nearly there' })).toBeVisible();
    await expect(guide.locator('[data-step="check:setup"]')).toContainText('A chat model is still missing.');
    await expect.poll(() => progress.at(-1)).toMatchObject({ completed: false });
    expect(calls.some((call) => call.path === '/settings/setup-complete')).toBe(false);
  });

  for (const sameEndpoint of [false, true]) {
    test(`an existing Ollama row ${sameEndpoint ? 'can be reused at the same endpoint' : 'blocks setup at a different endpoint'}`, async ({ authenticatedPage: page }) => {
      const name = 'ollama qwen3:8b';
      const endpoint = 'http://127.0.0.1:21434';
      state.models.names.push(name);
      state.models.modelConfigs = { [name]: { provider: 'ollama', modelId: 'qwen3:8b', enabled: true, connectionOverride: false } };
      state.models.ollamaModels = { [name]: { modelId: 'qwen3:8b', endpoint: sameEndpoint ? `${endpoint}/` : 'http://127.0.0.1:11434', enabled: true } };
      await page.goto('/onboarding');
      const guide = page.getByTestId('onboarding');
      await guide.getByRole('button', { name: 'Start with the basics' }).click();
      await guide.getByRole('radio', { name: 'Local models with Ollama' }).click();
      await guide.locator('[data-question="models.ollamaUrl"] input').fill(endpoint);
      await guide.getByRole('button', { name: 'See my plan' }).click();
      if (sameEndpoint) {
        await guide.getByRole('button', { name: 'Go, set it up' }).click();
        await expect(guide.getByRole('heading', { name: 'Done' })).toBeVisible();
        expect(calls.find((call) => call.path === '/models/test')?.body).toMatchObject({ provider: 'ollama', modelId: 'qwen3:8b', endpoint });
        expect(calls.find((call) => call.path === '/topics/assign-all')?.body).toEqual({ model: name });
        expect(calls.some((call) => call.path === '/models')).toBe(false);
      } else {
        const action = guide.getByRole('list', { name: 'Needs action' });
        await expect(action).toContainText(`Review the existing model "${name}"`);
        await expect(action.getByRole('link', { name: 'Models' })).toHaveAttribute('href', '/models');
        await guide.getByRole('button', { name: 'Recheck setup' }).click();
        await expect(guide.getByRole('heading', { name: 'Nearly there' })).toBeVisible();
        expect(calls).toEqual([]);
      }
    });
  }

  test('the final verification rejects an Ollama endpoint changed after the connection check', async ({ authenticatedPage: page }) => {
    const name = 'ollama qwen3:8b';
    const endpoint = 'http://127.0.0.1:21434';
    state.models.names.push(name);
    state.models.modelConfigs = { [name]: { provider: 'ollama', modelId: 'qwen3:8b', enabled: true, connectionOverride: false } };
    state.models.ollamaModels = { [name]: { modelId: 'qwen3:8b', endpoint, enabled: true } };
    await page.route('**/api/topics/assign-all', (route) => {
      if (state.models.ollamaModels) state.models.ollamaModels[name].endpoint = 'http://127.0.0.1:11434';
      return route.fallback();
    });
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    await guide.getByRole('button', { name: 'Start with the basics' }).click();
    await guide.getByRole('radio', { name: 'Local models with Ollama' }).click();
    await guide.locator('[data-question="models.ollamaUrl"] input').fill(endpoint);
    await guide.getByRole('button', { name: 'See my plan' }).click();
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect(guide.getByRole('heading', { name: 'Nearly there' })).toBeVisible();
    await expect(guide.locator('[data-step="check:setup"]')).toContainText('The current Ollama connection');
    await expect(guide.getByRole('list', { name: 'First tasks' })).toHaveCount(0);
    expect(calls.some((call) => call.path === '/settings/setup-complete')).toBe(false);
  });

  test('editing answers after a partial run keeps the login created by that run', async ({ authenticatedPage: page }) => {
    state.models = configuredModels();
    state.progress.answers = { 'areas.logins': true, 'areas.loginNames': ['sample-company'], 'company.mail': false, 'company.ideas': false };
    await page.route('**/api/settings/setup-complete', (route) => route.fulfill({ status: 500, json: { error: 'Could not save completion' } }));
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    await guide.getByRole('checkbox', { name: /Run my company/ }).click();
    await guide.getByRole('button', { name: 'Continue' }).click();
    await guide.getByRole('button', { name: 'Your company' }).click();
    await guide.getByRole('button', { name: 'See my plan' }).click();
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect(guide.getByRole('heading', { name: 'Nearly there' })).toBeVisible();
    await expect(guide.locator('[data-step="login:sample-company"]')).toHaveAttribute('data-status', 'done');
    await guide.getByRole('button', { name: 'Change answers' }).click();
    await guide.getByRole('button', { name: 'Your company' }).click();
    await guide.getByRole('button', { name: 'See my plan' }).click();
    await expect(guide.getByRole('list', { name: 'Already set up' })).toContainText('Create the login "sample-company"');
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect(guide.getByRole('heading', { name: 'Nearly there' })).toBeVisible();
    expect(calls.filter((call) => call.path === '/admin/users')).toHaveLength(1);
  });

  test('a failed repeat after a completed run makes the home guide visible again', async ({ authenticatedPage: page }) => {
    state.setupComplete = true;
    state.models = configuredModels({ connection: { provider: 'openai', modelId: 'main' } });
    state.progress.completedAt = '2026-10-01T09:00:00Z';
    await page.route('**/api/models/test', (route) => route.fulfill({ json: { success: false, error: 'Credentials expired' } }));
    await page.goto('/');
    await expect(page.getByTestId('onboarding')).toHaveCount(0);
    await page.getByRole('link', { name: 'Setup guide' }).click();
    const guide = page.getByTestId('onboarding');
    await guide.getByRole('button', { name: 'Start with the basics' }).click();
    await guide.getByRole('button', { name: 'See my plan' }).click();
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect(guide.getByRole('heading', { name: 'Nearly there' })).toBeVisible();
    await expect.poll(() => progress.at(-1)).toMatchObject({ completed: false });
    await page.goto('/');
    await expect(guide).toBeVisible();
  });

  test('an unavailable status is announced and can be retried without assuming a model is missing', async ({ authenticatedPage: page }) => {
    state.isAdmin = false;
    await page.route('**/api/auth/me', (route) => json(route, 200, { ...STUB_USER, isAdmin: false }));
    await page.route('**/api/onboarding', (route) => json(route, 503, { error: 'Could not read the current setup' }));
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    await expect(guide.getByRole('alert')).toContainText('Could not read the current setup');
    await expect(guide.getByRole('heading', { name: 'Chat needs a model' })).toHaveCount(0);
    await expect(guide.getByRole('list', { name: 'First tasks' })).toHaveCount(0);
    state.models.chatAssigned = true;
    await page.route('**/api/onboarding', (route) => json(route, 200, state));
    await guide.getByRole('button', { name: 'Recheck chat access' }).click();
    await expect(guide.getByRole('heading', { name: 'Try your first task' })).toBeFocused();
    await expect(guide.getByRole('alert')).toHaveCount(0);
    expect(calls).toEqual([]);
    expect(progress).toEqual([]);
  });

  test('partial setting failures are shown and stop dependent setup', async ({ authenticatedPage: page }) => {
    await page.route('**/api/settings/batch', (route) => route.fulfill({ json: { updated: [], errors: { 'anthropic.apiKey': 'Vault is unavailable' } } }));
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    await guide.getByRole('button', { name: 'Start with the basics' }).click();
    await guide.locator('[data-question="models.key"] input').fill('bad-key');
    await guide.getByRole('button', { name: 'See my plan' }).click();
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect(guide.locator('[data-step="key:main"]')).toContainText('Vault is unavailable');
    await expect(guide.locator('[data-step="test:main"]')).toHaveAttribute('data-status', 'skipped');
    expect(calls.some((c) => c.path === '/topics/assign-all')).toBe(false);
  });

  test('changing answers after a partial run gets fresh model checks and assignments', async ({ authenticatedPage: page }) => {
    await page.route('**/api/settings/setup-complete', (route) => route.fulfill({ status: 503, json: { error: 'Settings temporarily unavailable' } }));
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    await guide.getByRole('button', { name: 'Start with the basics' }).click();
    await guide.locator('[data-question="models.key"] input').fill('first-key');
    await guide.getByRole('button', { name: 'See my plan' }).click();
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect(guide.getByRole('heading', { name: 'Nearly there' })).toBeVisible();
    await guide.getByRole('button', { name: 'Finish the rest' }).click();
    await expect(guide.getByRole('heading', { name: 'My plan' })).toBeVisible();
    await guide.getByRole('button', { name: 'Change answers' }).click();
    await guide.getByRole('radio', { name: 'OpenAI', exact: true }).click();
    await guide.locator('[data-question="models.key"] input').fill('second-key');
    await guide.getByRole('button', { name: 'See my plan' }).click();
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect(guide.getByRole('heading', { name: 'Nearly there' })).toBeVisible();
    expect(calls.filter((c) => c.path === '/topics/assign-all').map((c) => c.body)).toEqual([{ model: 'anthropic claude-sonnet-5-5' }, { model: 'openai gpt-4o-mini' }]);
    expect(calls.filter((c) => c.path === '/models/test').map((c) => c.body)).toEqual([{ provider: 'anthropic', modelId: 'claude-sonnet-5-5' }, { provider: 'openai', modelId: 'gpt-4o-mini' }]);
  });

  test('adding a module after a partial run does not reuse the old modules receipt', async ({ authenticatedPage: page }) => {
    state.models = configuredModels();
    state.modules = { enabled: ['recall'], byUseCase: { research: [{ id: 'artifacts', title: 'Live artifacts' }] }, available: MODULES.map((m) => ({ id: m.id, title: m.title, description: m.description })) } as typeof state.modules;
    await page.route('**/api/settings/setup-complete', (route) => route.fulfill({ status: 503, json: { error: 'Settings temporarily unavailable' } }));
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    await guide.getByRole('checkbox', { name: /Research and knowledge/ }).click();
    await guide.getByRole('button', { name: 'Continue' }).click();
    await guide.getByRole('button', { name: 'Research', exact: true }).click();
    await guide.getByRole('button', { name: 'See my plan' }).click();
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect(guide.getByRole('heading', { name: 'Nearly there' })).toBeVisible();
    await guide.getByRole('button', { name: 'Finish the rest' }).click();
    await guide.getByTestId('module-picker').getByRole('checkbox', { name: 'Cases, contacts and records' }).check();
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect(guide.getByRole('heading', { name: 'Nearly there' })).toBeVisible();
    const modules = calls.filter((c) => c.path === '/modules/enable');
    expect(modules).toHaveLength(2);
    expect(modules.at(-1)?.body).toMatchObject({ ids: expect.arrayContaining(['business']) });
  });

  test('failed completion progress can be saved again without repeating setup', async ({ authenticatedPage: page }) => {
    let rejectSave = true;
    await page.route('**/api/onboarding/progress', (route) => {
      if (route.request().method() === 'GET') return route.fulfill({ json: {} });
      if (rejectSave) return route.fulfill({ status: 503, json: { error: 'Temporary save failure' } });
      progress.push(route.request().postDataJSON());
      return route.fulfill({ json: {} });
    });
    await page.goto('/onboarding');
    const guide = page.getByTestId('onboarding');
    await guide.getByRole('button', { name: 'Start with the basics' }).click();
    await guide.locator('[data-question="models.key"] input').fill('test-key');
    await guide.getByRole('button', { name: 'See my plan' }).click();
    await guide.getByRole('button', { name: 'Go, set it up' }).click();
    await expect(guide.getByRole('alert')).toContainText('setup results could not be saved');
    const setupCalls = calls.length;
    rejectSave = false;
    await guide.getByRole('button', { name: 'Retry saving' }).click();
    await expect(guide.getByRole('alert')).toHaveCount(0);
    expect(progress.at(-1)).toMatchObject({ completed: true });
    expect(calls).toHaveLength(setupCalls);
  });

  test('a failed dismiss stays visible and explains the save problem', async ({ authenticatedPage: page }) => {
    await page.route('**/api/onboarding/progress', (route) => route.request().method() === 'GET' ? route.fulfill({ json: {} }) : route.fulfill({ status: 503, json: { error: 'Settings unavailable' } }));
    await page.goto('/');
    const guide = page.getByTestId('onboarding');
    await guide.getByRole('button', { name: 'Put the setup guide away' }).click();
    await expect(guide).toBeVisible();
    await expect(guide.getByRole('alert')).toContainText('Could not put the guide away');
  });

});

for (const enabled of ['research', 'coding']) {
  test(`an existing ${enabled} role keeps permission review ahead of a new role`, () => {
    const state = fresh();
    state.models = configuredModels();
    state.permissions.tasksWrite = 'DENY';
    state.roleAgents = [{ role: enabled, enabled: true, pipelineTemplate: null }];
    const steps = buildPlan(['development', 'research'], {
      'models.source': 'keep', 'dev.roleAgent': true, 'research.roleAgent': true,
    }, state, { newPassword: () => 'unused' });
    expect(steps.filter(step => step.id === 'perm:tasks/write').map(step => step.kind)).toEqual(['blocked']);
    expect(steps.some(step => step.kind === 'api' && step.call.path === '/tools/permissions')).toBe(false);
  });
}
