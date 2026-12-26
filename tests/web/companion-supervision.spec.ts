import { test, expect } from './fixtures/auth';
import { json, stubAllDefaults } from './fixtures/api-stubs';

const goalId = '49722d73-c4aa-4ac6-87cf-da10cbfc07e3';
const goal = { id: goalId, title: 'Finish the project', request: 'Finish the project', outcome: 'Verified delivery', acceptanceCriteria: ['Tests pass'], state: 'active', priority: 0, revision: 1, protectionLevel: 1 };
const defaultSettings = { enabled: false, modelName: '', autonomy: 'observe', maxConcurrent: 2, dailyTokenBudget: 100000, turnTokenBudget: 16000,
  maxRepairAttempts: 2, quietHoursStart: 22, quietHoursEnd: 7, timezone: 'UTC', revision: 0, supervisorSessionId: null };

test('Models exposes a persistent Companion assignment independently of topics and legacy fallback', async ({ authenticatedPage: page }) => {
  await stubAllDefaults(page);
  await page.route('**/api/companion/goals', route => json(route, 200, { goals: [] }));
  let settings = { ...defaultSettings, enabled: true, modelName: 'DeepSeek', revision: 4 };
  const models = [
    { id: 'deepseek', name: 'DeepSeek', modelId: 'deepseek-flash-latest', provider: 'openrouter', supportsTools: true, isEnabled: true, isDefault: true, topics: [] },
    { id: 'local', name: 'Local supervisor', modelId: 'qwen', provider: 'ollama', supportsTools: true, isEnabled: true, topics: [] },
  ];
  await page.route('**/api/models', route => json(route, 200, { models }));
  await page.route('**/api/companion/settings', route => {
    if (route.request().method() === 'PUT') {
      const body = route.request().postDataJSON();
      expect(body.expectedRevision).toBe(settings.revision);
      settings = { ...settings, ...body.settings, revision: settings.revision + 1 };
    }
    return json(route, 200, settings);
  });
  await page.goto('/models');
  const panel = page.getByRole('form', { name: 'Companion model assignment' });
  await expect(panel.getByLabel('Supervisor model')).toHaveValue('DeepSeek');
  await expect(page.getByTitle('Set as default', { exact: true })).toHaveCount(0);
  await expect(page.getByRole('link', { name: 'Manage topic assignments' })).toBeVisible();
  await panel.getByLabel('Supervisor model').selectOption('Local supervisor');
  await panel.getByRole('button', { name: 'Save Companion model' }).click();
  await expect.poll(() => settings.modelName).toBe('Local supervisor');
  expect(settings.enabled).toBe(true);
  expect(settings.turnTokenBudget).toBe(defaultSettings.turnTokenBudget);
  await page.reload();
  await expect(panel.getByLabel('Supervisor model')).toHaveValue('Local supervisor');
  await panel.getByRole('link', { name: /Supervision settings/ }).click();
  await expect(page.getByRole('form', { name: 'Supervision settings' }).getByLabel('Supervisor model')).toHaveValue('Local supervisor');
});

test('initial settings recover automatically after a rate-limited reload', async ({ authenticatedPage: page }) => {
  await stubAllDefaults(page);
  await page.route('**/api/companion/goals', route => json(route, 200, { goals: [] }));
  let reads = 0;
  await page.route('**/api/companion/settings', route => {
    if (++reads === 1) return route.fulfill({ status: 429, headers: { 'Content-Type': 'application/json', 'Retry-After': '1' }, body: JSON.stringify({ error: 'Too many requests', retryAfter: 1 }) });
    return json(route, 200, defaultSettings);
  });
  await page.goto('/companion?view=supervision');
  await expect(page.getByRole('combobox', { name: 'Supervisor model' })).toBeVisible();
  expect(reads).toBeGreaterThan(1);
});

test('non-admins can assign their own Companion model without install-model controls', async ({ authenticatedPage: page }) => {
  await stubAllDefaults(page);
  await page.route('**/api/auth/me', route => json(route, 200, { id: 'e2e-user-id', username: 'e2etest', isAdmin: false }));
  await page.route('**/api/models', route => json(route, 200, { models: [
    { id: 'personal', name: 'My supervisor', modelId: 'qwen', provider: 'ollama', supportsTools: true, isEnabled: true, topics: [] },
  ] }));
  let settings = { ...defaultSettings };
  await page.route('**/api/companion/settings', route => {
    if (route.request().method() === 'PUT') settings = { ...settings, ...route.request().postDataJSON().settings, revision: settings.revision + 1 };
    return json(route, 200, settings);
  });
  await page.goto('/models');
  const panel = page.getByRole('form', { name: 'Companion model assignment' });
  await panel.getByLabel('Supervisor model').selectOption('My supervisor');
  await panel.getByRole('button', { name: 'Save Companion model' }).click();
  await expect.poll(() => settings.modelName).toBe('My supervisor');
  await expect(page.getByRole('button', { name: 'Add Model', exact: true })).toHaveCount(0);
  await expect(page.getByTitle('Edit model', { exact: true })).toHaveCount(0);
  await expect(page.getByLabel('Fallback model', { exact: true })).toHaveCount(0);
});
async function setup(page: import('@playwright/test').Page) {
  await stubAllDefaults(page);
  await page.route('**/api/companion/goals', route => json(route, 200, { goals: [goal] }));
  await page.route(`**/api/companion/goals/${goalId}`, route => json(route, 200, { goal, links: [{ id: 'link', sessionId: 'existing-session', pipelineId: null, purpose: 'Project work', ownership: 'owner', active: true }] }));
  await page.route(`**/api/companion/goals/${goalId}/incidents`, route => json(route, 200, { incidents: [] }));
  await page.route(`**/api/companion/goals/${goalId}/actions`, route => json(route, 200, { actions: [] }));
  await page.route('**/api/companion/settings', route => json(route, 200, defaultSettings));
  await page.route('**/api/models', route => json(route, 200, { models: [{ name: 'Codex', modelId: 'cli/codex', provider: 'cli', supportsTools: true, isEnabled: true }] }));
  await page.route('**/api/sessions?limit=100', route => json(route, 200, { sessions: [{ id: 'existing-session', title: 'Project session' }] }));
  await page.goto('/companion');
  await page.getByRole('button', { name: /Finish the project/ }).click();
  await expect(page.getByRole('region', { name: 'Goal details' })).toBeVisible();
}

test('long requests keep their full content with separately bounded outcome and acceptance', async ({ authenticatedPage: page }) => {
  await setup(page);
  let body: Record<string, unknown> | undefined;
  await page.route('**/api/companion/goals', async route => {
    if (route.request().method() === 'POST') { body = route.request().postDataJSON(); return json(route, 200, goal); }
    return json(route, 200, { goals: [goal] });
  });
  await page.getByText('New goal', { exact: true }).click();
  await page.getByLabel('What would you like done?').fill('x'.repeat(3000));
  await page.getByLabel('Desired outcome').fill('Verified delivery');
  await page.getByLabel('Acceptance criteria, one per line').fill('Tests pass\nDeliverable opens');
  await page.getByRole('button', { name: 'Create goal' }).click();
  await expect.poll(() => body?.request).toBe('x'.repeat(3000));
  expect(body?.acceptanceCriteria).toEqual(['Tests pass', 'Deliverable opens']);
});

test('unknown start receipts keep their key across unrelated saves, while acknowledged new starts get fresh keys', async ({ authenticatedPage: page }) => {
  await setup(page);
  const keys: string[] = [];
  const bodies: Record<string, unknown>[] = [];
  await page.route(`**/api/companion/goals/${goalId}/sessions`, route => {
    bodies.push(route.request().postDataJSON());
    keys.push(route.request().postDataJSON().requestKey);
    return json(route, keys.length === 1 ? 502 : 200, keys.length === 1 ? { error: 'Receipt lost' } : { id: 'action', sessionId: 'existing-session' });
  });
  // Project sessions use the owner's topic routing: the form offers no model to pick.
  await expect(page.getByRole('combobox', { name: 'Model', exact: true })).toHaveCount(0);
  await expect(page.getByText('The session uses your topic routing')).toBeVisible();
  await page.getByRole('button', { name: 'Start session', exact: true }).click();
  await expect(page.getByRole('alert')).toContainText('Receipt lost');
  await page.getByLabel('Priority').selectOption('2');
  await page.getByRole('button', { name: 'Start session', exact: true }).click();
  await expect.poll(() => keys.length).toBe(2);
  expect(keys[1]).toBe(keys[0]);
  await expect(page.getByRole('button', { name: 'Start session', exact: true })).toBeEnabled();
  await page.getByRole('button', { name: 'Start session', exact: true }).click();
  await expect.poll(() => keys.length).toBe(3);
  expect(keys[2]).not.toBe(keys[1]);
  expect(bodies.every(body => !('modelName' in body))).toBe(true);
});

test('repeated intentional instructions get distinct action keys after successful acknowledgement', async ({ authenticatedPage: page }) => {
  await setup(page);
  const keys: string[] = [];
  await page.route(`**/api/companion/goals/${goalId}/messages`, route => { keys.push(route.request().postDataJSON().requestKey); return json(route, 200, { id: `action-${keys.length}` }); });
  await page.getByLabel('Adopt an existing session').selectOption('existing-session');
  for (let i = 0; i < 2; i++) {
    await page.getByLabel('Send instructions to the selected session').fill('Continue');
    await page.getByRole('button', { name: 'Send instructions', exact: true }).click();
    await expect(page.getByLabel('Send instructions to the selected session')).toHaveValue('');
  }
  expect(keys).toHaveLength(2); expect(keys[0]).not.toBe(keys[1]);
});

test('background supervision settings persist and can be revoked without opening configuration files', async ({ authenticatedPage: page }) => {
  await setup(page);
  let settings = { ...defaultSettings };
  await page.route('**/api/models', route => json(route, 200, { models: [{ name: 'Local supervisor', modelId: 'qwen', provider: 'ollama', supportsTools: true, isEnabled: true }] }));
  await page.route('**/api/companion/settings', route => {
    if (route.request().method() === 'PUT') settings = { ...settings, ...route.request().postDataJSON().settings, revision: settings.revision + 1 };
    return json(route, 200, settings);
  });
  await page.getByRole('navigation', { name: 'Companion views' }).getByRole('link', { name: 'Supervision', exact: true }).click();
  const panel = page.getByRole('form', { name: 'Supervision settings' });
  await panel.getByRole('checkbox', { name: 'Enable background supervision' }).check();
  await panel.getByRole('combobox', { name: 'Supervisor model' }).selectOption('Local supervisor');
  await panel.getByLabel('Tokens per background turn').fill('1000000');
  await panel.getByLabel('Daily token budget (UTC day)').fill('10000000');
  await panel.getByRole('button', { name: 'Save supervision settings' }).click();
  await expect.poll(() => settings.enabled).toBe(true);
  await page.reload();
  await expect(panel.getByRole('checkbox', { name: 'Enable background supervision' })).toBeChecked();
  await expect(panel.getByLabel('Tokens per background turn')).toHaveValue('1000000');
  await expect(panel.getByLabel('Daily token budget (UTC day)')).toHaveValue('10000000');
  await panel.getByRole('checkbox', { name: 'Enable background supervision' }).uncheck();
  await panel.getByRole('button', { name: 'Save supervision settings' }).click();
  await expect.poll(() => settings.enabled).toBe(false);
});

test('goal-wide execution approval persists without a command list and can be revoked', async ({ authenticatedPage: page }) => {
  await setup(page);
  let current: Record<string, unknown> = {...goal, executionPolicy: null};
  let granted: Record<string, unknown> | undefined;
  await page.route(`**/api/companion/goals/${goalId}`, route=>json(route,200,{goal:current,links:[]}));
  await page.route(`**/api/companion/goals/${goalId}/authorization`, route=>{
    const input=route.request().postDataJSON();granted=input.profile;
    current={...current,revision:Number(current.revision)+1,executionPolicy:input.profile?{profile:input.profile,approvedAt:'2026-11-05T12:00:00Z'}:null};
    return json(route,200,current);
  });
  await page.getByLabel('Repository directory',{exact:true}).fill('/home/you/projects');
  await page.getByLabel('Include host network services, Docker and USB devices').check();
  await page.getByRole('button',{name:'Approve execution for this goal'}).click();
  await expect(page.getByRole('button',{name:'Revoke execution scope'})).toBeVisible();
  expect(granted).toMatchObject({executionScope:'run',repoPath:'/home/you/projects',hostServices:true});
  expect(granted).not.toHaveProperty('commands');
  await page.reload();await page.getByRole('button',{name:/Finish the project/}).click();
  await expect(page.getByRole('button',{name:'Revoke execution scope'})).toBeVisible();
  await page.getByRole('button',{name:'Revoke execution scope'}).click();
  await expect(page.getByRole('button',{name:'Approve execution for this goal'})).toBeVisible();expect(granted).toBeNull();
});

test('recovery exposes the actual verification record supporting resolution',async({authenticatedPage:page})=>{
  await setup(page);
  await page.route(`**/api/companion/goals/${goalId}/incidents`,route=>json(route,200,{incidents:[{id:'incident',sessionId:'existing-session',category:'environment',state:'resolved',summary:'SDK location not found',strategies:['Restore SDK mount'],evidenceId:'evidence-one',updatedAt:'2026-11-05T12:00:00Z'}]}));
  await page.route('**/api/verification/existing-session',route=>json(route,200,{sessionId:'existing-session',verified:true,evidence:[{id:'evidence-one',sessionId:'existing-session',kind:'adhoc',passed:true,createdAt:'2026-11-05T12:00:00Z',detail:{checkScope:'incident:incident',command:'sdk-runtime-check',exitCode:0}}]}));
  await page.reload();await page.getByRole('button',{name:/Finish the project/}).click();
  await page.getByText('Inspect verification',{exact:true}).click();
  await expect(page.getByText('sdk-runtime-check (exit 0)',{exact:true})).toBeVisible();
});

test('a light thread reads well without an outcome or criteria', async ({ authenticatedPage: page }) => {
  await setup(page);
  const light = { ...goal, kind: 'thread', title: 'Fix the login', request: 'Fix the login\nand tell me why it broke', outcome: '', acceptanceCriteria: [] };
  await page.route('**/api/companion/goals', route => json(route, 200, { goals: [light] }));
  await page.route(`**/api/companion/goals/${goalId}`, route => json(route, 200, { goal: light, links: [] }));
  let adopted: Record<string, unknown> | undefined;
  await page.route(`**/api/companion/goals/${goalId}/adopt`, route => { adopted = route.request().postDataJSON(); return json(route, 200, light); });
  let cancelled = 0;
  await page.route(`**/api/companion/threads/${goalId}/cancel`, route => { cancelled++; return json(route, 200, {}); });
  await page.goto(`/companion?goal=${goalId}`);
  const details = page.getByRole('region', { name: 'Thread details' });
  await expect(details).toContainText('and tell me why it broke');
  await expect(page.getByRole('button', { name: /Fix the login/ })).toContainText('Thread · active');
  await expect(details.getByRole('list')).toHaveCount(0);
  await expect(details.getByRole('heading', { name: 'Verified acceptance' })).toHaveCount(0);
  await expect(details.getByRole('region', { name: 'Thread execution scope' })).not.toContainText(/\bgoal\b/i);
  await expect(details.getByRole('link', { name: 'Close details' })).toBeVisible();
  // It is finished where its last run is shown.
  await expect(details.getByRole('link', { name: 'Mark as done or turn into a goal on the project home' })).toHaveAttribute('href', '/?view=project&workspace=ws-1');
  // Pausing keeps new work back; it does not stop the turn that runs.
  let state: unknown;
  await page.route(`**/api/companion/goals/${goalId}`, route => {
    if (route.request().method() === 'PATCH') state = route.request().postDataJSON().state;
    return json(route, 200, { goal: { ...light, state: state ?? 'active' }, links: [] });
  });
  await details.getByRole('button', { name: 'Hold new work' }).click();
  await expect.poll(() => state).toBe('paused');
  await details.getByRole('button', { name: 'Allow new work' }).click();
  await expect.poll(() => state).toBe('active');
  await expect(details.getByRole('button', { name: 'Hold new work' })).toBeEnabled();
  // A session needs a purpose, which is the outcome of a goal.
  await details.getByLabel('Adopt an existing session').selectOption('existing-session');
  await details.getByRole('button', { name: 'Adopt session' }).click();
  await expect.poll(() => adopted).toMatchObject({ purpose: 'Fix the login' });
  await details.getByRole('button', { name: 'Cancel thread…' }).click();
  const dialog = page.getByRole('dialog', { name: 'Cancel this thread?' });
  await dialog.getByRole('button', { name: 'Keep it' }).click();
  expect(cancelled).toBe(0);
  await details.getByRole('button', { name: 'Cancel thread…' }).click();
  await dialog.getByRole('button', { name: 'Cancel thread' }).click();
  await expect.poll(() => cancelled).toBe(1);
});
