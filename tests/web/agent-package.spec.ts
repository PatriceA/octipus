import { json } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';

const preview = {
  contentHash: `sha256:${'a'.repeat(64)}`, name: 'Bookkeeping', description: 'Keeps the books',
  persona: { name: 'Ledger', tone: 'dry', narration: 'off' },
  roles: [{ role: 'bookkeeper', systemPromptTemplate: 'Keep the books.', toolIds: ['filesystem', 'shell'], problem: null }],
  skills: [{ name: 'VAT rules', description: 'How VAT works', content: 'Charge VAT.', principles: [], bestPractices: [], antiPatterns: [], frameworks: [], roles: ['bookkeeper'], exists: true }],
  connectors: [{ name: 'Books', url: 'https://books.example/mcp', why: 'Reads invoices', configured: false }],
  schedules: [{ name: 'Month end', cron: '0 9 1 * *', timezone: 'UTC', prompt: 'Close the month.', exists: false }],
  tryIt: ['Check last month.'],
  findings: [{ kind: 'command', where: 'Sample task', message: 'Holds a command that deletes data, asks for root or runs a download.' }],
};

test('a package is read in full, and only what is ticked is installed', async ({ authenticatedPage: page }) => {
  await page.route(/\/api\/skills(\?.*)?$/, route => json(route, 200, { skills: [] }));
  await page.route('**/api/agent-packages/preview', route => json(route, 200, preview));
  let sent: Record<string, unknown> | null = null;
  await page.route('**/api/agent-packages/install', route => {
    sent = route.request().postDataJSON();
    return json(route, 200, { installed: { roles: ['bookkeeper'], skills: [], schedules: ['Month end'], persona: false }, skipped: [], tryIt: preview.tryIt });
  });
  await page.goto('/skills');
  await page.getByRole('button', { name: 'Packages' }).click();
  const dialog = page.getByRole('dialog', { name: 'Agent packages' });
  await dialog.getByLabel('Package JSON').fill('{"format":"octipus-agent-package"}');
  await dialog.getByRole('button', { name: 'Review' }).click();
  await expect(dialog.getByRole('alert')).toContainText('runs a download');
  await expect(dialog.getByText('Tools: filesystem, shell')).toBeVisible();
  await expect(dialog.getByText('Books · not set up')).toBeVisible();
  // The persona and the skill that already exists start unticked.
  await expect(dialog.getByLabel('Call the assistant Ledger')).not.toBeChecked();
  await expect(dialog.getByLabel('VAT rules')).toBeDisabled();
  await dialog.getByText('Task', { exact: true }).click();
  await expect(dialog.getByText('Close the month.')).toBeVisible();
  await dialog.getByRole('button', { name: 'Install 2 items' }).click();
  await expect(dialog.getByRole('status')).toContainText('Installed: Role bookkeeper, Schedule Month end (off).');
  expect(sent).toMatchObject({ contentHash: preview.contentHash, persona: false, roles: ['bookkeeper'], skills: [], schedules: ['Month end'] });
  await expect(dialog.getByRole('link', { name: 'Check last month.' })).toHaveAttribute('href', /\/chat\?new=1&prompt=Check/);
});

test('sharing shows the warnings before the download', async ({ authenticatedPage: page }) => {
  await page.route(/\/api\/skills(\?.*)?$/, route => json(route, 200, { skills: [] }));
  await page.route('**/api/hooks', route => json(route, 200, { hooks: [
    { id: 'h1', name: 'Month end', trigger: 'schedule', action: 'spawn_agent', triggerConfig: { cronExpression: '0 9 1 * *' } },
    { id: 'h2', name: 'Disk watch', trigger: 'schedule', action: 'spawn_agent', triggerConfig: { cronExpression: '* * * * *', watch: {} } },
  ] }));
  let asked: Record<string, unknown> | null = null;
  await page.route('**/api/agent-packages/export', route => {
    asked = route.request().postDataJSON();
    return json(route, 200, { package: { format: 'octipus-agent-package', version: 1, name: 'My books' }, findings: preview.findings });
  });
  await page.goto('/skills');
  await page.getByRole('button', { name: 'Packages' }).click();
  const dialog = page.getByRole('dialog', { name: 'Agent packages' });
  await dialog.getByRole('tab', { name: 'Share yours' }).click();
  await dialog.getByLabel('Package name').fill('My books');
  await dialog.getByLabel('Month end').check();
  await expect(dialog.getByLabel('Disk watch')).toHaveCount(0);
  await dialog.getByRole('button', { name: 'Build package' }).click();
  const download = page.waitForEvent('download');
  await dialog.getByRole('button', { name: 'Download anyway' }).click();
  expect((await download).suggestedFilename()).toBe('My_books.agent.json');
  expect(asked).toMatchObject({ name: 'My books', schedules: ['h1'], roles: [], persona: false });
});
