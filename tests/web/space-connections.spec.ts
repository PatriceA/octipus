import AxeBuilder from '@axe-core/playwright';
import type { Page } from '@playwright/test';
import { json, stubAllDefaults } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';

/**
 * Space settings → Connections (docs/PROJECT-CONNECTIONS.md), every /api call
 * stubbed as the server answers: an administrator who is an owner sets one up,
 * an owner releases its tools, a member sees what there is.
 */

const SPACE_ID = '0b9d3c55-5f2c-4c37-9a3e-6d1f00000002';
const BASE = `/api/spaces/${SPACE_ID}/connections`;

const definition = (name: string, readOnlyHint: boolean, description = `Tool ${name}`) => ({
  name, title: `Title of ${name}`, description, inputSchema: { type: 'object', properties: { id: { type: 'string' } } }, annotations: { readOnlyHint },
});
const plants = (over: Record<string, unknown> = {}) => ({
  id: 'c1', name: 'Plants', transport: 'stdio', protectionLevel: 1, callTimeoutSeconds: 60, state: 'active', tools: [] as string[], proposeTools: [] as string[], changeTtlHours: 168, ...over,
});
const HASH = 'a'.repeat(64);

async function open(page: Page, role: string, { canSetUp = false, connections = [] as ReturnType<typeof plants>[], fail = {} as Record<string, string> } = {}) {
  const calls: Array<{ method: string; path: string; body: unknown }> = [];
  const state = {
    calls,
    connections,
    /** The error of a request, by method and path. */
    fail,
    tools: [
      { name: 'list_entries', state: 'blocked', hash: HASH, definition: definition('list_entries', true), releasedDefinition: null as unknown, check: null as unknown },
      { name: 'delete_entry', state: 'blocked', hash: HASH, definition: definition('delete_entry', false), releasedDefinition: null as unknown, check: null as unknown },
    ],
  };
  await stubAllDefaults(page);
  await page.route(`**/api/spaces/${SPACE_ID}`, route => json(route, 200, {
    id: SPACE_ID, name: 'Launch', slug: 'launch-1', role, memberCount: 3, archivedAt: null, createdBy: 'e2e-user-id', createdAt: new Date().toISOString(), funding: 'own',
  }));
  await page.route(`**/api/spaces/${SPACE_ID}/members`, route => json(route, 200, { members: [] }));
  await page.route(`**/api/spaces/${SPACE_ID}/invites`, route => json(route, 200, { invites: [] }));
  await page.route(`**/api/spaces/${SPACE_ID}/activity**`, route => json(route, 200, {
    activity: [{ id: 'a1', action: 'space_updated', username: 'olga', resourceType: 'space_connection', createdAt: new Date().toISOString(),
      details: { connection: 'Plants', change: 'released', tool: 'list_entries' } }],
  }));
  await page.route(`**/api/spaces/${SPACE_ID}/github`, route => json(route, 200, { connected: false, connectedBy: null, connectedAt: null }));
  await page.route(`**${BASE}**`, async route => {
    const req = route.request();
    const path = new URL(req.url()).pathname.slice(BASE.length);
    const method = req.method();
    const body = req.postDataJSON?.() ?? null;
    if (method !== 'GET') calls.push({ method, path, body });
    const failed = state.fail[`${method} ${path}`];
    if (failed) return json(route, 409, { error: failed, code: 'connection_unavailable' });
    if (method === 'GET') return json(route, 200, path === '' ? { connections: state.connections, canSetUp } : { tools: state.tools });
    if (method === 'POST') state.connections = [plants({ name: body.name, protectionLevel: body.protectionLevel })];
    if (method === 'DELETE') state.connections = [];
    if (path.endsWith('/tools')) {
      const tool = state.tools.find(t => t.name === body.name)!;
      tool.state = body.mode;
      tool.check = body.check ?? null;
      const released = (mode: string) => state.tools.filter(t => t.state === mode).map(t => t.name);
      state.connections = [plants({ tools: released('read'), proposeTools: released('propose') })];
    } else if (method === 'PATCH') {
      const { paused, ...rest } = body;
      state.connections = [plants({ ...state.connections[0], ...rest, ...(paused === undefined ? {} : { state: paused ? 'paused' : 'active' }) })];
    }
    return json(route, 200, state.connections[0] ?? { removed: true });
  });
  await page.goto(`/spaces/${SPACE_ID}/settings`);
  const section = page.getByRole('region', { name: 'Connections' });
  await expect(section).toHaveCount(role === 'guest' ? 0 : 1);
  await expect(page.getByRole('region', { name: 'GitHub' })).toBeVisible();
  return { section, state };
}

test('an administrator who is an owner adds a connection with the keyboard', async ({ authenticatedPage: page }) => {
  const { section, state } = await open(page, 'owner', { canSetUp: true });
  await expect(section).toContainText('Nothing is connected yet.');
  await section.getByRole('button', { name: 'Add connection' }).focus();
  await page.keyboard.press('Enter');
  const form = section.getByRole('form', { name: 'Add connection' });
  await expect(form.getByLabel('Name', { exact: true })).toBeFocused();
  await page.keyboard.type('Plants');
  await page.keyboard.press('Tab');
  await expect(form.getByLabel('Protection level')).toBeFocused();
  // No level is chosen for them.
  await expect(form.getByLabel('Protection level')).toHaveValue('');
  await form.getByRole('button', { name: 'Add', exact: true }).click();
  expect(state.calls).toEqual([]);
  await form.getByLabel('Protection level').selectOption('2');
  await form.getByLabel('Program').fill('octipus-mcp');
  await form.getByLabel('Arguments').fill('practice-server\n--data\n/srv/my plants.json');
  await form.getByLabel('Environment').fill('no value');
  await form.getByRole('button', { name: 'Add', exact: true }).click();
  await expect(form.getByRole('alert')).toContainText('NAME=value');
  await form.getByLabel('Environment').fill('KEY=a=b');
  await form.getByRole('button', { name: 'Add', exact: true }).focus();
  await page.keyboard.press('Enter');
  await expect(section.getByRole('heading', { name: 'Plants' })).toBeVisible();
  expect(state.calls).toEqual([{ method: 'POST', path: '', body: {
    name: 'Plants', protectionLevel: 2, callTimeoutSeconds: 60,
    endpoint: { transport: 'stdio', command: 'octipus-mcp', args: ['practice-server', '--data', '/srv/my plants.json'], env: { KEY: 'a=b' } },
  } }]);
  await expect(section.getByRole('heading', { name: 'connections' })).toBeFocused();
});

test('an address with a login can take the place of the program', async ({ authenticatedPage: page }) => {
  const { section, state } = await open(page, 'owner', { canSetUp: true, connections: [plants({ state: 'orphaned' })] });
  await expect(section).toContainText('no longer an administrator and owner');
  await section.getByRole('button', { name: 'Set up again: Plants' }).click();
  const form = section.getByRole('form', { name: 'Set up Plants again' });
  await expect(form.getByLabel('Kind')).toBeFocused();
  await form.getByLabel('Kind').selectOption('http');
  await form.getByLabel('Address').fill('https://plants.example/mcp');
  await form.getByLabel('Headers').fill('Authorization: Bearer a:b');
  state.fail['PUT /c1/endpoint'] = 'That did not work';
  await form.getByRole('button', { name: 'Save' }).click();
  await expect(form.getByRole('alert')).toContainText('That did not work');
  await expect(form.getByLabel('Address')).toHaveValue('https://plants.example/mcp');
  state.fail = {};
  await form.getByRole('button', { name: 'Save' }).click();
  await expect(form).toHaveCount(0);
  await expect(section.getByRole('heading', { name: 'Plants' })).toBeFocused();
  expect(state.calls.at(-1)!.body).toEqual({ endpoint: { transport: 'http', url: 'https://plants.example/mcp', headers: { Authorization: 'Bearer a:b' } } });
});

test('an owner releases and blocks tools, and sees what a server changed', async ({ authenticatedPage: page }) => {
  const { section, state } = await open(page, 'owner', { connections: [plants()] });
  // Not an administrator: no address to set.
  await expect(section.getByRole('button', { name: 'Add connection' })).toHaveCount(0);
  await expect(section.getByRole('button', { name: /Set up again/ })).toHaveCount(0);
  await section.getByRole('button', { name: 'Tools of Plants' }).click();
  const tool = (name: string) => section.getByRole('listitem', { name });
  await expect(tool('list_entries')).toContainText('blocked');
  await expect(tool('list_entries')).toContainText('The server says it only reads.');
  await expect(tool('list_entries')).toContainText('Title of list_entries');
  await tool('list_entries').getByRole('button', { name: 'Release for reading' }).click();
  await expect(tool('list_entries')).toContainText('agents can read with it');
  await expect(section).toContainText('Agents read with: list_entries');
  expect(state.calls).toEqual([{ method: 'PUT', path: '/c1/tools', body: { name: 'list_entries', mode: 'read', hash: HASH } }]);

  // A tool the server does not call read-only is asked about first.
  let asked = '';
  page.once('dialog', d => { asked = d.message(); void d.dismiss(); });
  await tool('delete_entry').getByRole('button', { name: 'Release for reading' }).click();
  expect(asked).toContain('does not say that delete_entry only reads');
  expect(state.calls).toHaveLength(1);

  await tool('list_entries').getByRole('button', { name: 'Block' }).click();
  await expect(section).toContainText('No tool is released yet.');
  expect(state.calls.at(-1)!.body).toEqual({ name: 'list_entries', mode: 'blocked' });

  state.tools[0] = { ...state.tools[0], state: 'changed', definition: definition('list_entries', true, 'Now <b>also</b> deletes'), releasedDefinition: definition('list_entries', true, 'Lists') };
  await section.getByRole('button', { name: 'Tools of Plants' }).click();
  await section.getByRole('button', { name: 'Tools of Plants' }).click();
  await expect(tool('list_entries')).toContainText('blocked: the server changed it');
  await expect(tool('list_entries').getByLabel('list_entries as released')).toContainText('Lists');
  // What the server writes is text, never markup.
  await expect(tool('list_entries').getByLabel('list_entries now')).toContainText('Now <b>also</b> deletes');
  await expect(page.getByTestId('space-activity')).toContainText('connection Plants: list_entries released');
});

test('an owner releases a tool for proposing changes, with a check of the entry', async ({ authenticatedPage: page }) => {
  const { section, state } = await open(page, 'owner', { connections: [plants()] });
  await section.getByRole('button', { name: 'Tools of Plants' }).click();
  const tool = section.getByRole('listitem', { name: 'delete_entry' });
  const form = tool.getByRole('form', { name: 'Release delete_entry for proposing changes' });
  // Without a tool that reads there is nothing to check with.
  await tool.getByRole('button', { name: 'Release for proposing' }).click();
  await expect(form.getByLabel('Check the entry with')).toBeFocused();
  await expect(form.getByRole('option')).toHaveText(['No check: somebody else’s change can be overwritten']);
  await form.getByRole('button', { name: 'Cancel' }).click();
  await expect(tool.getByRole('button', { name: 'Release for proposing' })).toBeFocused();
  await section.getByRole('listitem', { name: 'list_entries' }).getByRole('button', { name: 'Release for reading' }).click();
  await expect(section).toContainText('Agents read with: list_entries');

  await tool.getByRole('button', { name: 'Release for proposing' }).click();
  // The same name is suggested.
  await expect(form.getByLabel('Check the entry with')).toHaveValue('list_entries');
  await expect(form.getByLabel('id of list_entries comes from')).toHaveValue('id');
  await form.getByRole('button', { name: 'Release for proposing' }).focus();
  await page.keyboard.press('Enter');
  await expect(form).toHaveCount(0);
  await expect(tool).toContainText('agents can propose changes with it');
  await expect(tool).toContainText('Checked with list_entries before it runs.');
  await expect(section).toContainText('They propose changes with: delete_entry');
  expect(state.calls.at(-1)!.body).toEqual({ name: 'delete_entry', mode: 'propose', hash: HASH, check: { tool: 'list_entries', arguments: { id: 'id' } } });

  await tool.getByRole('button', { name: 'Change the check' }).click();
  await form.getByLabel('Check the entry with').selectOption('');
  await form.getByRole('button', { name: 'Release for proposing' }).click();
  await expect(tool).toContainText('Not checked');
  expect(state.calls.at(-1)!.body).toEqual({ name: 'delete_entry', mode: 'propose', hash: HASH });

  await section.getByRole('button', { name: 'Edit Plants' }).click();
  await section.getByLabel('Hours a proposed change waits for approval').fill('24');
  await section.getByRole('button', { name: 'Save' }).click();
  await expect(section.getByRole('form')).toHaveCount(0);
  expect(state.calls.at(-1)!.body).toEqual({ name: 'Plants', protectionLevel: 1, callTimeoutSeconds: 60, changeTtlHours: 24 });
  await expect(section.getByRole('link', { name: 'Proposed changes' })).toHaveAttribute('href', `/spaces/${SPACE_ID}/changes`);
});

test('a server that cannot be reached says so and can be asked again', async ({ authenticatedPage: page }) => {
  const { section, state } = await open(page, 'owner', { connections: [plants()] });
  state.fail['GET /c1/tools'] = '"Plants" cannot be reached.';
  await section.getByRole('button', { name: 'Tools of Plants' }).click();
  await expect(section.getByRole('alert')).toContainText('cannot be reached');
  state.fail = {};
  await section.getByRole('button', { name: 'Try again' }).click();
  await expect(section.getByRole('listitem', { name: 'list_entries' })).toBeVisible();
  await section.getByRole('button', { name: 'Pause Plants' }).click();
  await expect(section.getByRole('button', { name: 'Resume Plants' })).toBeVisible();
  await expect(section.getByRole('button', { name: 'Tools of Plants' })).toHaveCount(0);
  page.once('dialog', d => d.accept());
  await section.getByRole('button', { name: 'Remove Plants' }).click();
  await expect(section).toContainText('Nothing is connected yet.');
  expect(state.calls.map(c => c.method)).toEqual(['PATCH', 'DELETE']);
});

test('a list that fails to load is an error, not an empty list', async ({ authenticatedPage: page }) => {
  const { section, state } = await open(page, 'editor', { connections: [plants({ tools: ['list_entries'] })], fail: { 'GET ': 'Not now' } });
  await expect(section.getByRole('alert')).toContainText('Not now', { timeout: 20_000 });
  await expect(section).not.toContainText('Nothing is connected');
  delete state.fail['GET '];
  await section.getByRole('button', { name: 'Try again' }).click();
  // A member reads what there is and changes nothing.
  await expect(section).toContainText('Agents read with: list_entries');
  await expect(section.getByRole('button')).toHaveCount(0);
});

test('a guest is shown no connections', async ({ authenticatedPage: page }) => {
  await open(page, 'guest');
});

for (const colorScheme of ['light', 'dark'] as const) {
  test(`it fits a small phone and is accessible in ${colorScheme}`, async ({ authenticatedPage: page }) => {
    await page.emulateMedia({ colorScheme });
    await page.addInitScript(mode => localStorage.setItem('octipus-theme', mode), colorScheme);
    await page.setViewportSize({ width: 320, height: 640 });
    const long = plants({ name: 'A-connection-with-a-very-long-name-without-any-space-in-it', tools: ['list_entries'] });
    const { section, state } = await open(page, 'owner', { canSetUp: true, connections: [long] });
    state.tools[1].state = 'changed';
    state.tools[1].releasedDefinition = definition('delete_entry', true, 'x'.repeat(200));
    const check = async () => {
      expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
      const wide = await section.evaluate(el => [...el.querySelectorAll('*')].filter(e => e.getBoundingClientRect().right > innerWidth + 1).map(e => e.outerHTML.slice(0, 120)));
      expect(wide).toEqual([]);
      const { violations } = await new AxeBuilder({ page }).include('section[aria-label="Connections"]').analyze();
      expect(violations.map(v => [v.id, v.nodes.map(n => n.html)])).toEqual([]);
    };
    await section.getByRole('button', { name: /^Tools of/ }).click();
    await expect(section.getByRole('listitem', { name: 'delete_entry' })).toBeVisible();
    await section.getByRole('button', { name: 'Release for proposing: delete_entry' }).click();
    await check();
    await section.getByRole('button', { name: /^Set up again/ }).click();
    await check();
    await section.getByRole('button', { name: 'Add connection' }).click();
    await check();
  });
}
