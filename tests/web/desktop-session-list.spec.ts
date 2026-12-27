import { expect, test } from './fixtures/auth';
import { json } from './fixtures/api-stubs';
import { stubGateway } from './fixtures/gateway';

test('Browse sessions stays available after unpinning the shortcut and includes completed conversations', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  const updatedAt = new Date().toISOString();
  await page.route('**/api/sessions', route => json(route, 200, { sessions: [
    { id: 'sess-1', title: 'Release notes from mobile', status: 'completed', channelType: 'telegram', updatedAt, messageCount: 1, tokenCount: 0 },
  ] }));
  await page.route('**/api/sessions/sess-1/messages?**', route => json(route, 200, {
    messages: [{ id: 'release-notes', role: 'user', content: 'Draft the release notes', createdAt: updatedAt }],
  }));
  await page.goto('/');
  const dock = page.getByRole('navigation', { name: 'Workspace dock' });
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  await dock.getByRole('button', { name: 'Open Octipus launcher' }).click();
  await launcher.getByRole('button', { name: 'Manage shortcuts' }).click();
  await launcher.getByRole('button', { name: 'More actions for Sessions', exact: true }).click();
  await launcher.getByRole('button', { name: 'Unpin Sessions' }).click();
  await launcher.getByRole('button', { name: 'Back to launcher' }).click();
  const row = launcher.getByRole('button', { name: /Open conversation Release notes from mobile/ });
  await launcher.getByRole('button', { name: 'Browse sessions' }).click();
  await expect(row).toBeVisible();
  await launcher.getByRole('button', { name: 'Close launcher' }).click();

  await dock.getByRole('link', { name: 'Sessions', exact: true }).click();
  await launcher.getByRole('searchbox', { name: 'Search sessions' }).fill('telegram');
  await row.click();
  await expect(page.getByRole('region', { name: 'Release notes from mobile pane' }).getByTestId('chat-timeline')).toContainText('Draft the release notes');
  await expect(page).toHaveURL(/\/$/);
});

test('desktop Sessions filters verified activity and remembers the chosen density', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  const updatedAt = new Date().toISOString();
  let recordedState = 'blocked';
  const session = (id: string, title: string) => ({ id, title, updatedAt, messageCount: 1, status: 'active' });
  await page.route('**/api/sessions', route => json(route, 200, { sessions: [
    { ...session('running', 'Prepare release'), context: { devMode: true, projectName: 'Packaging' } },
    session('approval', 'Review the draft'),
    session('paused', 'Import issues'),
    { ...session('previous', 'Investigate sync'), status: 'failed' },
    session('blocked', 'Prepare invoices'),
    { ...session('keep', 'Meeting notes'), pinned: true },
  ] }));
  await page.route('**/api/sessions/desk', route => json(route, 200, {
    observedAt: updatedAt, warnings: [], total: 1, sessions: [{
      id: 'blocked', title: 'Prepare invoices', state: recordedState, activity: 'Review invoices',
      next: null, outcome: null, updatedAt, plan: null, events: [], pipelineId: null,
    }],
  }));
  await page.route('**/api/sessions/desk?view=live', route => json(route, 200, {
    observedAt: updatedAt, warnings: [], sessions: [
      { id: 'running', title: 'Prepare release', running: true, queued: 0, needsInput: false, pipeline: null },
      { id: 'approval', title: 'Review the draft', running: true, queued: 0, needsInput: true, pipeline: null },
      { id: 'paused', title: 'Import issues', running: false, queued: 0, needsInput: false, pipeline: { id: 'pipeline', status: 'paused', pausing: false } },
      { id: 'unknown', title: 'Unconfirmed session', running: false, queued: 0, needsInput: true, pipeline: null },
    ],
  }));

  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto('/settings?tab=appearance');
  await page.getByLabel('Session list density').selectOption('compact');
  await page.goto('/chat?session=running');
  const dock = page.getByRole('navigation', { name: 'Workspace dock' });
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  const openSessions = () => dock.getByRole('link', { name: 'Sessions', exact: true }).click();
  await openSessions();

  const filter = launcher.getByLabel('Filter sessions');
  const search = launcher.getByRole('searchbox', { name: 'Search sessions' });
  const runningRow = page.getByRole('button', { name: /Open conversation Prepare release/ });
  await expect(page.locator('[data-session-density="compact"]')).toHaveCount(6);
  await filter.selectOption('working');
  await expect(runningRow).toContainText('Working');
  await expect(page.getByRole('button', { name: /Open conversation Import issues/ })).toHaveCount(0);
  await search.fill('Packaging');
  await expect(runningRow).toBeVisible();
  await search.fill('something else');
  await expect(page.getByText('No session names match your search or filter.')).toBeVisible();
  await search.clear();

  await expect.poll(() => gateway.subscribed()).toBeGreaterThan(0);
  gateway.event('agent.blocked', { agentId: 'worker', reason: 'waiting for a child', blockedForMs: 20000 }, 'running');
  await filter.selectOption('blocked');
  await expect(runningRow).toContainText('Blocked');
  await expect(page.getByRole('button', { name: /Open conversation Prepare invoices/ })).toContainText('Blocked');
  recordedState = 'updated';
  gateway.event('session.stopped', {}, 'blocked');
  await expect(page.getByRole('button', { name: /Open conversation Prepare invoices/ })).toHaveCount(0);
  await filter.selectOption('needsYou');
  await expect(page.getByRole('button', { name: /Open conversation Review the draft/ })).toContainText('Needs you');
  await expect(page.getByRole('button', { name: /Open conversation Unconfirmed session/ })).toHaveCount(0);
  await filter.selectOption('paused');
  await page.getByRole('button', { name: /Open conversation Import issues/ }).click();
  await expect(page.getByRole('region', { name: 'Import issues pane' })).toBeVisible();
  await expect(page).toHaveURL(/session=running$/);
  await openSessions();
  await filter.selectOption('saved');
  await expect(page.getByRole('button', { name: /Open conversation Meeting notes/ })).toBeVisible();
  await page.reload();
  await openSessions();
  await filter.selectOption('failed');
  await expect(page.getByRole('button', { name: /Open conversation Investigate sync/ })).toContainText('Failed');
});

test('rename, keep, and delete remain available from the launcher Sessions list', async ({ authenticatedPage: page }) => {
  const id = 'editable-session';
  let sessions = [{ id, title: 'Release checklist', pinned: false, status: 'active', messageCount: 1, updatedAt: new Date().toISOString() }];
  const writes: unknown[] = [];
  await page.route('**/api/sessions', route => json(route, 200, { sessions }));
  await page.route(`**/api/sessions/${id}`, route => {
    if (route.request().method() === 'DELETE') {
      writes.push('delete');
      sessions = [];
      return json(route, 200, { ok: true });
    }
    const patch = route.request().postDataJSON();
    writes.push(patch);
    sessions = sessions.map(session => ({ ...session, ...patch }));
    return json(route, 200, sessions[0]);
  });

  await page.goto('/settings?tab=appearance');
  await page.getByRole('navigation', { name: 'Workspace dock' }).getByRole('link', { name: 'Sessions', exact: true }).click();
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  const actions = launcher.getByRole('button', { name: 'Session actions' });
  await actions.click();
  await launcher.getByRole('button', { name: 'rename', exact: true }).click();
  const rename = launcher.getByRole('textbox');
  await rename.fill('Review checklist');
  await rename.press('Enter');
  await expect(launcher.getByRole('button', { name: /Open conversation Review checklist/ })).toBeVisible();

  await actions.click();
  await launcher.getByRole('button', { name: 'keep', exact: true }).click();
  await launcher.getByLabel('Filter sessions').selectOption('saved');
  await expect(launcher.getByRole('button', { name: /Open conversation Review checklist/ })).toBeVisible();

  await actions.click();
  await launcher.getByRole('button', { name: 'delete', exact: true }).click();
  await launcher.getByRole('button', { name: 'confirm?', exact: false }).click();
  await expect(launcher.getByRole('button', { name: /Open conversation Review checklist/ })).toHaveCount(0);
  expect(writes).toEqual([{ title: 'Review checklist' }, { pinned: true }, 'delete']);
  await expect(page).toHaveURL(/\/settings\?tab=appearance$/);
});

test('sessions are snoozed, settled and brought back; a week idle settles one by itself', async ({ authenticatedPage: page }) => {
  const now = Date.now();
  const at = (days: number) => new Date(now + days * 86_400_000).toISOString();
  const session = (id: string, title: string, over: Record<string, unknown> = {}) =>
    ({ id, title, status: 'active', messageCount: 1, updatedAt: at(0), snoozedUntil: null, settledAt: null, ...over });
  let sessions = [
    session('fresh', 'Plan the week'),
    session('old', 'Last month’s notes', { updatedAt: at(-30) }),
    session('slept', 'Call the bank', { snoozedUntil: at(1) }),
    session('woken', 'Order seeds', { snoozedUntil: at(-1) }),
    session('kept', 'Family recipes', { pinned: true, updatedAt: at(-30) }),
  ];
  const writes: Array<[string, Record<string, unknown>]> = [];
  await page.route('**/api/sessions', route => json(route, 200, { sessions }));
  await page.route('**/api/sessions/*', route => {
    if (route.request().method() !== 'PATCH') return route.fallback();
    const id = route.request().url().split('/').pop()!;
    const patch = route.request().postDataJSON();
    writes.push([id, patch]);
    sessions = sessions.map(s => s.id !== id ? s : 'settled' in patch
      ? { ...s, settledAt: patch.settled ? at(0) : null, updatedAt: at(0) } : { ...s, ...patch });
    return json(route, 200, {});
  });

  await page.goto('/settings?tab=appearance');
  await page.getByRole('navigation', { name: 'Workspace dock' }).getByRole('link', { name: 'Sessions', exact: true }).click();
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  const row = (title: string) => launcher.getByRole('button', { name: new RegExp(`Open conversation ${title}`) });
  const actions = (title: string) => row(title).locator('..').getByRole('button', { name: 'Session actions' });

  // Set aside ones are folded away; a kept one and an ended snooze are not.
  await expect(row('Plan the week')).toBeVisible();
  await expect(row('Order seeds')).toBeVisible();
  await expect(row('Family recipes')).toBeVisible();
  await expect(row('Last month’s notes')).toHaveCount(0);
  await expect(row('Call the bank')).toHaveCount(0);
  await launcher.getByRole('button', { name: 'Snoozed 1' }).click();
  await expect(row('Call the bank')).toContainText('until');
  await actions('Call the bank').click();
  await launcher.getByRole('button', { name: 'wake', exact: true }).click();
  await expect(launcher.getByRole('button', { name: 'Snoozed 1' })).toHaveCount(0);

  await actions('Plan the week').click();
  await launcher.getByRole('button', { name: 'settle', exact: true }).click();
  await expect(launcher.getByRole('button', { name: 'Settled 2' })).toBeVisible();
  await expect(row('Plan the week')).toHaveCount(0);
  // A search looks into the folded groups.
  await launcher.getByRole('searchbox', { name: 'Search sessions' }).fill('month');
  await expect(row('Last month’s notes')).toBeVisible();
  await actions('Last month’s notes').click();
  await launcher.getByRole('button', { name: 'reopen' }).click();
  await launcher.getByRole('searchbox', { name: 'Search sessions' }).clear();
  await expect(row('Last month’s notes')).toBeVisible();

  await actions('Order seeds').click();
  await launcher.getByRole('button', { name: 'snooze until tomorrow' }).click();
  // The group was opened above and stays open.
  await expect(launcher.getByRole('button', { name: 'Snoozed 1' })).toHaveAttribute('aria-expanded', 'true');
  await expect(row('Order seeds')).toContainText('until');
  expect(writes.map(([id, patch]) => [id, Object.keys(patch)[0], patch.settled ?? (patch.snoozedUntil === null ? null : 'later')])).toEqual([
    ['slept', 'snoozedUntil', null], ['fresh', 'settled', true], ['old', 'settled', false], ['woken', 'snoozedUntil', 'later'],
  ]);
});
