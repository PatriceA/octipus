import { json, stubAllDefaults } from './fixtures/api-stubs';
import { expect, STUB_USER, test } from './fixtures/auth';

/** "Report a problem" (docs/TROUBLESHOOTING.md): a redacted draft the person edits; nothing is sent. */

const hoursAgo = (h: number) => new Date(Date.now() - h * 3_600_000).toISOString();
const run = (over: Record<string, unknown>) => ({ id: 'r', sessionId: 's', userId: 'u', topic: 'secret topic', role: 'coder', model: 'cli/claude-code', status: 'failed', iteration: 1, createdAt: hoursAgo(1), ...over });

test('drafts an issue with redacted details that can be edited', async ({ authenticatedPage: page }) => {
  await stubAllDefaults(page);
  await page.route('**/api/health/detailed', route => json(route, 200, { status: 'ok', version: '1.2.3', health: {
    ollama: { service: 'ollama', status: 'unhealthy' }, openai: { service: 'openai', status: 'not_configured' }, database: { service: 'database', status: 'healthy' },
  } }));
  await page.route('**/api/models', route => json(route, 200, { models: [{ id: 'm', name: 'm', provider: 'anthropic', modelId: 'claude-x', isDefault: true, isEnabled: true, topics: [], metadata: {} }] }));
  await page.route('**/api/agents?**', route => json(route, 200, { agents: [
    run({ error: 'Login of jo@example.com failed at https://intern.example.com/x with sk-ant-abcdefghijklmnop1234 in /home/jo/work from 10.1.2.3, token=hunter22' }),
    run({ role: 'old', createdAt: hoursAgo(30), error: 'too old' }),
    run({ role: 'fine', status: 'completed' }),
  ] }));
  await page.goto('/skills');
  // Something goes wrong in this window first, once the page runs.
  await expect(page.getByRole('button', { name: STUB_USER.username, exact: true })).toBeVisible();
  await page.evaluate(() => window.dispatchEvent(new ErrorEvent('error', { message: 'x is undefined' })));

  await page.getByRole('button', { name: STUB_USER.username, exact: true }).click();
  await page.getByRole('button', { name: 'report a problem' }).click();
  const dialog = page.getByRole('dialog', { name: 'Report a problem' });
  const details = dialog.getByLabel(/^Details/);
  await expect(details).toHaveValue(/Octipus: 1\.2\.3 \(web app\)/);
  const text = await details.inputValue();
  expect(text).toContain('Page: /skills');
  expect(text).toContain('Default model: anthropic claude-x');
  expect(text).toContain('Services with problems: ollama (unhealthy)\n');
  expect(text).toContain('Page error: x is undefined');
  expect(text).toContain('- coder on cli/claude-code: Login of <email> failed at <url> with <key> in /home/<user>/work from <ip>, token=<key>');
  for (const hidden of ['too old', 'fine on', 'secret topic', 'jo@', 'intern.', 'hunter22', 'abcdefgh']) expect(text).not.toContain(hidden);

  await expect(dialog.getByRole('button', { name: 'Continue on GitHub' })).toBeDisabled();
  await dialog.getByLabel('Title').fill('Runs fail & stop');
  await dialog.getByLabel(/^What happened/).fill('It stops.');
  await details.fill('Only this line');
  const link = new URL(await dialog.getByRole('link', { name: 'Continue on GitHub' }).getAttribute('href') ?? '');
  expect(link.origin + link.pathname).toBe('https://github.com/PatriceA/octipus/issues/new');
  expect(link.searchParams.get('title')).toBe('Runs fail & stop');
  expect(link.searchParams.get('body')).toBe('It stops.\n\n### Details\n\n```text\nOnly this line\n```\n');

  // A draft too long for an address is shortened, and says so.
  await details.fill(Array.from({ length: 400 }, (_, n) => `line ${n} with ümläuts`).join('\n'));
  await expect(dialog.getByRole('status')).toContainText('too long for a link');
  const long = await dialog.getByRole('link', { name: 'Continue on GitHub' }).getAttribute('href') ?? '';
  expect(long.length).toBeLessThanOrEqual(7_500);
  expect(new URL(long).searchParams.get('body')).toContain('(shortened)');
});

test('a refused request is remembered without its ids, and missing sources are said', async ({ authenticatedPage: page }) => {
  await stubAllDefaults(page);
  await page.route('**/api/health/detailed', route => json(route, 403, { error: 'no' }));
  await page.route('**/api/agents?**', route => json(route, 500, { error: 'Broken for 0b8f7c1e-1111-4222-8333-444455556666' }));
  await page.goto('/agents/history');
  await page.getByRole('button', { name: STUB_USER.username, exact: true }).click();
  await page.getByRole('button', { name: 'report a problem' }).click();
  const details = page.getByRole('dialog', { name: 'Report a problem' }).getByLabel(/^Details/);
  await expect(details).toHaveValue(/Octipus: unknown/);
  await expect(details).toHaveValue(/GET \/agents: 500 Broken for <id>/);
  await expect(details).toHaveValue(/Failed runs in the last 24 hours: could not be read/);
});
