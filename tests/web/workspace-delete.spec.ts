import AxeBuilder from '@axe-core/playwright';
import type { Page, Route } from '@playwright/test';
import { json } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';
import { openProject, threadList } from './fixtures/threads';

const shown = {
  workspaceId: 'ws-solar', name: 'Solar map', digest: 'first',
  counts: [{ kind: 'chats', count: 12 }, { kind: 'notes', count: 1 }, { kind: 'memoryFacts', count: 1234 }, { kind: 'skills', count: 1 }, { kind: 'skillProposals', count: 2 }, { kind: 'recordsElsewhere', count: 1 }, { kind: 'worktrees', count: 3 }, { kind: 'hats', count: 2 }],
  files: { count: 40, bytes: 1_572_864, complete: false },
  stays: [
    { kind: 'global_entries', count: 1 }, { kind: 'repository', label: '/home/me/projects/solar' }, { kind: 'shared_folder', label: '/data/default' }, { kind: 'worktree', label: '/home/me/worktrees/solar-1' },
    { kind: 'linked_folder', label: '/disk/solar' }, { kind: 'documents_elsewhere', label: '/old/solar', count: 2 },
    { kind: 'branches' }, { kind: 'remote_files', label: 'box' }, { kind: 'learned' }, { kind: 'global_schedule', count: 1 }, { kind: 'usage_history' }, { kind: 'audit_history' }, { kind: 'vendor_history' }, { kind: 'backups' }, { kind: 'moon' },
  ],
  running: { chats: 1, agents: 2, pipelines: 0, jobs: 0, scans: 1, companion: true },
};
type Answer = (route: Route) => Promise<void>;

type State = 'stopping' | 'deleting' | 'cleaning' | 'done';
const progress = (state: State, left: string[] = [], failing = false) => ({ workspaceId: 'ws-solar', name: 'Solar map', state, left, failing });

/** Solar map is selected. `answers` answer the DELETE requests in turn; `sent` has what they asked. */
async function setup(page: Page, answers: Answer[] = []) {
  await stubGateway(page);
  await openProject(page);
  await page.route('**/api/me/workspaces/overview', route => json(route, 200, { workspaces: [], warnings: [] }));
  await page.route('**/api/companion/settings', route => json(route, 200, {
    enabled: false, supervisorSessionId: null, modelName: '', autonomy: 'observe', dailyTokenBudget: 750_000, revision: 0, settingsId: null,
  }));
  await page.route('**/api/companion/threads?*', route => json(route, 200, threadList([])));
  const sent: unknown[] = [];
  const state: { gone: boolean; now: object; deletions: object[] } = { gone: false, now: shown, deletions: [] };
  await page.route('**/api/me/workspaces', route => state.gone && route.request().method() === 'GET'
    ? json(route, 200, { workspaces: [{ id: 'ws-1', slug: 'default', name: 'Default', isDefault: true }], deletions: state.deletions }) : route.fallback());
  await page.route('**/api/me/workspaces/ws-solar/deletion', route => json(route, 200, state.now));
  await page.route('**/api/me/workspaces/ws-solar', route => {
    if (route.request().method() !== 'DELETE') return route.fallback();
    sent.push(route.request().postDataJSON());
    const answer = answers.shift();
    if (!answer) throw new Error('A request nobody expected');
    return answer(route);
  });
  /** Agreed to; from then on the server says how far it is. */
  const becomes = (now: State, left: string[] = []) => {
    state.now = progress(now, left);
    state.gone = true;
    state.deletions = [state.now];
  };
  const accepted = (then: State = 'done'): Answer => route => { becomes(then); return json(route, 202, progress('stopping')); };
  return { sent, accepted, becomes, state };
}
const refusal = (status: number, code: string, more: object = {}): Answer => route => json(route, status, { error: 'Refused', code, ...more });
const picker = (page: Page) => page.getByRole('button', { name: /Switch workspace/ });
const popup = (page: Page) => page.getByRole('dialog', { name: 'Workspaces', exact: true });
const dialog = (page: Page) => page.getByRole('dialog', { name: 'Delete Solar map?' });
const field = (page: Page) => dialog(page).getByRole('textbox', { name: /type the name of the workspace/ });
const confirm = (page: Page) => dialog(page).getByRole('button', { name: 'Delete workspace' });
const notice = (page: Page) => page.getByTestId('workspace-notice');
const items = (page: Page, heading: string) => dialog(page).getByRole('region', { name: heading }).getByRole('listitem');

async function open(page: Page, path = '/') {
  await page.goto(path);
  await expect(picker(page)).toContainText('Solar map');
  await picker(page).click();
  await popup(page).getByRole('button', { name: 'delete Solar map…' }).click();
  await expect(field(page)).toBeVisible();
}

for (const [device, viewport] of [['desktop', { width: 1280, height: 800 }], ['small phone', { width: 320, height: 568 }]] as const) {
  test.describe(device, () => {
    test.use({ viewport });

    for (const colorScheme of ['light', 'dark'] as const) test(`the dialog says what goes, what stays and what is stopped, ${colorScheme}`, async ({ authenticatedPage: page }) => {
      await page.emulateMedia({ colorScheme });
      const { sent } = await setup(page);
      await open(page);
      await expect(dialog(page)).toContainText('This cannot be undone.');
      await expect(items(page, 'What is deleted')).toHaveText([
        '12 chats with their messages', '1 note', '1,234 remembered facts', '1 skill', '2 skill suggestions', '1 record of its types that is filed elsewhere', '3 worktrees, also the files in them that Git ignores', '2 other entries (hats)',
        'More than 40 files (1.5 MB) that Octipus keeps for it', 'Uploads and tool results of its chats, also those inside your repositories',
        /^Messages, mail and automatic runs that still arrive/, 'Its name, settings and instructions',
      ]);
      await expect(items(page, 'What stays')).toHaveText([
        /^Every Git repository/, /^Repositories that are not in this list/, '1 entry that applies to all your workspaces', 'Your folder /home/me/projects/solar and the work in it',
        'The folder /data/default: work without a workspace uses it too', 'The worktree /home/me/worktrees/solar-1: it holds changes nobody committed or a repository of its own, or something else works in it',
        'The files in /disk/solar, also uploads: the workspace’s folder is a link to them', '2 document files in /old/solar, outside the folder for documents',
        'The Git branches of its worktrees, with their commits', 'Files on the other machine of the environment box', /^What Octipus learned about you/,
        '1 schedule for all your workspaces: the next run starts a new chat in your default workspace',
        /^What the work here has cost/, /^The audit log/, /command-line agents/, /^Backups/, 'Other: moon', 'Your other workspaces and shared spaces',
      ]);
      await expect(dialog(page).getByRole('region', { name: 'Running work is stopped' })).toContainText('Running or waiting now: 1 chat, 2 agents, 1 folder scan, the Companion.');

      const area = (await dialog(page).boundingBox())!;
      expect(area.x).toBeGreaterThanOrEqual(0);
      expect(area.x + area.width).toBeLessThanOrEqual(viewport.width);
      expect(area.y).toBeGreaterThanOrEqual(0);
      expect(area.y + area.height).toBeLessThanOrEqual(viewport.height);
      expect(await dialog(page).evaluate(node => node.scrollWidth <= node.clientWidth)).toBe(true);
      expect((await new AxeBuilder({ page }).include('dialog[open]').analyze()).violations).toEqual([]);

      for (const wrong of ['', 'solar map', 'Solar ma']) {
        await field(page).fill(wrong);
        await expect(confirm(page)).toBeDisabled();
        await field(page).press('Enter');
      }
      await field(page).fill(' Solar map ');
      await expect(confirm(page)).toBeEnabled();
      await confirm(page).scrollIntoViewIfNeeded();
      await expect(confirm(page)).toBeInViewport();
      await dialog(page).getByRole('button', { name: 'Keep it' }).click();
      await expect(dialog(page)).toHaveCount(0);
      await expect(picker(page)).toBeFocused();
      expect(sent).toEqual([]);
    });
  });
}

const drafts = (page: Page) => page.evaluate(() => Object.keys(localStorage).filter(key => /^octipus.(note|chat)-draft/.test(key)).sort());
const keepDrafts = (page: Page) => page.evaluate(() => {
  const text = JSON.stringify({ title: '', body: 'Panels', tags: [], noteKind: 'note', savedAt: Date.now() });
  localStorage.setItem('octipus.note-draft.ws-solar.new-x', text);
  localStorage.setItem('octipus.note-draft.ws-1.new-y', text);
});
const denied = (page: Page, deletion?: 'deleting' | 'deleted') => page.evaluate(detail =>
  window.dispatchEvent(new CustomEvent('workspace:denied', { detail })), { workspaceId: 'ws-solar', deletion });

test('deleting is followed to its end, and nothing of the old workspace stays on this device', async ({ authenticatedPage: page }) => {
  const answers: Answer[] = [];
  const { sent, accepted, becomes } = await setup(page, answers);
  answers.push(accepted('stopping'));
  await open(page, '/tasks');
  await keepDrafts(page);
  await field(page).fill('Solar map');
  await field(page).press('Enter');
  await expect(dialog(page).getByRole('status')).toContainText('goes on when you close this');
  await expect(confirm(page)).toHaveCount(0);
  // A refused read in the background is no news here.
  await denied(page, 'deleting');
  await expect(dialog(page)).toBeVisible();
  await expect(notice(page)).toHaveCount(0);
  expect((await drafts(page)).length).toBe(2);
  becomes('done');
  await expect(dialog(page)).toHaveCount(0);
  await expect(notice(page)).toHaveText('Deleted Solar map.');
  await expect(picker(page)).toContainText('default');
  expect(sent).toEqual([{ digest: 'first', name: 'Solar map' }]);
  expect(await drafts(page)).toEqual(['octipus.note-draft.ws-1.new-y']);
  await picker(page).click();
  await expect(popup(page).getByTestId('my-workspaces').getByRole('button')).toHaveText([/Default/]);
  await expect(popup(page).getByRole('list', { name: 'Deleted workspaces' })).toHaveCount(0);
  await page.reload();
  await expect(picker(page)).toContainText('default');
  await expect(notice(page)).toHaveCount(0);
});

test('closing the dialog leaves the workspace, and how it ended is said later', async ({ authenticatedPage: page }) => {
  const answers: Answer[] = [];
  const { accepted, becomes, state } = await setup(page, answers);
  answers.push(accepted('stopping'), accepted('stopping'));
  await open(page);
  await keepDrafts(page);
  await field(page).fill('Solar map');
  await confirm(page).click();
  await dialog(page).getByRole('button', { name: 'Close' }).click();
  await expect(dialog(page)).toHaveCount(0);
  await expect(notice(page)).toHaveText('Solar map is being deleted.');
  await expect(picker(page)).toContainText('default');
  // It may come back, so its drafts are still there. Until then nobody goes back into it.
  expect((await drafts(page)).length).toBe(2);
  await picker(page).click();
  await expect(popup(page).getByRole('list', { name: 'Deleted workspaces' })).toContainText('Solar map is being deleted.');
  await expect(popup(page).getByTestId('my-workspaces')).not.toContainText('Solar map');
  await page.keyboard.press('Escape');
  state.now = shown;
  state.gone = false;
  await expect(notice(page)).toContainText('Solar map was not deleted: some of its work did not stop in time');
  await picker(page).click();
  await popup(page).getByRole('button', { name: /^Solar map/ }).click();
  await picker(page).click();
  await popup(page).getByRole('button', { name: 'delete Solar map…' }).click();
  await field(page).fill('Solar map');
  await confirm(page).click();
  await expect(dialog(page).getByRole('status')).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(dialog(page)).toHaveCount(0);
  becomes('done');
  await expect(notice(page)).toHaveText('Deleted Solar map.');
  expect(await drafts(page)).toEqual(['octipus.note-draft.ws-1.new-y']);
});

test('a message not sent yet goes with its workspace, also one another tab kept', async ({ authenticatedPage: page }) => {
  const answers: Answer[] = [];
  const { accepted } = await setup(page, answers);
  answers.push(accepted());
  await page.goto('/chat');
  await page.getByRole('textbox', { name: /message/i }).first().fill('Panels on the roof');
  const chat = async () => (await drafts(page)).filter(key => key.startsWith('octipus.chat-draft.'));
  await expect.poll(async () => (await chat()).length).toBe(1);
  await page.evaluate(([own]) => localStorage.setItem(own.replace(/\["ws-solar",/, '["ws-solar","elsewhere",'), localStorage[own]), await chat());
  expect(await chat()).toHaveLength(2);
  await picker(page).click();
  await popup(page).getByRole('button', { name: 'delete Solar map…' }).click();
  await field(page).fill('Solar map');
  await confirm(page).click();
  await expect(notice(page)).toHaveText('Deleted Solar map.');
  expect(await chat()).toEqual([]);
});

test('files that could not be removed are named where the workspaces are', async ({ authenticatedPage: page }) => {
  const answers: Answer[] = [];
  const { accepted, becomes } = await setup(page, answers);
  answers.push(accepted('cleaning'));
  await open(page);
  await field(page).fill('Solar map');
  await confirm(page).click();
  await expect(notice(page)).toHaveText('Deleted Solar map. Remaining files are being removed.');
  becomes('cleaning', ['/data/a', '/data/b']);
  await picker(page).click();
  const pending = popup(page).getByRole('list', { name: 'Deleted workspaces' });
  await pending.getByText('Solar map was deleted, but 2 things could not be removed yet.').click();
  await expect(pending.getByText('/data/b')).toBeVisible();
  expect((await new AxeBuilder({ page }).include('[aria-label="Deleted workspaces"]').analyze()).violations).toEqual([]);
});

for (const [left, text] of [[['/data/a'], 'Something is left: the list of workspaces names it.'], [[], 'The last checks failed: the server log says why.']] as const)
  test(`files that were given up are not said to go on being removed, ${left.length} named`, async ({ authenticatedPage: page }) => {
    const answers: Answer[] = [];
    const { state } = await setup(page, answers);
    answers.push(route => {
      state.now = progress('done', [...left], true);
      state.gone = true;
      state.deletions = [state.now];
      return json(route, 202, progress('stopping'));
    });
    await open(page);
    await field(page).fill('Solar map');
    await confirm(page).click();
    await expect(notice(page)).toHaveText(`Deleted Solar map. ${text}`);
    await picker(page).click();
    await expect(popup(page).getByRole('list', { name: 'Deleted workspaces' })).toContainText(left.length ? 'Solar map was deleted, but 1 thing is still there.' : 'The last checks failed; the server log says why.');
  });

test('a changed workspace is shown again before it can be deleted', async ({ authenticatedPage: page }) => {
  const answers: Answer[] = [refusal(409, 'content_changed', { preview: { ...shown, digest: 'second', counts: [{ kind: 'chats', count: 13 }] } })];
  const { sent, accepted, state } = await setup(page, answers);
  answers.push(accepted());
  await open(page);
  await field(page).fill('Solar map');
  await confirm(page).click();
  const alert = dialog(page).getByRole('alert');
  await expect(alert).toContainText('Nothing was deleted: the workspace has changed');
  await expect(alert).toContainText('you can stop the work first');
  await expect(alert).toBeFocused();
  await expect(items(page, 'What is deleted').first()).toHaveText('13 chats with their messages');
  await expect(field(page)).toHaveValue('');
  await expect(confirm(page)).toBeDisabled();

  const idle = { ...shown, digest: 'third', running: { chats: 0, agents: 0, pipelines: 0, jobs: 0, scans: 0, companion: false } };
  await page.route('**/api/me/workspaces/ws-solar/deletion/stop', route => {
    expect(route.request().method()).toBe('POST');
    state.now = idle;
    return json(route, 200, idle);
  });
  await dialog(page).getByRole('button', { name: 'Stop the work only' }).press('Enter');
  await expect(dialog(page).getByRole('region', { name: 'Running work is stopped' })).toContainText('Nothing is running in it right now.');
  await expect(dialog(page).getByRole('status')).toHaveText('The work was stopped. Nothing was deleted.');
  await expect(dialog(page).getByRole('heading', { level: 2 })).toBeFocused();
  await expect(alert).toHaveCount(0);
  await expect(dialog(page).getByRole('button', { name: 'Stop the work only' })).toHaveCount(0);
  await field(page).fill('Solar map');
  await confirm(page).click();
  await expect(notice(page)).toHaveText('Deleted Solar map.');
  expect(sent).toEqual(['first', 'third'].map(digest => ({ digest, name: 'Solar map' })));
});

test('work that does not stop, and any other refusal, leave the workspace selected', async ({ authenticatedPage: page }) => {
  const answers: Answer[] = [route => json(route, 202, progress('stopping')), refusal(403, 'in_person_required')];
  const { accepted } = await setup(page, answers);
  answers.push(accepted());
  await open(page);
  await field(page).fill('Solar map');
  await confirm(page).click();
  const alert = dialog(page).getByRole('alert');
  await expect(alert).toContainText('some of its work did not stop in time, or the server was restarted. Part of the work may be stopped.');
  await field(page).fill('Solar map');
  await confirm(page).click();
  await expect(alert).toContainText('The workspace could not be deleted: Refused');
  await expect(field(page)).toHaveValue('Solar map');
  await expect(picker(page)).toContainText('Solar map');
  await confirm(page).click();
  await expect(notice(page)).toHaveText('Deleted Solar map.');
});

test('a lost answer is not sent again but asked about', async ({ authenticatedPage: page }) => {
  const answers: Answer[] = [route => route.abort(), route => json(route, 504, {})];
  const { sent, becomes } = await setup(page, answers);
  await open(page);
  await field(page).fill('Solar map');
  await confirm(page).click();
  const alert = dialog(page).getByRole('alert');
  await expect(dialog(page).getByRole('status')).toContainText('The server has not confirmed this yet.');
  await expect(alert).toContainText('The server did not confirm the deletion, and Solar map is still there.');
  await expect(alert).not.toContainText('Nothing was deleted');
  expect(sent).toHaveLength(1);
  becomes('deleting');
  await field(page).fill('Solar map');
  await confirm(page).click();
  await expect.poll(() => sent.length).toBe(2);
  await expect(dialog(page).getByRole('status')).toContainText('Stopping its work and deleting');
  becomes('done');
  await expect(notice(page)).toHaveText('Deleted Solar map.');
  expect(sent).toHaveLength(2);
});

test('a deletion that already runs is followed', async ({ authenticatedPage: page }) => {
  const { sent, becomes, state } = await setup(page);
  state.now = progress('deleting');
  await page.goto('/');
  await picker(page).click();
  await popup(page).getByRole('button', { name: 'delete Solar map…' }).click();
  await expect(dialog(page).getByRole('status')).toContainText('You already agreed to this.');
  await expect(field(page)).toHaveCount(0);
  becomes('done');
  await expect(notice(page)).toHaveText('Deleted Solar map.');
  expect(sent).toEqual([]);
});

for (const [deletion, text, left] of [
  ['deleted', 'Solar map was deleted.', ['octipus.note-draft.ws-1.new-y']],
  ['deleting', 'Solar map is being deleted.', ['octipus.note-draft.ws-1.new-y', 'octipus.note-draft.ws-solar.new-x']],
] as const) {
  test(`deleted elsewhere, still open here: ${deletion}`, async ({ authenticatedPage: page }) => {
    const { becomes, state } = await setup(page);
    await page.goto('/tasks');
    await expect(picker(page)).toContainText('Solar map');
    await keepDrafts(page);
    state.now = progress('stopping');
    await denied(page, deletion);
    await expect(notice(page)).toHaveText(text);
    await expect(picker(page)).toContainText('default');
    expect(await drafts(page)).toEqual(left);

    // The same when the page was closed meanwhile.
    await keepDrafts(page);
    becomes(deletion === 'deleted' ? 'done' : 'deleting');
    await page.evaluate(() => localStorage.setItem('octipus.activeWorkspace', 'ws-solar'));
    await page.reload();
    await expect(picker(page)).toContainText('default');
    await expect(notice(page)).toHaveText(text);
    await expect.poll(() => drafts(page)).toEqual(left);
  });
}

test('what cannot be read cannot be deleted', async ({ authenticatedPage: page }) => {
  await setup(page);
  let answer: Answer = refusal(500, 'internal');
  await page.route('**/api/me/workspaces/ws-solar/deletion', route => answer(route));
  await page.goto('/');
  await picker(page).click();
  await popup(page).getByRole('button', { name: 'delete Solar map…' }).click();
  await expect(dialog(page).getByRole('alert')).toContainText('What would be deleted could not be read: Refused.');
  await expect(confirm(page)).toHaveCount(0);
  answer = route => json(route, 200, { ...shown, stays: undefined });
  await dialog(page).getByRole('button', { name: 'Try again' }).click();
  await expect(dialog(page).getByRole('alert')).toContainText('no usable answer');
  answer = route => json(route, 200, shown);
  await dialog(page).getByRole('button', { name: 'Try again' }).click();
  await expect(field(page)).toBeVisible();
  await expect(dialog(page).getByRole('alert')).toHaveCount(0);
});

test('by keyboard alone, from the list to the name and out again', async ({ authenticatedPage: page }) => {
  await setup(page);
  await page.goto('/');
  await expect(picker(page)).toContainText('Solar map');
  await picker(page).focus();
  await page.keyboard.press('Enter');
  await popup(page).getByRole('button', { name: 'delete Solar map…' }).press('Enter');
  await expect(field(page)).toBeVisible();
  await expect(dialog(page).getByRole('heading', { level: 2 })).toBeFocused();
  await page.keyboard.press('Tab');
  await expect(dialog(page).getByRole('button', { name: 'Stop the work only' })).toBeFocused();
  await page.keyboard.press('Tab');
  await expect(field(page)).toBeFocused();
  await page.keyboard.type('Solar map');
  await page.keyboard.press('Tab');
  await expect(dialog(page).getByRole('button', { name: 'Keep it' })).toBeFocused();
  await page.keyboard.press('Tab');
  await expect(confirm(page)).toBeFocused();
  await page.keyboard.press('Escape');
  await expect(dialog(page)).toHaveCount(0);
  await expect(picker(page)).toBeFocused();
});

test('the default workspace is not offered for deletion', async ({ authenticatedPage: page }) => {
  await setup(page);
  await page.goto('/');
  await picker(page).click();
  await popup(page).getByTestId('my-workspaces').getByRole('button', { name: /Default/ }).click();
  await expect(picker(page)).toContainText('default');
  await picker(page).click();
  await expect(popup(page).getByRole('button', { name: /^transfer Default/ })).toBeVisible();
  await expect(popup(page).getByRole('button', { name: /^delete/ })).toHaveCount(0);
});

test('a page that did not start the deletion says how it ended', async ({ authenticatedPage: page }) => {
  const { becomes, state } = await setup(page);
  await page.goto('/tasks');
  await expect(picker(page)).toContainText('Solar map');
  state.now = progress('stopping');
  await denied(page, 'deleting');
  await expect(notice(page)).toHaveText('Solar map is being deleted.');
  // The server takes it back, and does not answer every request.
  let failed = 0;
  await page.route('**/api/me/workspaces', route => {
    if (route.request().method() !== 'GET' || failed === 2) return route.fallback();
    failed += 1;
    return json(route, 500, { error: 'Busy' });
  });
  state.now = shown;
  await expect(notice(page)).toContainText('Solar map was not deleted: some of its work did not stop in time');
  await picker(page).click();
  await expect(popup(page).getByTestId('my-workspaces')).toContainText('Solar map', { timeout: 10_000 });
  expect(failed).toBe(2);

  // Agreed to on another device while this page was closed.
  becomes('deleting');
  await page.reload();
  await expect(picker(page)).toContainText('default');
  await keepDrafts(page);
  becomes('done');
  await expect(notice(page)).toHaveText('Deleted Solar map.');
  expect(await drafts(page)).toEqual(['octipus.note-draft.ws-1.new-y']);
});

test('a page that broke stops asking', async ({ authenticatedPage: page }) => {
  const { state } = await setup(page);
  await page.goto('/tasks');
  await expect(picker(page)).toContainText('Solar map');
  state.now = progress('stopping');
  await denied(page, 'deleting');
  await expect(notice(page)).toHaveText('Solar map is being deleted.');
  let asked = 0;
  await page.route('**/api/me/workspaces', route => {
    asked += 1;
    return json(route, 500, { error: 'Busy' });
  });
  state.now = shown;
  await expect.poll(() => asked).toBe(1);
  // The part of the app for another page is not there any more.
  await page.route('**/*.js', route => route.abort());
  await page.evaluate(() => { history.pushState(null, '', '/skills'); dispatchEvent(new PopStateEvent('popstate', { state: null })); });
  await expect(page.getByRole('alert')).toContainText('This page could not be loaded');
  const before = asked;
  await page.waitForTimeout(5000);
  expect(asked).toBe(before);
});

test('the name is sent as it was typed, also after a rename elsewhere', async ({ authenticatedPage: page }) => {
  const answers: Answer[] = [];
  const { sent, accepted, state } = await setup(page, answers);
  answers.push(route => {
    state.now = { ...shown, name: 'Solar roof', digest: 'second' };
    return refusal(400, 'name_mismatch')(route);
  }, accepted());
  await open(page);
  await field(page).fill(' Solar map');
  await confirm(page).click();
  const renamed = page.getByRole('dialog', { name: 'Delete Solar roof?' });
  await expect(renamed.getByRole('alert')).toContainText('the workspace has another name now');
  await expect(renamed.getByRole('textbox')).toHaveValue('');
  await renamed.getByRole('textbox').fill('Solar roof');
  await renamed.getByRole('button', { name: 'Delete workspace' }).click();
  await expect(notice(page)).toHaveText('Deleted Solar roof.');
  expect(sent).toEqual([{ digest: 'first', name: ' Solar map' }, { digest: 'second', name: 'Solar roof' }]);
});

test('an answer nobody can read ends the asking, and says so', async ({ authenticatedPage: page }) => {
  const { state } = await setup(page, [route => { state.now = { state: 'moon' }; return json(route, 202, progress('stopping')); }]);
  let asked = 0;
  page.on('request', request => { if (request.url().endsWith('/ws-solar/deletion')) asked += 1; });
  await open(page);
  await field(page).fill('Solar map');
  await confirm(page).click();
  await expect(dialog(page).getByRole('alert')).toContainText('The server’s answer about the deletion of Solar map could not be read. Reload the page');
  await expect(dialog(page).getByRole('alert')).not.toContainText('was not deleted');
  const before = asked;
  await page.waitForTimeout(2500);
  expect(asked).toBe(before);
  // Nothing is shown to keep; and it is asked about again once it is named elsewhere.
  await expect(dialog(page).getByRole('button', { name: 'Keep it' })).toHaveCount(0);
  await dialog(page).getByRole('button', { name: 'Close' }).click();
  state.now = progress('done');
  state.gone = true;
  await denied(page, 'deleting');
  await expect(notice(page)).toHaveText('Deleted Solar map.');
});

test('closed before the server confirmed it, the page claims no more than it knows', async ({ authenticatedPage: page }) => {
  let answer = () => {};
  const { becomes } = await setup(page, [async route => {
    await new Promise<void>(resolve => { answer = resolve; });
    becomes('stopping');
    return json(route, 202, progress('stopping'));
  }]);
  await open(page);
  await field(page).fill('Solar map');
  await confirm(page).click();
  await dialog(page).getByRole('button', { name: 'Close' }).click();
  await expect(notice(page)).toHaveText('The server has not confirmed yet that Solar map is being deleted.');
  answer();
  await expect(notice(page)).toHaveText('Solar map is being deleted.');
  becomes('done');
  await expect(notice(page)).toHaveText('Deleted Solar map.');
});

test('a deletion that keeps failing is told as that', async ({ authenticatedPage: page }) => {
  const { state } = await setup(page);
  state.now = progress('deleting', [], true);
  await page.goto('/');
  await picker(page).click();
  await popup(page).getByRole('button', { name: 'delete Solar map…' }).click();
  await expect(dialog(page).getByRole('status')).toContainText('This keeps failing. The server tries again by itself, and its log says why.');
  await dialog(page).getByRole('button', { name: 'Close' }).click();
  state.gone = true;
  state.deletions = [state.now];
  await page.reload();
  await picker(page).click();
  const pending = popup(page).getByRole('list', { name: 'Deleted workspaces' });
  await expect(pending).toContainText('Solar map is being deleted. This keeps failing.');
});

test('closing while the work is being stopped ends nothing else', async ({ authenticatedPage: page }) => {
  const { state, becomes } = await setup(page);
  let answer = () => {};
  await page.route('**/api/me/workspaces/ws-solar/deletion/stop', async route => {
    await new Promise<void>(resolve => { answer = resolve; });
    return json(route, 200, state.now);
  });
  const reopen = async () => {
    await picker(page).click();
    await popup(page).getByRole('button', { name: 'delete Solar map…' }).click();
    await expect(field(page)).toBeVisible();
  };
  await open(page);
  const stop = dialog(page).getByRole('button', { name: /Stop/ });
  await stop.press('Enter');
  await expect(stop).toHaveText('Stopping…');
  await expect(stop).toBeFocused();
  await page.keyboard.press('Escape');
  await expect(dialog(page)).toHaveCount(0);
  await reopen();
  await field(page).fill('Solar');
  const answered = page.waitForResponse('**/deletion/stop');
  answer();
  await answered;
  await page.waitForTimeout(300);
  await expect(field(page)).toHaveValue('Solar');

  // Agreed to on another device meanwhile: the page says how it ends, and the dialog opened since stays.
  await stop.press('Enter');
  await expect(stop).toHaveText('Stopping…');
  await page.keyboard.press('Escape');
  await reopen();
  becomes('stopping');
  answer();
  await page.waitForTimeout(300);
  await expect(dialog(page)).toBeVisible();
  await page.keyboard.press('Escape');
  becomes('done');
  await expect(notice(page)).toHaveText('Deleted Solar map.');
});

test('it is asked for less and less often', async ({ authenticatedPage: page }) => {
  const { state } = await setup(page);
  state.now = progress('deleting');
  let asked = 0;
  page.on('request', request => { if (request.url().endsWith('/ws-solar/deletion')) asked += 1; });
  await page.clock.install();
  await page.goto('/');
  await picker(page).click();
  await popup(page).getByRole('button', { name: 'delete Solar map…' }).click();
  await expect(dialog(page).getByRole('status')).toContainText('You already agreed to this.');
  /** So much time on the page, with a moment for each answer to arrive. */
  const pass = async (seconds: number) => {
    const before = asked;
    for (let i = 0; i < seconds; i += 1) {
      await page.clock.runFor(1000);
      await page.waitForTimeout(10);
    }
    return asked - before;
  };
  const first = await pass(20);
  expect(first).toBeGreaterThanOrEqual(5);
  expect(first).toBeLessThanOrEqual(12);
  await pass(160);
  const later = await pass(90);
  expect(later).toBeGreaterThanOrEqual(2);
  expect(later).toBeLessThanOrEqual(4);
});

/** Sign out and let `user` sign in, without a reload. */
async function signInAs(page: Page, user: { id: string; username: string }, token?: string) {
  await page.route('**/api/auth/login', route => json(route, 200, { token, user: { ...user, isAdmin: true } }));
  await page.getByRole('button', { name: /^(e2etest|bob)$/ }).click();
  await page.getByRole('button', { name: 'sign out' }).click();
  await expect(page).toHaveURL(/\/login/);
  await page.getByPlaceholder('alice').fill(user.username);
  await page.getByPlaceholder('••••••••').first().fill('TestP@ssw0rd!');
  await page.locator('form').getByRole('button', { name: /sign in/i }).click();
  await expect(page.getByRole('button', { name: user.username, exact: true })).toBeVisible();
}

for (const token of ['with a bearer token', 'signed in by cookie alone']) test(`the next account hears nothing of the last one’s deletion, ${token}`, async ({ authenticatedPage: page }) => {
  if (token !== 'with a bearer token') await page.addInitScript(() => localStorage.removeItem('auth_token'));
  const answers: Answer[] = [];
  const { accepted, becomes, state } = await setup(page, answers);
  answers.push(accepted('stopping'));
  let who = 'alice';
  await page.route('**/api/auth/logout', route => { who = ''; return json(route, 200, {}); });
  await page.route('**/api/me/workspaces/ws-solar/deletion', route => who === 'alice' ? route.fallback()
    : json(route, who === 'bob' ? 404 : 401, { error: who === 'bob' ? 'Workspace not found' : 'Authentication required', code: 'workspace_not_found' }));
  await open(page);
  if (token !== 'with a bearer token') expect(await page.evaluate(() => localStorage.getItem('auth_token'))).toBeNull();
  await field(page).fill('Solar map');
  await confirm(page).click();
  await expect(dialog(page).getByRole('status')).toContainText('goes on when you close this');
  await dialog(page).getByRole('button', { name: 'Close' }).click();
  await expect(notice(page)).toHaveText('Solar map is being deleted.');
  state.deletions = [];
  const own = token === 'with a bearer token' ? 'token-b' : undefined;
  page.on('request', request => { if (request.url().endsWith('/auth/login')) who = request.postDataJSON().username === 'bob' ? 'bob' : 'alice'; });
  await signInAs(page, { id: 'bob-id', username: 'bob' }, own);
  await expect(notice(page)).toHaveCount(0);
  await page.waitForTimeout(2500);
  await expect(notice(page)).toHaveCount(0);
  // The first one comes back without a reload and is told.
  becomes('stopping');
  await signInAs(page, { id: 'e2e-user-id', username: 'e2etest' }, own);
  becomes('done');
  await expect(notice(page)).toHaveText('Deleted Solar map.');
});
