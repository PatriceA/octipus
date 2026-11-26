/**
 * Tasks scenario: the whole `tasks` and `recurring-tasks` route groups (plan
 * item 2-g4). The e2e suite calls none of the 21 task operations and only
 * five of the six recurring-task ones. Covers anonymous refusals (the API
 * guard, before any route schema), every route schema (list query patterns
 * and literals, create/update/list/link bodies, recurring-task bodies), the
 * personal flows (create, update, complete, star, My Day, checkout and
 * release, comments, note links, lists: create, rename, move, delete,
 * role-agent toggle off, quick-add parse), the reads the Rust front serves
 * (list default and per status with paging and filters, one task, comments,
 * lists, my work), the workspace rule (a user-level task is read in the
 * default workspace, another personal workspace's is not), the admin's by-id
 * reach (a non-admin's user-level task), the space scope through the seeded
 * `conf-team` space, per-user isolation through the seeded non-admin
 * `conformance_bob`, and recurring tasks (create with each cron form, a
 * notify target, update, pause, executions with paging, delete, a hook that
 * is not a schedule).
 *
 * Runs after notes-native; last, so its writes change no earlier recording.
 * No task is assigned to a role and no role agent is turned on: either would
 * start the heartbeat.
 */
import type { APIClient } from '../../scripts/e2e/client.ts';
import { fixtures } from '../../scripts/e2e/fixtures.ts';
import type { TestRunner } from '../../scripts/e2e/runner.ts';
import { seedSql } from './db.ts';
import { BOB, BOB_TOKEN, SPACE } from './notifications-scenario.ts';

type Body = Record<string, unknown>;

const USER_LEVEL = '3a3a3a3a-3a3a-4a3a-8a3a-3a3a3a3a3a3a';
const OTHER_WS = '3b3b3b3b-3b3b-4b3b-8b3b-3b3b3b3b3b3b';
const OTHER_WS_TASK = '3c3c3c3c-3c3c-4c3c-8c3c-3c3c3c3c3c3c';
const BOB_TASK = '3d3d3d3d-3d3d-4d3d-8d3d-3d3d3d3d3d3d';
const SPACE_TASK = '3e3e3e3e-3e3e-4e3e-8e3e-3e3e3e3e3e3e';
const MISSING = '3f3f3f3f-3f3f-4f3f-8f3f-3f3f3f3f3f3f';
const LINK_NOTE = '4a4a4a4a-4a4a-4a4a-8a4a-4a4a4a4a4a4a';
const BOB_NOTE = '4b4b4b4b-4b4b-4b4b-8b4b-4b4b4b4b4b4b';
const WORK_TASK = '4c4c4c4c-4c4c-4c4c-8c4c-4c4c4c4c4c4c';
const WORK_SPACE_TASK = '4d4d4d4d-4d4d-4d4d-8d4d-4d4d4d4d4d4d';
const MESSAGE_HOOK = '4e4e4e4e-4e4e-4e4e-8e4e-4e4e4e4e4e4e';
const BOB_HOOK = '4f4f4f4f-4f4f-4f4f-8f4f-4f4f4f4f4f4f';

const DAY_MS = 86_400_000;

/**
 * A fixture due date `days` UTC days after the run's day, at `hour` UTC. Ranking reports whole calendar days
 * (`due in 6 days`, src/core/tasks/rank.ts) against the backend clock, so a fixed date would change the recording
 * every day; dueAt itself is masked, the countdown is not.
 */
export function dueIn(days: number, hour: number, nowMs = Date.now()): string {
  return new Date(Math.floor(nowMs / DAY_MS) * DAY_MS + days * DAY_MS + hour * 3_600_000).toISOString();
}

/**
 * How long to wait so the scenario does not straddle UTC midnight (the conformance backends run with TZ=UTC and
 * the scenario reports tz=UTC): within `marginMs` of midnight it waits until just past it, else 0.
 * Ceiling: a scenario running longer than `marginMs` can still cross midnight.
 */
export function midnightWait(nowMs = Date.now(), marginMs = 5 * 60_000): number {
  const left = DAY_MS - (nowMs % DAY_MS);
  return left < marginMs ? left + 1000 : 0;
}

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

export async function testTasksNative(runner: TestRunner, _client: APIClient): Promise<void> {
  const base = process.env.API_URL ?? '';
  /** A request with extra headers (`client.request` takes none). */
  const send = async (method: string, path: string, body?: unknown, headers: Record<string, string> = {}, token: string | null = fixtures.authToken) => {
    const res = await fetch(`${base}${path}`, {
      method,
      headers: {
        Connection: 'close',
        ...(body !== undefined ? { 'Content-Type': 'application/json' } : {}),
        ...(token ? { Authorization: `Bearer ${token}` } : {}),
        ...headers,
      },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    const text = await res.text();
    let data: Body = {};
    try { data = JSON.parse(text) as Body; } catch { data = { text }; }
    return { status: res.status, data };
  };
  const step = (name: string, method: string, path: string, body?: unknown, ok?: (status: number, data: Body) => boolean, headers?: Record<string, string>, token?: string | null) =>
    runner.test(name, async () => {
      const { status, data } = await send(method, path, body, headers, token);
      if (ok) check(ok(status, data), `${method} ${path}: ${status} ${JSON.stringify(data)}`);
    });
  /** A step whose answer the scenario reads on. */
  const take = async (name: string, method: string, path: string, body: unknown, want: number, headers?: Record<string, string>): Promise<Body> => {
    let out: Body = {};
    await runner.test(name, async () => {
      const { status, data } = await send(method, path, body, headers);
      check(status === want, `${method} ${path}: ${status} ${JSON.stringify(data)}`);
      out = data;
    });
    return out;
  };
  const space = { 'X-Octipus-Workspace': SPACE };
  const bob = (name: string, method: string, path: string, body?: unknown, ok?: (status: number, data: Body) => boolean) =>
    step(`bob: ${name}`, method, path, body, ok, undefined, BOB_TOKEN);
  const ok200 = (s: number) => s === 200;

  const wait = midnightWait();
  if (wait) await new Promise((r) => setTimeout(r, wait));
  const now = Date.now();

  // ── seed: user-level, other-workspace, bob's, space and assigned tasks; notes to link; hooks ──
  await runner.test('seed tasks outside the API', async () => {
    const admin = "(SELECT id FROM users WHERE username = 'conformance_user')";
    seedSql(`
      INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
        SELECT '${OTHER_WS}', id, 'tasks-side', 'Tasks side', 'tasks-side', false, 'personal' FROM users WHERE username = 'conformance_user';
      INSERT INTO tasks (id, user_id, workspace_id, title, category, priority, due_at, created_at, updated_at)
        VALUES ('${USER_LEVEL}', ${admin}, NULL, 'User-level task', 'Errands', 2, '${dueIn(6, 10, now)}', '2026-11-01T08:00:00Z', '2026-11-01T08:00:00Z');
      INSERT INTO tasks (id, user_id, workspace_id, title, category, created_at, updated_at)
        VALUES ('${OTHER_WS_TASK}', ${admin}, '${OTHER_WS}', 'Side task', 'Side', '2026-11-01T08:01:00Z', '2026-11-01T08:01:00Z');
      INSERT INTO tasks (id, user_id, workspace_id, title, category, created_at, updated_at)
        VALUES ('${BOB_TASK}', '${BOB}', NULL, 'Bob task', 'Bob list', '2026-11-01T08:02:00Z', '2026-11-01T08:02:00Z');
      INSERT INTO tasks (id, user_id, workspace_id, title, category, created_at, updated_at)
        VALUES ('${SPACE_TASK}', ${admin}, '${SPACE}', 'Team task', 'Team', '2026-11-01T08:03:00Z', '2026-11-01T08:03:00Z');
      INSERT INTO tasks (id, user_id, workspace_id, title, assignee_kind, assignee_ref, priority, created_at, updated_at)
        SELECT '${WORK_TASK}', id, NULL, 'Assigned to me', 'user', id::text, 1, '2026-11-01T08:04:00Z', '2026-11-01T08:04:00Z' FROM users WHERE username = 'conformance_user';
      INSERT INTO tasks (id, user_id, workspace_id, title, assignee_kind, assignee_ref, due_at, created_at, updated_at)
        SELECT '${WORK_SPACE_TASK}', '${BOB}', '${SPACE}', 'Team work for me', 'user', id::text, '${dueIn(7, 10, now)}', '2026-11-01T08:05:00Z', '2026-11-01T08:05:00Z' FROM users WHERE username = 'conformance_user';
      INSERT INTO task_comments (task_id, user_id, author_kind, author_ref, body, created_at)
        VALUES ('${BOB_TASK}', '${BOB}', 'user', '${BOB}', 'Bob comments on his task', '2026-11-01T09:00:00Z');
      INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256)
        SELECT '${LINK_NOTE}', id, NULL, 'task-link-note', 'Task link note', 'Linked from a to-do', encode(sha256(convert_to('Linked from a to-do', 'UTF8')), 'hex') FROM users WHERE username = 'conformance_user';
      INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256)
        VALUES ('${BOB_NOTE}', '${BOB}', NULL, 'bob-task-note', 'Bob task note', 'Bob only', encode(sha256(convert_to('Bob only', 'UTF8')), 'hex'));
      INSERT INTO task_note_links (task_id, note_id, created_at) VALUES ('${BOB_TASK}', '${BOB_NOTE}', '2026-11-01T09:01:00Z');
      INSERT INTO hooks (id, user_id, name, trigger, trigger_config, action, action_config, created_at, updated_at)
        SELECT '${MESSAGE_HOOK}', id, 'Not a schedule', 'message_received', '{}', 'notify', '{}', '2026-11-01T07:00:00Z', '2026-11-01T07:00:00Z' FROM users WHERE username = 'conformance_user';
      INSERT INTO hooks (id, user_id, name, trigger, trigger_config, action, action_config, created_at, updated_at)
        VALUES ('${BOB_HOOK}', '${BOB}', 'Bob schedule', 'schedule', '{"cronExpression": "0 7 * * *", "timezone": "Europe/Berlin"}', 'spawn_agent', '{"prompt": "bob"}', '2026-11-01T07:01:00Z', '2026-11-01T07:01:00Z');
    `);
  });

  // ── anonymous: the API guard answers before any route schema ──
  const anonymous: Array<[string, string, unknown?]> = [
    ['GET', '/tasks'], ['GET', '/tasks?status=bogus'], ['POST', '/tasks', { title: 'Anon' }], ['POST', '/tasks', { nope: 1 }],
    ['GET', '/tasks/my-day'], ['POST', '/tasks/parse', { text: 'x' }], ['GET', '/tasks/lists'], ['POST', '/tasks/lists', { name: 'x' }],
    ['PATCH', '/tasks/lists', { name: 'x', newName: 'y' }], ['DELETE', '/tasks/lists?name=x'], ['POST', '/tasks/lists/move', { taskIds: [], name: null }],
    ['GET', '/tasks/role-agents'], ['PUT', '/tasks/role-agents', { role: 'coding', enabled: false }],
    ['GET', `/tasks/${USER_LEVEL}`], ['PATCH', `/tasks/${USER_LEVEL}`, { title: 'x' }], ['DELETE', `/tasks/${USER_LEVEL}`],
    ['POST', `/tasks/${USER_LEVEL}/checkout`], ['POST', `/tasks/${USER_LEVEL}/release`], ['GET', `/tasks/${USER_LEVEL}/comments`],
    ['POST', `/tasks/${USER_LEVEL}/comments`, { body: 'x' }], ['POST', `/tasks/${USER_LEVEL}/notes`, { noteId: LINK_NOTE }],
    ['DELETE', `/tasks/${USER_LEVEL}/notes/${LINK_NOTE}`], ['GET', '/me/work'],
    ['GET', '/recurring-tasks'], ['POST', '/recurring-tasks', { name: 'x' }], ['GET', `/recurring-tasks/${BOB_HOOK}`],
    ['PATCH', `/recurring-tasks/${BOB_HOOK}`, { name: 'x' }], ['DELETE', `/recurring-tasks/${BOB_HOOK}`], ['GET', `/recurring-tasks/${BOB_HOOK}/executions`],
  ];
  for (const [method, path, body] of anonymous) {
    await step(`anonymous: ${method} ${path}`, method, path, body, (s) => s === 401, undefined, null);
  }

  // ── POST /tasks: schema and creates ──
  for (const [name, body] of [
    ['no title', {}], ['empty title', { title: '' }], ['priority out of range', { title: 'T', priority: 4 }],
    ['priority not an integer', { title: 'T', priority: 1.5 }], ['assigneeKind unknown', { title: 'T', assigneeKind: 'team' }],
    ['noteAnchor malformed', { title: 'T', noteId: LINK_NOTE, noteAnchor: 'AB' }], ['noteId not a uuid', { title: 'T', noteId: 'x' }],
  ] as const) {
    await step(`POST /tasks: ${name}`, 'POST', '/tasks', body, (s) => s === 400 || s === 422);
  }
  const alpha = await take('POST /tasks: alpha', 'POST', '/tasks', { title: 'Alpha to-do', notes: 'Some notes', priority: 3, category: 'Work', estimate: 'M', dueAt: dueIn(10, 12, now) }, 200);
  const alphaId = String(alpha.id ?? '');
  const beta = await take('POST /tasks: beta in a list, starred', 'POST', '/tasks', { title: 'Beta to-do', category: 'shopping', important: true, sortOrder: 5 }, 200);
  const betaId = String(beta.id ?? '');
  const gamma = await take('POST /tasks: gamma under alpha, blocked by beta', 'POST', '/tasks', { title: 'Gamma to-do', parentId: alphaId, blockedBy: [betaId], category: 'Ärger' }, 200);
  const gammaId = String(gamma.id ?? '');
  const delta = await take('POST /tasks: delta linked to a note', 'POST', '/tasks', { title: 'Delta to-do', noteId: LINK_NOTE }, 200);
  const deltaId = String(delta.id ?? '');
  // The admin reaches a non-admin's user-level task by id, so this parent is accepted.
  await step("POST /tasks: bob's user-level task as parent (admin reach)", 'POST', '/tasks', { title: 'Orphan', parentId: BOB_TASK }, ok200);
  await step('POST /tasks: an unknown parent', 'POST', '/tasks', { title: 'Orphan', parentId: MISSING }, (s) => s === 400);
  await step('POST /tasks: a note of someone else', 'POST', '/tasks', { title: 'Stolen note', noteId: BOB_NOTE }, (s) => s === 404);

  // ── PATCH /tasks/:id ──
  await step('PATCH /tasks/:id: invalid status', 'PATCH', `/tasks/${alphaId}`, { status: 'paused' }, (s) => s === 400);
  await step('PATCH /tasks/:id: title too long', 'PATCH', `/tasks/${alphaId}`, { title: 'x'.repeat(501) }, (s) => s === 422);
  await step('PATCH /tasks/:id: unknown', 'PATCH', `/tasks/${MISSING}`, { title: 'x' }, (s) => s === 404);
  await step('PATCH /tasks/:id: own parent', 'PATCH', `/tasks/${alphaId}`, { parentId: alphaId }, (s) => s === 400);
  await step('PATCH /tasks/:id: in progress, starred', 'PATCH', `/tasks/${alphaId}`, { status: 'in_progress', important: true }, ok200);
  await step('PATCH /tasks/:id: beta done', 'PATCH', `/tasks/${betaId}`, { status: 'done' }, ok200);
  await step('PATCH /tasks/:id: delta archived', 'PATCH', `/tasks/${deltaId}`, { status: 'archived' }, ok200);

  // ── checkout / release ──
  await step('POST /tasks/:id/checkout', 'POST', `/tasks/${gammaId}/checkout`, { actor: 'conformance' }, (s) => s === 200 || s === 409);
  await step('POST /tasks/:id/checkout: alpha', 'POST', `/tasks/${alphaId}/checkout`, { actor: 'conformance', runId: 'run-1' }, (s) => s === 200 || s === 409);
  await step('POST /tasks/:id/checkout: unknown', 'POST', `/tasks/${MISSING}/checkout`, undefined, (s) => s === 404);
  await step('POST /tasks/:id/release: other holder', 'POST', `/tasks/${alphaId}/release`, { actor: 'someone-else' }, (s) => s === 200 || s === 409);
  await step('POST /tasks/:id/release: unknown', 'POST', `/tasks/${MISSING}/release`, {}, (s) => s === 404);

  // ── comments ──
  await step('POST /tasks/:id/comments: empty', 'POST', `/tasks/${alphaId}/comments`, { body: '' }, (s) => s === 422);
  await step('POST /tasks/:id/comments', 'POST', `/tasks/${alphaId}/comments`, { body: 'First comment' }, ok200);
  await step('POST /tasks/:id/comments: second', 'POST', `/tasks/${alphaId}/comments`, { body: 'Second comment 😀' }, ok200);
  await step('POST /tasks/:id/comments: unknown', 'POST', `/tasks/${MISSING}/comments`, { body: 'x' }, (s) => s === 404);

  // ── note links ──
  await step('POST /tasks/:id/notes: neither', 'POST', `/tasks/${alphaId}/notes`, {}, (s) => s === 400);
  await step('POST /tasks/:id/notes: link', 'POST', `/tasks/${alphaId}/notes`, { noteId: LINK_NOTE }, ok200);
  await step('POST /tasks/:id/notes: unknown note', 'POST', `/tasks/${alphaId}/notes`, { noteId: MISSING }, (s) => s === 404);
  await step('POST /tasks/:id/notes: unknown task', 'POST', `/tasks/${MISSING}/notes`, { noteId: LINK_NOTE }, (s) => s === 404);
  await step('POST /tasks/:id/notes: link to the user-level task', 'POST', `/tasks/${USER_LEVEL}/notes`, { noteId: LINK_NOTE }, ok200);
  await step('DELETE /tasks/:id/notes/:noteId: unknown', 'DELETE', `/tasks/${alphaId}/notes/${MISSING}`, undefined, (s) => s === 404);

  // ── lists ──
  await step('POST /tasks/lists: empty', 'POST', '/tasks/lists', { name: '' }, (s) => s === 422);
  await step('POST /tasks/lists: Errands exists', 'POST', '/tasks/lists', { name: 'errands' }, (s) => s === 409);
  await step('POST /tasks/lists: an empty list', 'POST', '/tasks/lists', { name: 'Later' }, ok200);
  await step('POST /tasks/lists: another', 'POST', '/tasks/lists', { name: 'zebra' }, ok200);
  await step('POST /tasks/lists: blank after trim', 'POST', '/tasks/lists', { name: '   ' }, (s) => s === 400);
  await step('PATCH /tasks/lists: rename shopping', 'PATCH', '/tasks/lists', { name: 'shopping', newName: ' Shopping ' }, ok200);
  await step('PATCH /tasks/lists: missing newName', 'PATCH', '/tasks/lists', { name: 'x' }, (s) => s === 422);
  await step('POST /tasks/lists/move: alpha to Later', 'POST', '/tasks/lists/move', { taskIds: [alphaId, MISSING, BOB_TASK], name: 'Later' }, ok200);
  await step('POST /tasks/lists/move: null name', 'POST', '/tasks/lists/move', { taskIds: [gammaId], name: null }, ok200);
  await step('POST /tasks/lists/move: bad body', 'POST', '/tasks/lists/move', { taskIds: 'x', name: 'y' }, (s) => s === 422);
  await step('DELETE /tasks/lists: zebra', 'DELETE', '/tasks/lists?name=zebra', undefined, ok200);
  await step('DELETE /tasks/lists: no name', 'DELETE', '/tasks/lists', undefined, (s) => s === 422);

  // ── GET /tasks/lists, /tasks, /tasks/:id, comments: the native reads ──
  await step('GET /tasks/lists', 'GET', '/tasks/lists', undefined, ok200);
  const lists = [
    '', '?status=open', '?status=done', '?status=archived', '?status=in_progress', '?status=open&limit=1', '?status=open&limit=1&offset=1',
    '?status=open&limit=abc', '?status=open&limit=0', '?status=open&limit=9999', '?status=open&offset=999', '?doneLimit=0', '?doneLimit=1&doneOffset=0',
    '?doneLimit=1&doneOffset=5', '?category=Work', '?category=later', '?category=Later', '?category=', '?category=NONE', '?category=%20Errands%20',
    '?assigneeKind=user', '?assigneeKind=user&assigneeRef=nobody', '?due=tomorrow', '?tz=', '?category=Work&status=in_progress', '?unknown=1',
  ];
  for (const q of lists) await step(`GET /tasks${q}`, 'GET', `/tasks${q}`, undefined, ok200);
  for (const q of ['?status=bogus', '?assigneeKind=team', '?view=later', '?doneLimit=-1', '?doneOffset=1.5', '?offset=x', `?assigneeRef=${'r'.repeat(201)}`, `?tz=${'z'.repeat(65)}`]) {
    await step(`GET /tasks${q}`, 'GET', `/tasks${q}`, undefined, (s) => s === 422);
  }
  await step('GET /tasks with assigneeRef of 200', 'GET', `/tasks?assigneeRef=${'r'.repeat(200)}`, undefined, ok200);
  await step('GET /tasks?view=next', 'GET', '/tasks?view=next', undefined, ok200);
  await step('GET /tasks?view=next&limit=1', 'GET', '/tasks?view=next&limit=1', undefined, ok200);
  // Node answers 500 here (recorded as it is; see the plan's item 2-g4 handoff).
  await step('GET /tasks?due=today', 'GET', '/tasks?due=today', undefined, (s) => s === 200 || s === 500);
  await step('GET /tasks?tz=UTC', 'GET', '/tasks?tz=UTC', undefined, ok200);
  await step('GET /tasks in the default workspace by header', 'GET', '/tasks', undefined, ok200, { 'X-Octipus-Workspace': 'default' });
  await step('GET /tasks in another personal workspace', 'GET', '/tasks', undefined, ok200, { 'X-Octipus-Workspace': OTHER_WS });
  await step('GET /tasks/lists in another personal workspace', 'GET', '/tasks/lists', undefined, ok200, { 'X-Octipus-Workspace': OTHER_WS });
  for (const [name, id, want] of [
    ['alpha', alphaId, 200], ['gamma', gammaId, 200], ['archived delta', deltaId, 200], ['user-level', USER_LEVEL, 200],
    ["bob's user-level (admin by id)", BOB_TASK, 200], ['other workspace', OTHER_WS_TASK, 404], ['space', SPACE_TASK, 404],
    ['unknown', MISSING, 404], ['not a uuid', 'not-a-uuid', 404], ['upper-case uuid', alphaId.toUpperCase(), 200],
  ] as const) {
    await step(`GET /tasks/:id: ${name}`, 'GET', `/tasks/${id}`, undefined, (s) => s === want);
  }
  for (const [name, id, want] of [
    ['alpha', alphaId, 200], ['none yet', gammaId, 200], ["bob's (admin by id)", BOB_TASK, 200], ['unknown', MISSING, 404], ['not a uuid', 'x', 404],
  ] as const) {
    await step(`GET /tasks/:id/comments: ${name}`, 'GET', `/tasks/${id}/comments`, undefined, (s) => s === want);
  }

  // ── my day, parse, role agents, my work ──
  await step('GET /tasks/my-day', 'GET', '/tasks/my-day', undefined, ok200);
  await step('GET /tasks/my-day?tz=UTC', 'GET', '/tasks/my-day?tz=UTC', undefined, ok200);
  await step('POST /tasks/parse: empty', 'POST', '/tasks/parse', { text: '' }, (s) => s === 422);
  await step('POST /tasks/parse', 'POST', '/tasks/parse', { text: 'call the dentist !high #Errands', tz: 'UTC' }, ok200);
  await step('GET /tasks/role-agents', 'GET', '/tasks/role-agents', undefined, ok200);
  await step('PUT /tasks/role-agents: bad body', 'PUT', '/tasks/role-agents', { role: 'coding' }, (s) => s === 422);
  await step('PUT /tasks/role-agents: unknown role on', 'PUT', '/tasks/role-agents', { role: 'no-such-role', enabled: true }, (s) => s === 400);
  await step('PUT /tasks/role-agents: coding off', 'PUT', '/tasks/role-agents', { role: 'coding', enabled: false }, ok200);
  await step('GET /me/work', 'GET', '/me/work', undefined, ok200);
  await step('GET /me/work in the space', 'GET', '/me/work', undefined, ok200, space);

  // ── space scope (Node keeps it) ──
  await step('space: GET /tasks', 'GET', '/tasks', undefined, ok200, space);
  await step('space: GET /tasks/lists', 'GET', '/tasks/lists', undefined, ok200, space);
  await step('space: GET /tasks/:id', 'GET', `/tasks/${SPACE_TASK}`, undefined, ok200, space);
  await step('space: GET /tasks/:id/comments', 'GET', `/tasks/${SPACE_TASK}/comments`, undefined, ok200, space);
  await step('space: PATCH /tasks/:id', 'PATCH', `/tasks/${SPACE_TASK}`, { priority: 1 }, ok200, space);

  // ── unlink, release, delete ──
  await step('DELETE /tasks/:id/notes/:noteId', 'DELETE', `/tasks/${alphaId}/notes/${LINK_NOTE}`, undefined, ok200);
  await step('POST /tasks/:id/release', 'POST', `/tasks/${gammaId}/release`, { actor: 'conformance' }, (s) => s === 200 || s === 409);
  await step('POST /tasks/:id/release: force', 'POST', `/tasks/${alphaId}/release`, { force: true }, (s) => s === 200 || s === 409);
  await step('DELETE /tasks/:id: unknown', 'DELETE', `/tasks/${MISSING}`, undefined, (s) => s === 404);
  await step('DELETE /tasks/:id: beta', 'DELETE', `/tasks/${betaId}`, undefined, ok200);
  await step('GET /tasks after the writes', 'GET', '/tasks', undefined, ok200);
  await step('GET /tasks/:id: gamma after its blocker went', 'GET', `/tasks/${gammaId}`, undefined, ok200);

  // ── bob: isolation ──
  await bob('GET /tasks lists only his task', 'GET', '/tasks', undefined, (s, d) => s === 200 && (d.tasks as Body[]).length === 1);
  await bob('GET /tasks/lists', 'GET', '/tasks/lists', undefined, ok200);
  await bob('GET /tasks/:id of his task (his note shows)', 'GET', `/tasks/${BOB_TASK}`, undefined, ok200);
  await bob("GET /tasks/:id of the admin's task", 'GET', `/tasks/${alphaId}`, undefined, (s) => s === 404);
  await bob("GET /tasks/:id of the admin's user-level task", 'GET', `/tasks/${USER_LEVEL}`, undefined, (s) => s === 404);
  await bob("GET /tasks/:id/comments of the admin's task", 'GET', `/tasks/${alphaId}/comments`, undefined, (s) => s === 404);
  await bob('GET /tasks/:id/comments of his task', 'GET', `/tasks/${BOB_TASK}/comments`, undefined, ok200);
  await bob("PATCH /tasks/:id of the admin's task", 'PATCH', `/tasks/${alphaId}`, { title: 'Mine' }, (s) => s === 404);
  await bob('GET /me/work', 'GET', '/me/work', undefined, ok200);
  await runner.test('bob: every space header refusal', async () => {
    for (const path of ['/tasks', '/tasks/lists', `/tasks/${SPACE_TASK}`, '/recurring-tasks']) {
      const { status, data } = await send('GET', path, undefined, space, BOB_TOKEN);
      check(status === 404 && data.code === 'workspace_denied', `GET ${path}: ${status} ${JSON.stringify(data)}`);
    }
  });

  // ── recurring tasks ──
  for (const [name, body] of [
    ['no name', { cronExpression: '0 9 * * *', actionType: 'spawn_agent', actionConfig: {} }],
    ['empty cron', { name: 'x', cronExpression: '', actionType: 'spawn_agent', actionConfig: {} }],
    ['no actionType', { name: 'x', cronExpression: '0 9 * * *', actionConfig: {} }],
    ['name not a string', { name: 5, cronExpression: '0 9 * * *', actionType: 'spawn_agent', actionConfig: {} }],
  ] as const) {
    await step(`POST /recurring-tasks: ${name}`, 'POST', '/recurring-tasks', body, (s) => s === 422);
  }
  const created: string[] = [];
  for (const [name, body] of [
    ['daily at nine', { name: 'Daily digest', description: 'Every morning', cronExpression: '0 9 * * *', timezone: 'Europe/Berlin', actionType: 'spawn_agent', actionConfig: { prompt: 'digest', topic: 'general' } }],
    ['every 15 minutes', { name: 'Quarter hour', cronExpression: '*/15 * * * *', actionType: 'execute_tool', actionConfig: { toolId: 'nope', toolName: 'x' } }],
    ['every two hours', { name: 'Two hourly', cronExpression: '30 */2 * * *', timezone: '', actionType: 'webhook', actionConfig: { url: 'http://127.0.0.1:9/hook' } }],
    ['hourly at 45', { name: 'Hourly', cronExpression: '45 * * * *', actionType: 'notify-me', actionConfig: { prompt: 'x' } }],
    ['interval fallback', { name: 'Fallback', cronExpression: 'every 5', actionType: 'spawn_agent', actionConfig: { prompt: 'x' } }],
    ['minute overflow', { name: 'Overflow', cronExpression: '75 23 * * *', actionType: 'spawn_agent', actionConfig: { prompt: 'x' } }],
    ['config a string', { name: 'String config', cronExpression: '5 4 * * 1', actionType: 'spawn_agent', actionConfig: 'plain' }],
  ] as const) {
    const out = await take(`POST /recurring-tasks: ${name}`, 'POST', '/recurring-tasks', body, 200);
    created.push(String(((out.task ?? {}) as Body).id ?? ''));
  }
  await step('POST /recurring-tasks: notify target not linked', 'POST', '/recurring-tasks', { name: 'Notify', cronExpression: '0 8 * * *', actionType: 'spawn_agent', actionConfig: { notifyChannels: ['telegram:12345'] } }, (s) => s === 400 || s === 200);
  await step('POST /recurring-tasks: send_to_user someone else', 'POST', '/recurring-tasks', { name: 'Other user', cronExpression: '0 8 * * *', actionType: 'execute_tool', actionConfig: { toolId: 'messaging', toolAction: 'send_to_user', toolParams: { user_id: BOB } } }, (s) => s === 400);
  await step('POST /recurring-tasks: no actionConfig', 'POST', '/recurring-tasks', { name: 'No config', cronExpression: '0 8 * * *', actionType: 'spawn_agent' }, (s) => s >= 400 || s === 200);
  const [daily, quarter] = created;
  await step('GET /recurring-tasks', 'GET', '/recurring-tasks', undefined, ok200);
  await step('GET /recurring-tasks/:id', 'GET', `/recurring-tasks/${daily}`, undefined, ok200);
  for (const [name, id] of [['unknown', MISSING], ['not a uuid', 'nope'], ['not a schedule', MESSAGE_HOOK], ["bob's (admin by id)", BOB_HOOK]] as const) {
    await step(`GET /recurring-tasks/:id: ${name}`, 'GET', `/recurring-tasks/${id}`, undefined, ok200);
  }
  await runner.test('seed executions of the daily recurring task', async () => {
    seedSql(`
      INSERT INTO hook_executions (hook_id, user_id, source, status, trigger_type, action_type, result, duration_ms, created_at)
        SELECT '${daily}', user_id, 'hook', 'success', 'schedule', 'spawn_agent', '{"ok": true, "n": [1, 2]}', 120, '2026-11-02T09:00:00Z' FROM hooks WHERE id = '${daily}';
      INSERT INTO hook_executions (hook_id, user_id, source, status, trigger_type, action_type, error, duration_ms, created_at)
        SELECT '${daily}', user_id, 'hook', 'error', 'schedule', 'spawn_agent', 'model unavailable', 40, '2026-11-03T09:00:00Z' FROM hooks WHERE id = '${daily}';
      INSERT INTO hook_executions (hook_id, user_id, source, status, trigger_type, action_type, created_at)
        SELECT '${daily}', user_id, 'manual_test', 'skipped', 'schedule', 'spawn_agent', '2026-11-04T09:00:00Z' FROM hooks WHERE id = '${daily}';
      UPDATE hooks SET last_error = 'model unavailable', execution_count = 2, last_executed_at = '2026-11-03T09:00:00Z' WHERE id = '${daily}';
    `);
  });
  for (const q of ['', '?limit=1', '?limit=1&offset=1', '?limit=abc&offset=xyz', '?limit=0', '?offset=10', '?limit=2.9']) {
    await step(`GET /recurring-tasks/:id/executions${q}`, 'GET', `/recurring-tasks/${daily}/executions${q}`, undefined, ok200);
  }
  // Drizzle leaves a negative limit out (every row) but passes a negative offset on (Postgres refuses it).
  await step('GET /recurring-tasks/:id/executions?limit=-1', 'GET', `/recurring-tasks/${daily}/executions?limit=-1`, undefined, ok200);
  await step('GET /recurring-tasks/:id/executions?offset=-1', 'GET', `/recurring-tasks/${daily}/executions?offset=-1`, undefined, (s) => s === 500);
  for (const [name, id] of [['unknown', MISSING], ['not a schedule', MESSAGE_HOOK], ["bob's", BOB_HOOK]] as const) {
    await step(`GET /recurring-tasks/:id/executions: ${name}`, 'GET', `/recurring-tasks/${id}/executions`, undefined, ok200);
  }
  await step('GET /recurring-tasks: daily shows its error', 'GET', `/recurring-tasks/${daily}`, undefined, ok200);
  await step('PATCH /recurring-tasks/:id: bad body', 'PATCH', `/recurring-tasks/${daily}`, { isEnabled: 'no' }, (s) => s === 422);
  await step('PATCH /recurring-tasks/:id: rename', 'PATCH', `/recurring-tasks/${daily}`, { name: 'Morning digest', description: '' }, ok200);
  await step('PATCH /recurring-tasks/:id: pause', 'PATCH', `/recurring-tasks/${daily}`, { isEnabled: false }, ok200);
  await step('PATCH /recurring-tasks/:id: resume clears the error', 'PATCH', `/recurring-tasks/${daily}`, { isEnabled: true }, ok200);
  await step('PATCH /recurring-tasks/:id: new cron keeps the zone', 'PATCH', `/recurring-tasks/${daily}`, { cronExpression: '15 6 * * *' }, ok200);
  await step('PATCH /recurring-tasks/:id: new cron and zone', 'PATCH', `/recurring-tasks/${quarter}`, { cronExpression: '0 */3 * * *', timezone: 'America/New_York' }, ok200);
  await step('PATCH /recurring-tasks/:id: empty cron', 'PATCH', `/recurring-tasks/${quarter}`, { cronExpression: '' }, ok200);
  await step('PATCH /recurring-tasks/:id: nothing', 'PATCH', `/recurring-tasks/${quarter}`, {}, ok200);
  for (const [name, id] of [['unknown', MISSING], ['not a schedule', MESSAGE_HOOK], ["bob's (admin by id)", BOB_HOOK]] as const) {
    await step(`PATCH /recurring-tasks/:id: ${name}`, 'PATCH', `/recurring-tasks/${id}`, { name: 'Changed' }, ok200);
  }
  await step('DELETE /recurring-tasks/:id: unknown', 'DELETE', `/recurring-tasks/${MISSING}`, undefined, ok200);
  await step('DELETE /recurring-tasks/:id: not a schedule', 'DELETE', `/recurring-tasks/${MESSAGE_HOOK}`, undefined, ok200);
  await step('DELETE /recurring-tasks/:id', 'DELETE', `/recurring-tasks/${quarter}`, undefined, ok200);
  await step('GET /recurring-tasks after the writes', 'GET', '/recurring-tasks', undefined, ok200);
  await bob('GET /recurring-tasks', 'GET', '/recurring-tasks', undefined, ok200);
  await bob("GET /recurring-tasks/:id of the admin's", 'GET', `/recurring-tasks/${daily}`, undefined, (s, d) => s === 200 && d.error === 'Task not found');
  await bob("PATCH /recurring-tasks/:id of the admin's", 'PATCH', `/recurring-tasks/${daily}`, { name: 'Mine' }, (s, d) => s === 200 && d.error === 'Task not found');
  await bob("DELETE /recurring-tasks/:id of the admin's", 'DELETE', `/recurring-tasks/${daily}`, undefined, (s, d) => s === 200 && d.error === 'Task not found');
  await bob('POST /recurring-tasks', 'POST', '/recurring-tasks', { name: 'Bob weekly', cronExpression: '0 10 * * 1', actionType: 'spawn_agent', actionConfig: { prompt: 'weekly' } }, ok200);
  await step('space: GET /recurring-tasks', 'GET', '/recurring-tasks', undefined, ok200, space);
}
