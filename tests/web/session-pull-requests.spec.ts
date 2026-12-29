import { expect, test } from './fixtures/auth';
import { json } from './fixtures/api-stubs';
import { openProject } from './fixtures/threads';
import { stubGateway } from './fixtures/gateway';

const AT = '2026-12-28T09:00:00.000Z';
const WHY = 'This space has no GitHub connection.';
const link = (number: number, more: object = {}) => ({
  id: `pr-${number}`, sessionId: 'sess-1', repo: 'o/r', number, url: `https://github.com/o/r/pull/${number}`,
  source: 'agent', state: 'open', title: 'Add the thing', checkedAt: AT, checkError: null, mergeOutcome: null, ...more,
});

test('a session shows its pull request, says why it is not checked, and links and unlinks one', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  let links = [link(7, { checkError: WHY })];
  const sent: string[] = [];
  await page.route('**/api/sessions', route => json(route, 200, { sessions: [
    { id: 'sess-1', title: 'Fix the importer', status: 'active', updatedAt: new Date().toISOString(), messageCount: 2 },
  ] }));
  await page.route('**/api/sessions/pull-requests', route => json(route, 200, { pullRequests: links }));
  await page.route('**/api/sessions/sess-1/pull-requests', async route => {
    if (route.request().method() === 'POST') {
      const { url } = route.request().postDataJSON() as { url: string };
      sent.push(`POST ${url}`);
      if (!url.startsWith('https://github.com/')) return json(route, 400, { error: 'Use the link of a pull request on GitHub.' });
      links = [...links, link(9, { source: 'user', state: 'merged', mergeOutcome: 'settled' })];
    }
    return json(route, 200, { pullRequests: links, settleLog: [
      { action: 'clean_worktrees', outcome: 'skipped', detail: 'Kept the worktree /w: it has uncommitted changes.', at: AT },
    ] });
  });
  await page.route('**/api/sessions/sess-1/pull-requests/pr-7', route => {
    sent.push(route.request().method());
    links = links.filter(item => item.number !== 7);
    return json(route, 200, { pullRequests: links });
  });

  await page.goto('/');
  await page.getByRole('navigation', { name: 'Workspace dock' }).getByRole('link', { name: 'Sessions', exact: true }).click();
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  await expect(launcher.getByText('PR #7 not checked')).toBeVisible();
  await launcher.getByRole('button', { name: 'Session actions' }).click();
  await launcher.getByRole('button', { name: 'pull requests' }).click();

  const dialog = page.getByRole('dialog', { name: 'Pull requests' });
  await expect(dialog.getByRole('alert')).toHaveText(`Could not be checked: ${WHY}`);
  await expect(dialog.getByText('Kept the worktree /w: it has uncommitted changes.', { exact: false })).toBeVisible();

  const field = dialog.getByLabel('Link a pull request on GitHub');
  await field.fill('https://example.com/o/r/pull/9');
  await dialog.getByRole('button', { name: 'Link', exact: true }).click();
  await expect(dialog.getByText('Use the link of a pull request on GitHub.')).toBeVisible();
  await field.fill('https://github.com/o/r/pull/9');
  await dialog.getByRole('button', { name: 'Link', exact: true }).click();
  await expect(dialog.getByRole('link', { name: 'o/r#9' })).toBeVisible();
  await expect(dialog.getByText('Merged. The session was settled.', { exact: false })).toBeVisible();
  await expect(field).toHaveValue('');

  await dialog.getByRole('button', { name: 'Unlink' }).first().click();
  await expect(dialog.getByRole('link', { name: 'o/r#7' })).toHaveCount(0);
  expect(sent).toEqual(['POST https://example.com/o/r/pull/9', 'POST https://github.com/o/r/pull/9', 'DELETE']);
  await dialog.getByRole('button', { name: 'Close' }).click();
  await expect(launcher.getByText('PR #9 merged')).toBeVisible();
});

test('the settle actions of a workspace are off until chosen, and a failed save says so', async ({ authenticatedPage: page }) => {
  await stubGateway(page);
  await openProject(page);
  const puts: unknown[] = [];
  let fail = false;
  await page.route('**/api/me/workspaces/*/settle-actions', route => {
    if (route.request().method() !== 'PUT') return json(route, 200, { cleanWorktrees: false, stopProcesses: false });
    puts.push(route.request().postDataJSON());
    return fail ? json(route, 500, { error: 'The database is away.' }) : json(route, 200, route.request().postDataJSON());
  });
  await page.goto('/workspace-setup');
  const card = page.getByRole('region', { name: 'When a session settles' });
  const stop = card.getByRole('checkbox', { name: 'Stop background commands the session started' });
  const clean = card.getByRole('checkbox', { name: 'Remove the worktrees made for the session' });
  await expect(stop).toBeEnabled();
  await expect(stop).not.toBeChecked();
  await expect(clean).not.toBeChecked();
  await stop.check();
  await expect(stop).toBeChecked();
  fail = true;
  await clean.click();
  await expect(card.getByRole('alert')).toContainText('Not saved. The database is away.');
  await expect(clean).not.toBeChecked();
  expect(puts).toEqual([{ cleanWorktrees: false, stopProcesses: true }, { cleanWorktrees: true, stopProcesses: true }]);
});
