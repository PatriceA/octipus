import { test, expect } from './fixtures/auth';
import { stubAllDefaults } from './fixtures/api-stubs';

const server = (name: string, command: string) => ({ isEnabled: false, transport: 'stdio', command, args: ['-y'], env: { GITHUB_TOKEN: '' }, name });
const PLAN = {
  read: ['/home/octipus/.claude.json'],
  servers: [
    { name: 'issues', source: 'Claude Code', exists: false, needs: ['variable GITHUB_TOKEN'], server: server('issues', 'issues-mcp') },
    { name: 'db', source: 'Codex', exists: false, needs: [], server: server('db', 'db-mcp') },
    { name: 'filesystem', source: 'Codex', exists: true, needs: [], server: server('filesystem', 'fs-mcp') },
  ],
  instructions: [{ source: 'Claude Code', text: 'Answer briefly.' }],
  problems: ['old (Codex) is left out: this kind of connection is not supported.'],
};

test('an import shows its plan first and creates only what is ticked, switched off', async ({ authenticatedPage: page }) => {
  await stubAllDefaults(page);
  const writes: Array<{ path: string; body: Record<string, unknown> }> = [];
  await page.route('**/api/onboarding/import', (route) => route.fulfill({ json: PLAN }));
  await page.route(/\/api\/(mcp\/servers|notes|notes\/n1\/pin)$/, (route) => {
    if (route.request().method() === 'GET') return route.fallback();
    const path = new URL(route.request().url()).pathname;
    writes.push({ path, body: route.request().postDataJSON() });
    return route.fulfill(path.endsWith('/notes') ? { status: 409, json: { error: 'A note with this title exists' } } : { json: {} });
  });
  await page.goto('/mcp');
  await page.getByRole('button', { name: 'Import', exact: true }).click();
  const dialog = page.getByRole('dialog', { name: /Import from Claude Code/ });
  await expect(dialog).toContainText('To fill in: variable GITHUB_TOKEN');
  await expect(dialog).toContainText('a server with this name is already here');
  await expect(dialog).toContainText('old (Codex) is left out');
  await expect(dialog.getByRole('checkbox', { name: 'filesystem' })).toHaveCount(0);
  expect(writes).toEqual([]);

  await dialog.getByRole('checkbox', { name: 'db' }).uncheck();
  await dialog.getByRole('button', { name: 'Import 2' }).click();
  await expect(dialog).toContainText('issues: imported');
  await expect(dialog).toContainText('Instructions from Claude Code: A note with this title exists');
  expect(writes).toEqual([
    { path: '/api/mcp/servers', body: PLAN.servers[0].server },
    { path: '/api/notes', body: { title: 'Instructions from Claude Code', body: 'Answer briefly.', createOnly: true } },
  ]);
});

test('a configuration of another machine can be pasted', async ({ authenticatedPage: page }) => {
  await stubAllDefaults(page);
  await page.route('**/api/onboarding/import', (route) => {
    const text = route.request().method() === 'POST' ? route.request().postDataJSON().text : null;
    return route.fulfill({ json: { read: [], instructions: [], problems: [], servers: text === '{"mcpServers":{}}' ? PLAN.servers.slice(1, 2) : [] } });
  });
  await page.goto('/mcp');
  await page.getByRole('button', { name: 'Import', exact: true }).click();
  const dialog = page.getByRole('dialog', { name: /Import from Claude Code/ });
  await expect(dialog).toContainText('Nothing was found on the Octipus machine.');
  await expect(dialog.getByRole('button', { name: 'Import 0' })).toBeDisabled();
  await dialog.getByText('The configuration is on another machine').click();
  await dialog.getByRole('textbox').fill('{"mcpServers":{}}');
  await dialog.getByRole('button', { name: 'Read it' }).click();
  await expect(dialog.getByRole('button', { name: 'Import 1' })).toBeEnabled();
});
