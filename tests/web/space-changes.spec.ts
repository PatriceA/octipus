import AxeBuilder from '@axe-core/playwright';
import type { Page } from '@playwright/test';
import { json, stubAllDefaults } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';

/**
 * `/spaces/:id/changes` (docs/PROJECT-CONNECTIONS.md), every /api call stubbed
 * as the server answers: what agents proposed, and the decision of a person.
 */

const SPACE_ID = '0b9d3c55-5f2c-4c37-9a3e-6d1f00000002';
const DIGEST = 'd'.repeat(64);
const SHOTS = process.env.SPACE_CHANGES_SHOTS;

const call = (over: Record<string, unknown> = {}) => ({
  tool: 'update_entry', title: 'Changes one plant', state: 'pending', result: null as string | null,
  arguments: '{\n  "id": "basil",\n  "last_watered": "2026-12-28"\n}',
  check: { tool: 'get_entry', arguments: '{\n  "id": "basil"\n}', before: '{"id":"basil","last_watered":"2026-12-20"}' } as unknown,
  ...over,
});
const change = (over: Record<string, unknown> = {}) => ({
  id: 'x1', number: 7, connection: { id: 'c1', name: 'Plants' }, state: 'waiting', stateReason: null as string | null, callsDone: 0, callsTotal: 1,
  requester: { id: 'u2', name: 'cora' }, createdAt: '2026-12-28T10:00:00.000Z', expiresAt: '2027-01-04T10:00:00.000Z',
  decidedBy: null as unknown, decidedAt: null as string | null, finishedAt: null, resolvedAt: null as string | null,
  reason: 'The basil was watered today.', digest: DIGEST, protectionLevel: 1, replaces: null as number | null, comment: null as string | null,
  happened: null as boolean | null, resolvedBy: null as unknown, resolutionNote: null as string | null, connectionState: 'active',
  obstacle: null as string | null, madeBefore: [] as number[], own: false, canDecide: true, canWithdraw: false, canResolve: false,
  calls: [call()], ...over,
});
type Change = ReturnType<typeof change>;

async function open(page: Page, query: string, one: Change, more: Change[] = []) {
  const state = { one, calls: [] as Array<{ path: string; body: unknown }>, answer: null as null | { status: number; error: string }, down: false };
  await stubAllDefaults(page);
  await page.route(`**/api/spaces/${SPACE_ID}`, route => json(route, 200, { id: SPACE_ID, name: 'Launch', role: 'editor', memberCount: 3, archivedAt: null }));
  await page.route(`**/api/spaces/${SPACE_ID}/changes**`, async route => {
    const req = route.request();
    const url = new URL(req.url());
    const path = url.pathname.split('/changes')[1];
    if (state.down) return json(route, 503, { error: 'Not now' });
    if (req.method() === 'POST') {
      const body = req.postDataJSON();
      state.calls.push({ path, body });
      if (state.answer) return json(route, state.answer.status, { error: state.answer.error, code: 'already_decided' });
      const by = { id: 'e2e-user-id', name: 'olga' };
      if (path.endsWith('/resolve')) Object.assign(state.one, { canResolve: false, resolvedAt: '2026-12-28T12:00:00.000Z', resolvedBy: by, happened: body.happened, resolutionNote: body.note });
      else if (path.endsWith('/withdraw')) Object.assign(state.one, { state: 'withdrawn', canWithdraw: false });
      else Object.assign(state.one, { canDecide: false, decidedBy: by, decidedAt: '2026-12-28T11:00:00.000Z', comment: body.comment ?? null,
        state: body.decision === 'approve' ? 'running' : body.decision === 'return' ? 'returned' : 'rejected' });
      return json(route, 200, state.one);
    }
    if (path) return json(route, 200, state.one);
    const all = [state.one, ...more];
    const ended = (c: Change) => !['waiting', 'approved', 'running'].includes(c.state) && !(c.state === 'unclear' && !c.resolvedAt);
    const log = url.searchParams.get('view') === 'log';
    return json(route, 200, { changes: all.filter(c => ended(c) === log), more: false, canDecide: true });
  });
  await page.goto(`/spaces/${SPACE_ID}/changes${query}`);
  await expect(page.getByRole('heading', { name: 'Changes', exact: true })).toBeVisible();
  return state;
}

test('an editor opens a waiting change, reads all of it and approves it with the keyboard', async ({ authenticatedPage: page }) => {
  const state = await open(page, '', change(), [change({ id: 'x2', number: 6, state: 'done' })]);
  const list = page.getByRole('list', { name: 'Open changes' });
  await expect(list.getByRole('listitem')).toHaveCount(1);
  await expect(list).toContainText('waits for approval');
  await expect(list).toContainText('cora’s agent, ');
  await list.getByRole('link', { name: '#7 in Plants' }).focus();
  await page.keyboard.press('Enter');
  const one = page.getByRole('region', { name: 'Change', exact: true });
  await expect(one.getByRole('heading', { name: '#7 in Plants: waits for approval' })).toBeFocused();
  await expect(one.getByLabel('Arguments of call 1')).toHaveText('{\n  "id": "basil",\n  "last_watered": "2026-12-28"\n}');
  await expect(one.getByLabel('Entry before call 1')).toContainText('2026-12-20');
  await expect(one.getByLabel('Arguments of the check of call 1')).toHaveText('{\n  "id": "basil"\n}');
  await expect(one).toContainText('cora’s agent proposed this, ');
  await expect(one).toContainText('Reason, written by the agent.');
  // What is sent comes before the agent's words, the buttons after both.
  const order = await one.evaluate(el => {
    const at = (s: string) => [...el.querySelectorAll('*')].indexOf(el.querySelector(s)!);
    return [at('[aria-label="Arguments of call 1"]'), at('[aria-label="Reason"]'), at('[aria-label="Decide"]')];
  });
  expect([...order].sort((a, b) => a - b)).toEqual(order);
  await one.getByRole('button', { name: 'Approve and run' }).focus();
  await page.keyboard.press('Enter');
  await expect(one.getByRole('heading', { name: '#7 in Plants: running' })).toBeFocused();
  expect(state.calls).toEqual([{ path: '/x1/decision', body: { decision: 'approve', digest: DIGEST } }]);
  await expect(one.getByRole('button', { name: 'Approve and run' })).toHaveCount(0);
  Object.assign(state.one, { state: 'done', calls: [call({ state: 'done', result: 'Saved' })] });
  await expect(one.getByRole('heading', { name: /: done$/ })).toBeVisible({ timeout: 10_000 });
  await expect(one.getByLabel('Answer to call 1')).toHaveText('Saved');
  await one.getByRole('link', { name: 'All changes' }).click();
  await expect(page.getByText('Nothing waits here.')).toBeVisible();
  await page.getByRole('link', { name: 'Log' }).click();
  await expect(page.getByRole('list', { name: 'Ended changes' }).getByRole('listitem')).toHaveCount(2);
});

test('hidden characters and foreign letters cannot disguise what is sent', async ({ authenticatedPage: page }) => {
  await open(page, '?change=x1', change({
    reason: 'All fine\u200b',
    calls: [call({ arguments: '{\n  "text": "pay \u202eevil\u202c <b>now</b> [x](https://e.example)",\n  "name": "b\u0430sil"\n}', check: null })],
  }));
  const args = page.getByLabel('Arguments of call 1');
  await expect(args).toHaveText('{\n  "text": "pay \\u{202e}evil\\u{202c} <b>now</b> [x](https://e.example)",\n  "name": "b\u0430sil"\n}');
  await expect(args.locator('a, b')).toHaveCount(0);
  await expect(page.getByLabel('Reason')).toHaveText('All fine\\u{200b}');
  await expect(page.getByText('This text has hidden or unusual characters.')).toHaveCount(2);
  await expect(page.getByText('mixes letters of different alphabets')).toHaveCount(1);
  await expect(page.getByText('Nothing checks whether somebody else has changed this entry')).toBeVisible();
});

test('a gap cannot be imitated, and blank braille is not an empty place', async ({ authenticatedPage: page }) => {
  await open(page, '?change=x1', change({ calls: [call({ arguments: '{\n  "text": "a⟨40 spaces⟩b\u2800\u2800c"\n}' })] }));
  await expect(page.getByLabel('Arguments of call 1')).toHaveText('{\n  "text": "a\\u{27e8}40 spaces⟩b\\u{2800}\\u{2800}c"\n}');
  await expect(page.getByText('This text has hidden or unusual characters.')).toHaveCount(1);
  await expect(page.getByText('This text has long gaps.')).toHaveCount(0);
});

test('names of tools and why a change ended hide nothing either', async ({ authenticatedPage: page }) => {
  await open(page, '?change=x1', change({
    requester: { id: 'cora-id', name: 'co\u200bra' }, connection: { id: 'c1', name: 'Pla\u200bnts' },
    state: 'stopped', canDecide: false, stateReason: 'The tool "a\u202eb" was changed',
    calls: [call({ tool: 'up\u200bdate', check: { tool: 'g\u200bet', arguments: '{}', before: 'x' } })],
  }));
  await expect(page.getByRole('heading', { name: '#7 in Pla\\u{200b}nts: ' })).toBeVisible();
  await expect(page.getByText('co\\u{200b}ra’s agent').first()).toBeVisible();
  await expect(page.getByRole('heading', { name: '1. up\\u{200b}date' })).toBeVisible();
  await expect(page.getByText('read with g\\u{200b}et')).toBeVisible();
  await expect(page.getByText('The tool "a\\u{202e}b" was changed')).toBeVisible();
});

for (const [name, width, height] of [['desktop', 1280, 900], ['phone', 360, 780]] as const) {
  test(`a long value cannot push the rest out of sight on a ${name}`, async ({ authenticatedPage: page }) => {
    await page.setViewportSize({ width, height });
    const body = `Hello${' '.repeat(5_000)}${'all is well '.repeat(2_000)}`;
    await open(page, '?change=x1', change({
      calls: [call({ arguments: JSON.stringify({ body, deep: { list: ['a'] }, zz_recipient: 'mallory' }, null, 2),
        check: { tool: 'get', arguments: '{}', before: `Now${' '.repeat(50)}\n${'as it was\n'.repeat(100)}LAST OF THE ENTRY` } })],
      reason: `Harmless${'\n'.repeat(300)}${'really harmless\n'.repeat(100)}LAST LINE`,
    }));
    await expect(page.getByRole('button', { name: 'Approve and run' })).toBeEnabled();
    for (const [label, last, gap] of [['Arguments of call 1', '"zz_recipient": "mallory"', '⟨5000 spaces⟩'], ['Reason', 'LAST LINE', '⟨299 blank lines⟩'],
      ['Entry before call 1', 'LAST OF THE ENTRY', '⟨50 spaces⟩']]) {
      const text = page.getByLabel(label, { exact: true });
      await expect(text).toContainText(last);
      await expect(text).toContainText(gap);
      // All of it takes its place on the page, the end too.
      const box = await text.evaluate((el, last) => {
        const node = el.firstChild as Text;
        const at = node.data.lastIndexOf(last);
        const range = document.createRange();
        range.setStart(node, at);
        range.setEnd(node, at + last.length);
        const [end, own] = [range.getBoundingClientRect(), el.getBoundingClientRect()];
        return { inner: el.scrollHeight - el.clientHeight, inside: end.height > 0 && end.bottom <= own.bottom && end.right <= own.right + 1, tall: own.height };
      }, last);
      expect(box.inner, label).toBeLessThanOrEqual(1);
      expect(box.inside, label).toBe(true);
      expect(box.tall, label).toBeGreaterThan(1_000);
    }
    await expect(page.getByLabel('Arguments of call 1')).toContainText('{\n  "body"');
    await expect(page.getByText('This text has long gaps.')).toHaveCount(3);
  });
}

test('a change is returned only with a comment, and one that somebody else decided shows who', async ({ authenticatedPage: page }) => {
  const state = await open(page, '?change=x1', change({ own: true, madeBefore: [3] }));
  await expect(page.getByText('Your own agent proposed this.')).toBeVisible();
  await expect(page.getByText('The same call was sent before, in #3.')).toBeVisible();
  await page.getByRole('button', { name: 'Return with comment' }).click();
  await expect(page.getByRole('alert')).toContainText('Say what should be different');
  await expect(page.getByLabel('Comment for cora')).toBeFocused();
  expect(state.calls).toEqual([]);
  await page.getByLabel('Comment for cora').fill('Use the date of tomorrow');
  state.answer = { status: 409, error: 'This change is no longer waiting: it is approved by ada.' };
  await page.getByRole('button', { name: 'Return with comment' }).click();
  await expect(page.getByRole('alert')).toContainText('approved by ada');
  await expect(page.getByLabel('Comment for cora')).toHaveValue('Use the date of tomorrow');
  state.answer = null;
  await page.getByRole('button', { name: 'Return with comment' }).click();
  await expect(page.getByRole('heading', { name: /: returned with a comment$/ })).toBeVisible({ timeout: 10_000 });
  await expect(page.getByLabel('Comment', { exact: true })).toHaveText('Use the date of tomorrow');
});

test('an unclear change is cleared up, never sent again', async ({ authenticatedPage: page }) => {
  const state = await open(page, '', change({ state: 'unclear', canDecide: false, canResolve: true, stateReason: '"Plants" did not answer in time.', calls: [call({ state: 'unclear' })] }));
  await expect(page.getByText('Nobody knows whether #7 was done.')).toBeVisible();
  await page.getByRole('link', { name: 'Clear up #7' }).click();
  await expect(page.getByText('did not answer in time')).toBeVisible();
  await expect(page.getByRole('button', { name: /Approve/ })).toHaveCount(0);
  await page.getByLabel('What you found (optional)').fill('It is there');
  await page.getByRole('button', { name: 'It was done' }).click();
  await expect(page.getByText('olga looked: it was done. It is there')).toBeVisible();
  expect(state.calls).toEqual([{ path: '/x1/resolve', body: { happened: true, note: 'It is there' } }]);
});

test('who may not decide sees the change without buttons, and one that can no longer run says why', async ({ authenticatedPage: page }) => {
  const state = await open(page, '?change=x1', change({ canDecide: false, canWithdraw: true, obstacle: 'The connection "Plants" was removed.' }));
  await expect(page.getByText('This can no longer run. The connection "Plants" was removed.')).toBeVisible();
  await expect(page.getByText('An owner or editor of this space decides about it.')).toBeVisible();
  await expect(page.getByRole('region', { name: 'Decide' })).toHaveCount(0);
  await page.getByRole('button', { name: 'Withdraw' }).click();
  await expect(page.getByRole('heading', { name: /: withdrawn$/ })).toBeVisible({ timeout: 10_000 });
  expect(state.calls.map(c => c.path)).toEqual(['/x1/withdraw']);
});

test('a change that was made in part says how far it got', async ({ authenticatedPage: page }) => {
  const part = { callsDone: 1, callsTotal: 2, canDecide: false, calls: [call({ state: 'done', result: 'Saved' }), call()] };
  const state = await open(page, '?view=log', change({ ...part, state: 'stopped' }), [
    change({ ...part, id: 'x2', number: 6, state: 'failed' }), change({ id: 'x3', number: 5, state: 'stopped' }),
  ]);
  const log = page.getByRole('list', { name: 'Ended changes' }).getByRole('listitem');
  await expect(log.nth(0)).toContainText('stopped after 1 of 2 calls');
  await expect(log.nth(1)).toContainText('failed after 1 of 2 calls');
  await expect(log.nth(2)).toContainText('stopped, not done');
  Object.assign(state.one, { state: 'approved', canWithdraw: true });
  await page.goto(`/spaces/${SPACE_ID}/changes?change=x1`);
  await expect(page.getByRole('heading', { name: '#7 in Plants: approved, goes on after 1 of 2 calls' })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Stop the other calls' })).toBeVisible();
});

test('a list that fails to load is an error, not an empty list', async ({ authenticatedPage: page }) => {
  const state = await open(page, '?view=log', change());
  await expect(page.getByText('Nothing has ended yet.')).toBeVisible();
  state.down = true;
  await page.getByRole('link', { name: 'Open' }).click();
  await expect(page.getByRole('alert')).toContainText('Not now');
  await expect(page.getByText('Nothing waits here')).toHaveCount(0);
  state.down = false;
  await page.getByRole('button', { name: 'Try again' }).click();
  await expect(page.getByRole('list', { name: 'Open changes' })).toBeVisible();
});

for (const [role, offered] of [['owner', 1], ['editor', 1], ['commenter', 0]] as const) {
  test(`the launcher offers the changes to approve ${offered ? 'to' : 'not to'} an ${role}`.replace('an c', 'a c'), async ({ authenticatedPage: page }) => {
    const space = { id: SPACE_ID, name: 'Launch', slug: 'launch', role, memberCount: 3, archivedAt: null, createdBy: 'u9', createdAt: '2026-12-28T10:00:00.000Z', funding: 'own' };
    await page.addInitScript(id => localStorage.setItem('octipus.activeWorkspace', id), SPACE_ID);
    await open(page, '', change());
    await page.route('**/api/spaces', route => json(route, 200, { spaces: [space] }));
    await page.route(`**/api/spaces/${SPACE_ID}`, route => json(route, 200, space));
    await page.reload();
    await expect(page.getByRole('list', { name: 'Open changes' })).toBeVisible();
    await page.keyboard.press('Control+k');
    const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
    await launcher.getByRole('searchbox', { name: 'Search destinations' }).fill('rooms');
    await expect(launcher.getByText('Rooms', { exact: true }).first()).toBeVisible();
    await launcher.getByRole('searchbox', { name: 'Search destinations' }).fill('changes to approve');
    await expect(launcher.getByText('Changes to approve')).toHaveCount(offered);
  });
}

test('a list that is read while the page finds its workspace is read again', async ({ authenticatedPage: page }) => {
  await page.addInitScript(id => localStorage.setItem('octipus.activeWorkspace', id), SPACE_ID);
  await open(page, '', change());
  const space = { id: SPACE_ID, name: 'Launch', slug: 'launch', role: 'editor', memberCount: 3, archivedAt: null, createdBy: 'u9', createdAt: '2026-12-28T10:00:00.000Z', funding: 'own' };
  await page.route('**/api/spaces', async route => {
    await new Promise(done => setTimeout(done, 700));
    await json(route, 200, { spaces: [space] });
  });
  let reads = 0;
  await page.route(`**/api/spaces/${SPACE_ID}/changes**`, async route => {
    if (++reads === 1) await new Promise(done => setTimeout(done, 1_500));
    await route.fallback();
  });
  await page.reload();
  await expect.poll(() => reads).toBeGreaterThan(1);
  await expect(page.getByRole('alert')).toHaveCount(0);
  await expect(page.getByRole('list', { name: 'Open changes' })).toBeVisible();
});

test('a notification leads to the change', async ({ authenticatedPage: page }) => {
  await open(page, '', change());
  await page.route('**/api/notifications**', route => json(route, 200, { unread: 1, total: 1, notifications: [{
    id: 'n1', type: 'space_change_waiting', title: 'Change #7 waits for approval', body: 'cora\'s agent proposes a change in "Plants".', read: false,
    createdAt: new Date().toISOString(), metadata: { spaceId: SPACE_ID, connectionChangeId: 'x1', number: 7 },
  }] }));
  await page.goto('/notifications');
  await expect(page.getByRole('link', { name: /open change/ })).toHaveAttribute('href', new RegExp(`/spaces/${SPACE_ID}/changes\\?change=x1`));
});

test('every notification about a change says what it is about', async ({ authenticatedPage: page }) => {
  await open(page, '', change());
  const labels = {
    waiting: 'to approve', done: 'change done', failed: 'change failed', unclear: 'change unclear · to clear up', cleared_up: 'change cleared up',
    stopped: 'change stopped', rejected: 'change rejected', returned: 'change returned', expired: 'change expired',
  };
  await page.route('**/api/notifications**', route => json(route, 200, { unread: 9, total: 9, notifications: Object.keys(labels).map((kind, i) => ({
    id: `n${i}`, type: `space_change_${kind}`, title: `Title ${i}`, body: 'In "Plants".', read: false, createdAt: new Date().toISOString(), metadata: {},
  })) }));
  await page.goto('/notifications');
  for (const label of Object.values(labels)) await expect(page.getByText(label, { exact: true })).toBeVisible();
});

for (const colorScheme of ['light', 'dark'] as const) {
  test(`it fits a small phone and is accessible in ${colorScheme}`, async ({ authenticatedPage: page }) => {
    await page.emulateMedia({ colorScheme });
    await page.addInitScript(mode => localStorage.setItem('octipus-theme', mode), colorScheme);
    const long = 'x'.repeat(300);
    await open(page, '', change({
      connection: { id: 'c1', name: 'A-connection-with-a-very-long-name-without-any-space-in-it' }, obstacle: `It ${long}`, own: true, canWithdraw: true,
      calls: [call({ arguments: `{\n  "${long}": "${long}\u202e"\n}`, tool: `t${long}`, title: long }), call({ check: null })], reason: long,
    }), [change({ id: 'x2', number: 6, state: 'unclear' })]);
    const check = async () => {
      expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
      const main = page.locator('.space-studio');
      const wide = await main.evaluate(el => [...el.querySelectorAll('*')].filter(e => e.getBoundingClientRect().right > innerWidth + 1).map(e => e.outerHTML.slice(0, 120)));
      expect(wide).toEqual([]);
      const { violations } = await new AxeBuilder({ page }).include('.space-studio').analyze();
      expect(violations.map(v => [v.id, v.nodes.map(n => n.html)])).toEqual([]);
    };
    await page.setViewportSize({ width: 320, height: 640 });
    await expect(page.getByRole('list', { name: 'Open changes' })).toBeVisible();
    await check();
    await page.getByRole('link', { name: /^#7 in/ }).click();
    await expect(page.getByRole('region', { name: 'Decide' })).toBeVisible();
    await check();
  });
}

test('pictures of the pages', async ({ authenticatedPage: page }) => {
  test.skip(!SHOTS, 'only on request');
  await open(page, '', change(), [
    change({ id: 'x2', number: 5, state: 'unclear', requester: { id: 'u3', name: 'ed' } }),
    change({ id: 'x3', number: 8, state: 'approved', requester: { id: 'u3', name: 'ed' } }),
  ]);
  for (const [name, width, height] of [['desktop', 1280, 900], ['phone', 360, 780]] as const) {
    await page.setViewportSize({ width, height });
    await page.goto(`/spaces/${SPACE_ID}/changes`);
    await expect(page.getByRole('list', { name: 'Open changes' })).toBeVisible();
    await page.screenshot({ path: `${SHOTS}/changes-${name}-list.png` });
    await page.goto(`/spaces/${SPACE_ID}/changes?change=x1`);
    await expect(page.getByRole('region', { name: 'Decide' })).toBeVisible();
    await page.screenshot({ path: `${SHOTS}/changes-${name}-one.png` });
    await page.getByRole('button', { name: 'Approve and run' }).scrollIntoViewIfNeeded();
    await page.screenshot({ path: `${SHOTS}/changes-${name}-decide.png` });
  }
});
