import { test, expect } from './fixtures/auth';
import { stubAllDefaults, json } from './fixtures/api-stubs';

test.describe('models page', () => {
  test.beforeEach(async ({ authenticatedPage }) => {
    await stubAllDefaults(authenticatedPage);
  });

  test('models page renders the model list', async ({ authenticatedPage: page }) => {
    await page.goto('/models');
    await expect(page.locator('body')).toContainText(/gpt-4o|claude-3-5-sonnet/, { timeout: 10_000 });
  });

  test('filter by provider and clear a search with no matches', async ({ authenticatedPage: page }) => {
    await page.goto('/models');
    const filter = page.getByRole('searchbox', { name: 'Filter models' });
    await filter.fill('Anthropic');
    await expect(page.getByRole('heading', { name: 'claude-3-5-sonnet' })).toBeVisible();
    await expect(page.getByRole('heading', { name: 'gpt-4o' })).toHaveCount(0);
    await filter.fill('unknown-provider');
    await page.getByRole('button', { name: 'Clear filter' }).click();
    await expect(page.getByRole('heading', { name: 'gpt-4o' })).toBeVisible();
  });

  test('default badge appears for the default model', async ({ authenticatedPage: page }) => {
    await page.goto('/models');
    await expect(page.locator('body')).toContainText(/default|Default/i, { timeout: 10_000 });
  });

  test('CLI settings save shared permissions and API-key inheritance without dropping hidden metadata', async ({
    authenticatedPage: page,
  }) => {
    const cliModel = {
      id: 'cli-claude-1',
      name: 'cli-claude-edit',
      provider: 'cli',
      modelId: 'cli/claude',
      isEnabled: true,
      isDefault: false,
      supportsVision: false,
      supportsTools: true,
      supportsStreaming: true,
      contextWindow: 200_000,
      maxTokens: 16_384,
      topics: [],
      priority: 80,
      costPerInputToken: 0,
      costPerOutputToken: 0,
      metadata: {
        description: 'Claude subscription model',
        cliAgent: {
          permissionMode: 'auto',
          mcpConfigPath: '/legacy/mcp.json',
          futureSetting: 'keep-me',
        },
      },
    };
    let saved: Record<string, unknown> | undefined;

    await page.route('**/api/models', route => json(route, 200, { models: [cliModel] }));
    await page.route('**/api/models/cli/status', route => json(route, 200, {
      tools: [{
        name: 'Claude Code',
        available: true,
        modelPatterns: ['cli/claude', 'cli/claude-code'],
        modelProvider: 'anthropic',
        modelFlag: '--model',
        quota: null,
      }],
    }));
    await page.route('**/api/models/cli-claude-edit', async route => {
      if (route.request().method() !== 'PATCH') return route.fallback();
      saved = route.request().postDataJSON() as Record<string, unknown>;
      return json(route, 200, cliModel);
    });

    await page.goto('/models');
    await page.getByTitle('Edit model').click();

    const modal = page.locator('form').filter({ hasText: 'CLI Agent Settings' });
    const permission = modal.getByText('Permission Mode', { exact: true }).locator('..').locator('select');
    await expect(permission.locator('option')).toHaveCount(6);
    await expect(permission.locator('option')).toHaveText([
      'Adapter default',
      'Safe',
      'Workspace edits',
      'Full access',
      'Plan only',
      'Current native setting: auto',
    ]);
    await expect(modal.getByText('MCP Config Path', { exact: true })).toHaveCount(0);

    const inheritApiKeys = modal.getByRole('checkbox', { name: /Pass server API keys/ });
    await expect(inheritApiKeys).not.toBeChecked();
    await inheritApiKeys.check();
    await modal.getByRole('button', { name: 'Save Changes' }).click();

    await expect.poll(() => saved).toBeTruthy();
    expect(saved).toMatchObject({
      metadata: {
        description: 'Claude subscription model',
        cliAgent: {
          permissionMode: 'auto',
          inheritApiKeys: true,
          mcpConfigPath: '/legacy/mcp.json',
          futureSetting: 'keep-me',
        },
      },
    });
  });

  test('Grok Build offers only the CLI account catalog and saves the selected vendor model', async ({ authenticatedPage: page }) => {
    const grokModel = {
      id: 'cli-grok-1', name: 'grok-build-test', provider: 'cli', modelId: 'cli/grok-build',
      isEnabled: true, isDefault: false, supportsVision: false, supportsTools: false,
      supportsStreaming: false, contextWindow: 200_000, maxTokens: 16_384, topics: [],
      priority: 80, costPerInputToken: 0, costPerOutputToken: 0, metadata: { cliAgent: {} },
    };
    let saved: Record<string, unknown> | undefined;
    let providerRequests = 0;
    await page.route('**/api/models/providers/*/available', route => { providerRequests++; return json(route, 200, { configured: true, models: [{ id: 'api-only-model', label: 'API model' }] }); });
    await page.route('**/api/models', route => json(route, 200, { models: [grokModel] }));
    await page.route('**/api/models/cli/status', route => json(route, 200, { tools: [{
      name: 'Grok Build', available: true, modelPatterns: ['cli/grok-build', 'cli/grok'],
      modelProvider: 'grok', adapter: 'Grok Build', modelFlag: '--model', quota: null,
      models: [{ id: 'grok-account-model', label: 'grok-account-model (default)' }],
      planUsage: { checkedAt: '2026-11-16T10:00:00Z', windows: [], error: 'Grok plan usage unavailable; check /usage inside Grok.' },
    }] }));
    await page.route('**/api/models/grok-build-test', route => {
      if (route.request().method() !== 'PATCH') return route.fallback();
      saved = route.request().postDataJSON() as Record<string, unknown>;
      return json(route, 200, grokModel);
    });
    await page.goto('/models');
    await page.getByText('CLI tools · configuration and status', { exact: true }).click();
    const picker = page.locator('select').filter({ has: page.locator('option[value="grok-account-model"]') });
    await expect(picker).toHaveCount(1);
    await expect(page.getByText('Grok plan usage unavailable; check /usage inside Grok.', { exact: true })).toBeVisible();
    await expect(picker.locator('option')).toHaveCount(3);
    await expect(page.locator('option[value="api-only-model"]')).toHaveCount(0);
    await page.getByTitle('Edit model').click();
    const modal = page.locator('form').filter({ hasText: 'CLI Agent Settings' });
    await expect(modal.getByText(/Grok Build uses this session/)).toBeVisible();
    await expect(modal.getByText('Permission Mode', { exact: true })).toHaveCount(0);
    await expect(modal.getByText('Allowed Tools', { exact: true })).toHaveCount(0);
    await modal.getByRole('combobox', { name: 'Model (Grok Build)' }).selectOption('grok-account-model');
    await expect(modal.locator('option[value="grok-account-model"]')).toHaveCount(1);
    await modal.getByRole('button', { name: 'Save Changes' }).click();
    await expect.poll(() => saved).toBeTruthy();
    expect(saved).toMatchObject({ metadata: { cliAgent: { model: 'grok-account-model', inheritApiKeys: false } } });
    expect(providerRequests).toBe(0);
    expect((saved?.metadata as { cliAgent: Record<string, unknown> }).cliAgent).not.toHaveProperty('permissionMode');
  });

  test('plan usage lists the fullest window first and warns from 80 %', async ({ authenticatedPage: page }) => {
    await page.route('**/api/models', route => json(route, 200, { models: [] }));
    await page.route('**/api/models/cli/status', route => json(route, 200, { tools: [{
      name: 'Claude Code', available: true, modelPatterns: ['cli/claude'], modelProvider: 'anthropic',
      adapter: 'Claude Code', modelFlag: '--model', quota: null,
      planUsage: { checkedAt: '2026-12-26T10:00:00Z', windows: [
        { label: 'Weekly limit', usedPercent: 41 },
        { label: '5-hour limit', usedPercent: 85, at: '2026-12-26T09:00:00Z' },
      ] },
    }] }));
    await page.goto('/models');
    await page.getByText('CLI tools · configuration and status', { exact: true }).click();
    const windows = page.getByText(/limit: \d+% used/);
    await expect(windows).toHaveText(['5-hour limit: 85% used', 'Weekly limit: 41% used']);
    await expect(windows.first()).toHaveClass(/text-warning/);
    await expect(windows.first()).toHaveAttribute('title', /Reported/);
    await expect(windows.last()).not.toHaveClass(/text-warning/);
  });

  for (const spec of [
    { name: 'Claude Code (z.ai GLM)', modelId: 'cli/glm', provider: 'zai' },
    { name: 'Claude Code (Moonshot Kimi)', modelId: 'cli/kimi', provider: 'moonshot' },
  ]) {
    test(`${spec.name} uses its CLI catalog instead of an unrelated provider catalog`, async ({ authenticatedPage: page }) => {
      const model = { id: 'vendor-cli-1', name: 'vendor-cli', provider: 'cli', modelId: spec.modelId,
        isEnabled: true, isDefault: false, supportsVision: false, supportsTools: false, supportsStreaming: false,
        contextWindow: 200_000, maxTokens: 16_384, topics: [], priority: 80,
        costPerInputToken: 0, costPerOutputToken: 0, metadata: { cliAgent: {} } };
      let requests = 0; let saved: Record<string, unknown> | undefined;
      await page.route('**/api/models', route => json(route, 200, { models: [model] }));
      await page.route('**/api/models/providers/*/available', route => { requests++; return json(route, 200, { configured: false }); });
      await page.route('**/api/models/cli/status', route => json(route, 200, { tools: [{ name: spec.name,
        available: true, modelPatterns: [spec.modelId], modelProvider: spec.provider, adapter: 'Claude Code',
        models: [{ id: 'coding-plan-model', label: 'Coding plan model' }], quota: { provider: spec.provider, exhausted: false },
        planUsage: { checkedAt: '2026-11-16T10:00:00Z', windows: [{ label: '5 hours', usedPercent: 25, resetsAt: '2030-01-01T00:00:00Z' }] } }] }));
      await page.route('**/api/models/vendor-cli', route => {
        saved = route.request().postDataJSON() as Record<string, unknown>; return json(route, 200, model);
      });
      await page.goto('/models');
      await page.getByText('CLI tools · configuration and status', { exact: true }).click();
      await expect(page.getByText('5 hours: 25% used', { exact: true })).toBeVisible();
      await expect(page.locator('option[value="coding-plan-model"]')).toHaveCount(1);
      await page.getByTitle('Edit model').click();
      const modal = page.locator('form').filter({ hasText: 'CLI Agent Settings' });
      await expect(modal.locator('option[value="coding-plan-model"]')).toHaveCount(1);
      await modal.getByRole('combobox', { name: `Model (${spec.name})` }).selectOption('coding-plan-model');
      await modal.getByRole('button', { name: 'Save Changes' }).click();
      await expect.poll(() => saved).toBeTruthy();
      expect(saved).toMatchObject({ metadata: { cliAgent: { model: 'coding-plan-model' } } });
      expect(requests).toBe(0);
    });
  }

  test('Antigravity uses the CLI account catalog and accepts max effort without native permission controls', async ({ authenticatedPage: page }) => {
    const model = { id: 'agy-1', name: 'agy-account', provider: 'cli', modelId: 'cli/gemini', isEnabled: true, isDefault: false,
      supportsVision: false, supportsTools: false, supportsStreaming: false, contextWindow: 200_000, maxTokens: 16_384,
      topics: [], priority: 80, costPerInputToken: 0, costPerOutputToken: 0, metadata: { cliAgent: {} } };
    const catalog = [{ id: 'vendor-model-a', label: 'Account model A' }];
    let saved: Record<string, unknown> | undefined; let providerRequests = 0;
    await page.route('**/api/models', route => json(route, 200, { models: [model] }));
    await page.route('**/api/models/cli/status', route => json(route, 200, { tools: [{ name: 'Antigravity', available: true,
      modelPatterns: ['cli/antigravity', 'cli/agy', 'cli/gemini'], modelProvider: 'google', adapter: 'Antigravity', models: catalog, quota: null }] }));
    await page.route('**/api/models/providers/*/available', route => { providerRequests++; return json(route, 200, { configured: false }); });
    await page.route('**/api/models/agy-account', route => {
      if (route.request().method() !== 'PATCH') return route.fallback();
      saved = route.request().postDataJSON() as Record<string, unknown>; return json(route, 200, model);
    });
    await page.goto('/models');
    await page.getByText('CLI tools · configuration and status', { exact: true }).click();
    await expect(page.locator('select').filter({ has: page.locator('option[value="vendor-model-a"]') })).toHaveCount(1);
    await page.getByTitle('Edit model').click();
    const modal = page.locator('form').filter({ hasText: 'CLI Agent Settings' });
    await expect(modal.getByText(/Antigravity uses this session/)).toBeVisible();
    await expect(modal.getByText('Permission Mode', { exact: true })).toHaveCount(0);
    await modal.getByRole('combobox', { name: 'Model (Antigravity)' }).selectOption('vendor-model-a');
    await modal.getByPlaceholder('Leave empty', { exact: true }).fill('--effort max');
    await modal.getByRole('button', { name: 'Save Changes' }).click();
    await expect.poll(() => saved).toBeTruthy();
    expect(saved).toMatchObject({ metadata: { cliAgent: { model: 'vendor-model-a', extraArgs: ['--effort', 'max'] } } });
    expect(providerRequests).toBe(0);
  });

  test('a Copilot model takes a typed model name and has no permission mode', async ({ authenticatedPage: page }) => {
    // The id names another vendor's model: it is still a Copilot form.
    const model = { id: 'copilot-1', name: 'copilot-work', provider: 'cli', modelId: 'cli/copilot/claude-sonnet', isEnabled: true, isDefault: false,
      supportsVision: false, supportsTools: false, supportsStreaming: false, contextWindow: 128_000, maxTokens: 16_384,
      topics: [], priority: 80, costPerInputToken: 0, costPerOutputToken: 0, metadata: { cliAgent: {} } };
    let saved: Record<string, unknown> | undefined;
    await page.route('**/api/models', route => json(route, 200, { models: [model] }));
    await page.route('**/api/models/cli/status', route => json(route, 200, { tools: [{ name: 'Copilot', available: true,
      modelPatterns: ['cli/copilot', 'cli/github-copilot'], modelProvider: 'github', adapter: 'Copilot', models: [], quota: null }] }));
    await page.route('**/api/models/copilot-work', route => {
      if (route.request().method() !== 'PATCH') return route.fallback();
      saved = route.request().postDataJSON() as Record<string, unknown>; return json(route, 200, model);
    });
    await page.goto('/models');
    await page.getByTitle('Edit model').click();
    const modal = page.locator('form').filter({ hasText: 'CLI Agent Settings' });
    await expect(modal.getByText(/Copilot uses this session/)).toBeVisible();
    await expect(modal.getByText('Permission Mode', { exact: true })).toHaveCount(0);
    await modal.getByRole('combobox', { name: 'Model (Copilot)' }).selectOption('__custom__');
    await modal.getByRole('textbox', { name: 'Custom Model (Copilot)' }).fill('gpt-6');
    await modal.getByPlaceholder('Leave empty', { exact: true }).fill('--reasoning-effort high');
    await modal.getByRole('button', { name: 'Save Changes' }).click();
    await expect.poll(() => saved).toBeTruthy();
    expect(saved).toMatchObject({ metadata: { cliAgent: { model: 'gpt-6', extraArgs: ['--reasoning-effort', 'high'] } } });
  });

  test('a topics response with no topics array does not take down the page', async ({
    authenticatedPage: page,
  }) => {
    // OrchestratorModelNote is a decoration on this page, but it read
    // `topics.find(...)` straight off the payload — so a 200 whose body lacked
    // the array threw during render and the error boundary replaced the whole
    // Models page with "This page couldn't load". An older backend, a partial
    // deploy, or a proxy all produce exactly this body.
    await page.route('**/api/topics', (route) =>
      route.fulfill({ status: 200, contentType: 'application/json', body: '{}' }),
    );
    await page.goto('/models');
    await expect(page.locator('body')).toContainText(/gpt-4o|claude-3-5-sonnet/, { timeout: 10_000 });
    await expect(page.locator('body')).not.toContainText(/couldn.t load/i);
  });

  test('error surface when models API returns 500', async ({ authenticatedPage: page, consoleErrors }) => {
    // Override the default stub with a 500.
    await page.route('**/api/models**', (route) =>
      route.fulfill({ status: 500, contentType: 'application/json', body: '{"error":"boom"}' }),
    );
    await page.goto('/models');
    // The UI should not crash — look for any error messaging or at least the page shell.
    await expect(page.locator('body')).toBeVisible();
    // We DO expect to have logged *something* but the console-error watchdog filters benign noise.
    // This test intentionally does not assert empty consoleErrors; it asserts the app still renders.
    void consoleErrors;
  });
});


test('CLI status custom models save on blur instead of on every keystroke', async ({ authenticatedPage: page }) => {
  const model = { id: 'cli-custom', name: 'custom-cli', provider: 'cli', modelId: 'cli/grok-build',
    isEnabled: true, isDefault: false, supportsVision: false, supportsTools: false, supportsStreaming: false,
    contextWindow: 200000, maxTokens: 16384, topics: [], priority: 80, costPerInputToken: 0, costPerOutputToken: 0, metadata: {} };
  let saves = 0;
  let saved: Record<string, unknown> | undefined;
  await page.route('**/api/models', route => json(route, 200, { models: [model] }));
  await page.route('**/api/models/cli/status', route => json(route, 200, { tools: [{ name: 'Grok Build', available: true, modelPatterns: ['cli/grok-build'], models: [], quota: null }] }));
  await page.route('**/api/models/custom-cli', route => {
    saves++;
    saved = route.request().postDataJSON() as Record<string, unknown>;
    return json(route, 200, model);
  });
  await page.goto('/models');
  await page.getByText('CLI tools · configuration and status', { exact: true }).click();
  await page.getByRole('combobox', { name: 'Model for Grok Build', exact: true }).selectOption('__custom__');
  const custom = page.getByRole('textbox', { name: 'Custom Model for Grok Build' });
  await custom.fill('new-vendor-model');
  expect(saves).toBe(0);
  await custom.press('Tab');
  await expect.poll(() => saves).toBe(1);
  expect(saved).toMatchObject({ metadata: { cliAgent: { model: 'new-vendor-model' } } });
});


test('a disabled fallback stays visible and can be enabled from its card', async ({ authenticatedPage: page }) => {
  let model = { id: 'disabled-cli', name: 'cli/claude', provider: 'cli', modelId: 'cli/claude',
    isEnabled: false, isDefault: true, supportsVision: false, supportsTools: false, supportsStreaming: false,
    contextWindow: 200000, maxTokens: 16384, topics: [], priority: 80, costPerInputToken: 0, costPerOutputToken: 0, metadata: {} };
  await page.route('**/api/models', route => json(route, 200, { models: [model] }));
  await page.route('**/api/models/cli%2Fclaude', route => {
    expect(route.request().method()).toBe('PATCH');
    expect(route.request().postDataJSON()).toEqual({ isEnabled: true });
    model = { ...model, isEnabled: true };
    return json(route, 200, model);
  });
  await page.goto('/models');
  await page.getByText('Advanced · legacy fallback model', { exact: true }).click();
  const picker = page.getByRole('combobox', { name: 'Fallback model', exact: true });
  await expect(picker).toHaveValue('cli/claude');
  await expect(picker.locator('option[value="cli/claude"]')).toHaveText('cli/claude (disabled)');
  await expect(page.getByText('The fallback is disabled.', { exact: false })).toBeVisible();
  await page.getByTitle('Enable', { exact: true }).click();
  await expect(page.getByTitle('Disable', { exact: true })).toBeVisible();
  await expect(picker.locator('option[value="cli/claude"]')).toHaveText('cli/claude');
  await expect(page.getByText('The fallback is disabled.', { exact: false })).toHaveCount(0);
  await page.screenshot({ path: test.info().outputPath('fallback-reenabled.png') });
});

test('local engines show their own recommendations and register the tested model', async ({ authenticatedPage: page }) => {
  const hardware = { platform: 'linux', cpu: { arch: 'x64', cores: 4 }, ramMB: 16384, availableRamMB: 8192, gpus: [] };
  await page.route('**/api/models/recommend?*', route => {
    const engine = new URL(route.request().url()).searchParams.get('engine');
    return json(route, 200, { hardware, scored: [
      { recommended: true, fitTier: 'fits', entry: { id: engine + '-sample', topics: ['chat'], vramMB: 2048, quant: 'Q4_K_M' } },
      { recommended: false, fitTier: 'too-big', entry: { id: 'large', topics: ['coding'], vramMB: 99999, quant: 'BF16' } },
    ] });
  });
  await page.route('**/api/models/discover', route => {
    expect(route.request().postDataJSON()).toEqual({ endpoint: 'http://127.0.0.1:8000/v1' });
    return json(route, 200, { healthy: true, models: ['served-model'] });
  });
  const calls: string[] = [];
  await page.route('**/api/models/test', route => {
    calls.push('test');
    return json(route, 200, { success: true });
  });
  await page.route('**/api/models', route => {
    if (route.request().method() !== 'POST') return route.fallback();
    calls.push('add');
    expect(route.request().postDataJSON()).toMatchObject({
      endpoint: 'http://127.0.0.1:8000', provider: 'custom-openai', modelId: 'served-model',
      metadata: { dataPolicy: { hosting: 'local' } },
    });
    return json(route, 200, { success: true });
  });
  await page.goto('/models');
  const panel = page.getByRole('region', { name: 'Local models' });
  const engine = panel.getByLabel('Local engine');
  await panel.getByRole('button', { name: 'Scan hardware' }).click();
  await expect(panel.getByRole('button', { name: 'Install' })).toBeVisible();
  await engine.selectOption('llama.cpp');
  await expect(panel.getByText('ollama-sample')).toHaveCount(0);
  await panel.getByRole('button', { name: 'Scan hardware' }).click();
  await panel.getByText('Run with llama.cpp').click();
  await expect(panel.locator('code')).toContainText('llama-server -hf llama.cpp-sample:Q4_K_M');
  await panel.getByLabel('Task').selectOption('coding');
  await expect(panel.getByText(/No suggested model/)).toBeVisible();
  await engine.selectOption('vllm');
  await panel.getByRole('button', { name: 'Scan hardware' }).click();
  await panel.getByText('Run with vLLM').click();
  await expect(panel.locator('code')).toContainText('vllm serve vllm-sample');
  await expect(panel.getByRole('button', { name: 'Install' })).toHaveCount(0);
  await panel.getByText('Connect a running vLLM model').click();
  await panel.getByRole('button', { name: 'Find models' }).click();
  await expect(panel.getByLabel('Model ID')).toHaveValue('served-model');
  await expect(panel.getByRole('button', { name: 'Test and add' })).toBeDisabled();
  await panel.getByLabel(/I trust this server/).check();
  await panel.getByRole('button', { name: 'Test and add' }).click();
  await expect(panel.getByText(/Added served-model/)).toBeVisible();
  expect(calls).toEqual(['test', 'add']);
});

test('mixed host distinguishes shared graphics memory from a discrete card', async ({ authenticatedPage: page }) => {
  await page.route('**/api/models/recommend?*', route => {
    const params = new URL(route.request().url()).searchParams;
    const selectedGpu = params.get('gpu') || 'apu';
    const unified = selectedGpu === 'apu';
    return json(route, 200, { hardware: {
      selectedGpu, unified, platform: 'linux', cpu: { arch: 'x64', cores: 8 }, ramMB: 81920,
      gpus: [
        { id: 'apu', name: 'Integrated', vendor: 'amd', vramMB: 16384, sharedMemoryMB: 39936, unifiedMemory: true },
        { id: 'card', name: 'Discrete', vendor: 'amd', vramMB: 32768, sharedMemoryMB: 39936 },
      ],
    }, scored: [] });
  });
  await page.goto('/models');
  const panel = page.getByRole('region', { name: 'Local models' });
  await panel.getByText('Scan hardware').click();
  await expect(panel.getByText(/16.0 GiB reserved for graphics/)).toContainText('39.0 GiB');
  await expect(panel.getByText(/Ollama can use the shared pool/)).toBeVisible();
  await panel.getByRole('combobox', { name: /Estimate for/ }).selectOption('card');
  await expect(panel.getByText('32.0 GiB VRAM')).toBeVisible();
  await expect(panel.getByText(/shared pool/)).toHaveCount(0);
  await panel.getByLabel('Local engine').selectOption('llama.cpp');
  await panel.getByText('Scan hardware').click();
  await expect(panel.getByText(/offload settings/)).toBeVisible();
});
