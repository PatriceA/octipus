/**
 * Notes scenario: the whole `notes` route group (plan item 2-g3). The e2e
 * suite calls none of its 22 operations. Covers anonymous refusals (the API
 * guard, before any route schema), every route schema (list query, save body,
 * the sha patterns, query sorts, the daily date pattern, proposal filters,
 * pin and move bodies, to-do lines), the personal flows (save, update,
 * create-only and `ifSha256` conflicts, capture, daily notes with archive,
 * restore and fresh, move with its alias, pin, archive, restore, hard delete,
 * to-dos from task lines, suggestions without an embedding model), the reads
 * the Rust front serves (list with filters, search, preview and limits,
 * property query, index, tags, daily lookup), the workspace rule (a
 * user-level note is read in the default workspace, another personal
 * workspace's note is not), the space scope through the seeded `conf-team`
 * space (space saves, revisions, merge, proposals) and per-user isolation
 * through the seeded non-admin `conformance_bob`.
 *
 * Runs after persona-native; last, so its writes change no earlier recording.
 */
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import { fixtures } from '../node-reference/scripts/e2e/fixtures.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { seedSql } from './db.ts';
import { BOB, BOB_TOKEN, SPACE } from './notifications-scenario.ts';

type Body = Record<string, unknown>;

const USER_LEVEL = '2a2a2a2a-2a2a-4a2a-8a2a-2a2a2a2a2a2a';
const OTHER_WS = '2b2b2b2b-2b2b-4b2b-8b2b-2b2b2b2b2b2b';
const OTHER_WS_NOTE = '2c2c2c2c-2c2c-4c2c-8c2c-2c2c2c2c2c2c';
const BOB_NOTE = '2d2d2d2d-2d2d-4d2d-8d2d-2d2d2d2d2d2d';
const SPACE_NOTE = '2e2e2e2e-2e2e-4e2e-8e2e-2e2e2e2e2e2e';
const MISSING = '2f2f2f2f-2f2f-4f2f-8f2f-2f2f2f2f2f2f';
const ZERO_SHA = '0'.repeat(64);

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

/** A note row inserted straight into the scenario database (`sha` computed by Postgres). */
function noteRow(id: string, user: string, workspace: string, slug: string, title: string, body: string, extra = ''): string {
  const q = (s: string) => `'${s.replace(/'/g, "''")}'`;
  return `INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256${extra ? ', tags, frontmatter' : ''})
    VALUES ('${id}', ${user}, ${workspace}, ${q(slug)}, ${q(title)}, ${q(body)}, encode(sha256(convert_to(${q(body)}, 'UTF8')), 'hex')${extra ? `, ${extra}` : ''});`;
}

export async function testNotesNative(runner: TestRunner, client: APIClient): Promise<void> {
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
  const save = async (name: string, body: Body, want: number, headers?: Record<string, string>): Promise<Body> => {
    let out: Body = {};
    await runner.test(`POST /notes: ${name}`, async () => {
      const { status, data } = await send('POST', '/notes', body, headers);
      check(status === want, `${status} ${JSON.stringify(data)}`);
      out = data;
    });
    return out;
  };
  const space = { 'X-Octipus-Workspace': SPACE };
  const bob = (name: string, method: string, path: string, body?: unknown, ok?: (status: number, data: Body) => boolean) =>
    step(`bob: ${name}`, method, path, body, ok, undefined, BOB_TOKEN);

  // ── seed: a user-level note, a second personal workspace, bob's note, a space note ──
  await runner.test('seed notes outside the API', async () => {
    const admin = "(SELECT id FROM users WHERE username = 'conformance_user')";
    seedSql(`
      INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
        SELECT '${OTHER_WS}', id, 'notes-side', 'Notes side', 'notes-side', false, 'personal' FROM users WHERE username = 'conformance_user';
      ${noteRow(USER_LEVEL, admin, 'NULL', 'user-level', 'User level', '# User level\n\nWritten before workspaces. #legacy', "'{legacy}', '{\"rank\": 2.50, \"flag\": true}'")}
      ${noteRow(OTHER_WS_NOTE, admin, `'${OTHER_WS}'`, 'side-note', 'Side note', 'In another personal workspace. #side', "'{side}', '{}'")}
      ${noteRow(BOB_NOTE, `'${BOB}'`, 'NULL', 'bob-note', 'Bob note', 'Bob only. #bob', "'{bob}', '{}'")}
      ${noteRow(SPACE_NOTE, admin, `'${SPACE}'`, 'team-plan', 'Team plan', '# Team plan\n\nline one\nline two\n', "'{team}', '{}'")}
    `);
  });

  // ── anonymous: the API guard answers before any route schema ──
  const anonymous: Array<[string, string, unknown?]> = [
    ['GET', '/notes'],
    ['GET', '/notes?archived=bad'],
    ['POST', '/notes', { title: 'Anon' }],
    ['POST', '/notes', { nope: 1 }],
    ['POST', '/notes/capture', { text: 'anon' }],
    ['GET', '/notes/daily?date=2026-01-02'],
    ['GET', '/notes/daily'],
    ['POST', '/notes/daily', { date: '2026-01-02' }],
    ['GET', '/notes/index'],
    ['GET', '/notes/tags'],
    ['POST', '/notes/query', {}],
    ['GET', '/notes/proposals'],
    ['POST', `/notes/proposals/${MISSING}/accept`],
    ['POST', `/notes/proposals/${MISSING}/reject`],
    ['GET', `/notes/${USER_LEVEL}`],
    ['DELETE', `/notes/${USER_LEVEL}`],
    ['GET', `/notes/${USER_LEVEL}/revisions`],
    ['GET', `/notes/${USER_LEVEL}/revisions/${MISSING}`],
    ['POST', `/notes/${USER_LEVEL}/revisions/${MISSING}/restore`],
    ['POST', `/notes/${USER_LEVEL}/merge`, { base: '', text: '' }],
    ['POST', `/notes/${USER_LEVEL}/move`, { slug: 'x' }],
    ['PATCH', `/notes/${USER_LEVEL}/pin`, { pinned: true }],
    ['PATCH', `/notes/${USER_LEVEL}/pin`, { pinned: 'yes' }],
    ['POST', `/notes/${USER_LEVEL}/restore`],
    ['GET', `/notes/${USER_LEVEL}/suggestions`],
    ['POST', `/notes/${USER_LEVEL}/todos`, {}],
  ];
  for (const [method, path, body] of anonymous) {
    await step(`anonymous: ${method} ${path}`, method, path, body, (s) => s === 401, undefined, null);
  }

  // ── POST /notes: schema and personal saves ──
  await save('no title', { body: 'x' }, 422);
  await save('title not a string', { title: 5 }, 422);
  await save('tags not strings', { title: 'T', tags: [1] }, 422);
  await save('baseSha256 not hex', { title: 'T', baseSha256: 'abc' }, 422);
  await save('ifSha256 upper case', { title: 'T', ifSha256: 'A'.repeat(64) }, 422);
  await save('createOnly not boolean', { title: 'T', createOnly: 'yes' }, 422);
  const alpha = await save('create alpha', {
    title: 'Alpha plan', body: '# Alpha plan\n\nSee [[Beta notes]] and [[user-level]]. #Project #alpha\n\n- [ ] write the draft\n- [ ] review it\n- [x] done already\n',
    tags: ['work'], frontmatter: { status: 'active', priority: 2, nested: { a: [1, 'x'] } },
  }, 200);
  const alphaNote = (alpha.note ?? {}) as Body;
  const alphaId = String(alphaNote.id ?? '');
  const beta = await save('create beta (resolves the ghost link)', {
    title: 'Beta notes', body: 'Beta body with 100% of _the_ words. #project', noteKind: 'literature', frontmatter: { status: 'done', priority: 1 },
  }, 200);
  const betaId = String(((beta.note ?? {}) as Body).id ?? '');
  const gamma = await save('create gamma with a slug', {
    slug: 'Folder/Gamma Note', title: 'gamma lower', body: 'Gamma links [[Alpha plan]] #alpha', noteKind: 'moc',
  }, 200);
  const gammaId = String(((gamma.note ?? {}) as Body).id ?? '');
  await save('a lesson note (sorted after the user\'s own)', { title: 'Lesson one', body: 'Learned something', noteKind: 'lesson' }, 200);
  await save('a note tagged session-learning', { title: 'Session learning', body: 'From a session', tags: ['session-learning'] }, 200);
  await save('emoji and unicode title', { title: 'Ünïcødé 😀 note', body: 'Grüße aus Frankfurt' }, 200);
  await save('update alpha by id', { id: alphaId, title: 'Alpha plan', body: `${String(alphaNote.body ?? '')}\nMore text.\n`, tags: ['work', 'later'], frontmatter: { status: 'active', priority: 3, nested: { a: [1, 'x'] } } }, 200);
  await save('unchanged save of beta', { id: betaId, title: 'Beta notes', body: 'Beta body with 100% of _the_ words. #project', noteKind: 'literature', frontmatter: { status: 'done', priority: 1 } }, 200);
  await save('save by slug updates the existing note', { slug: 'beta-notes', title: 'Beta notes', body: 'Beta body with 100% of _the_ words. #project\nSecond line.', noteKind: 'literature', frontmatter: { status: 'done', priority: 1 } }, 200);
  await save('createOnly on an existing slug', { slug: 'beta-notes', title: 'Beta again', createOnly: true }, 409);
  await save('ifSha256 that is not the stored sha', { id: betaId, title: 'Beta notes', body: 'stale write', ifSha256: ZERO_SHA }, 409);
  await save('unknown id', { id: MISSING, title: 'Ghost' }, 404);
  await save('id that is not a uuid', { id: 'not-a-uuid', title: 'Ghost' }, 500);
  await save("someone else's note by id", { id: BOB_NOTE, title: 'Mine now' }, 404);

  // ── GET /notes ──
  const lists = [
    '', '?kind=literature', '?kind=none', '?tag=alpha', '?tag=work', '?includeArchived=true', '?archived=only',
    '?q=alpha', '?q=ALPHA%20draft', '?q=100%25', '?q=_the_', '?q=%20%20', '?q=gamma%20folder', '?limit=1', '?limit=0', '?limit=-5',
    '?limit=2.7', '?limit=9999', '?limit=abc', '?preview=true&kind=note', '?preview=true&q=beta', '?preview=1', '?limit=2&limit=3',
  ];
  for (const q of lists) await step(`GET /notes${q}`, 'GET', `/notes${q}`, undefined, (s) => s === 200 || s === 500);
  await step('GET /notes?archived=bad', 'GET', '/notes?archived=bad', undefined, (s) => s === 422);
  // A decoded NUL (`%00`, `\u0000`) is rejected by PostgreSQL; Node answers these (item 38).
  await step('GET /notes: NUL q', 'GET', '/notes?q=a%00b');
  await step('GET /notes: NUL tag', 'GET', '/notes?tag=%00');
  await step('POST /notes/query: NUL kind', 'POST', '/notes/query', { kind: '\u0000' });
  await step('POST /notes: NUL title', 'POST', '/notes', { title: 'a\u0000b' });
  await step('GET /notes with q over 200', 'GET', `/notes?q=${'q'.repeat(201)}`, undefined, (s) => s === 422);
  await step('GET /notes with q of 200', 'GET', `/notes?q=${'q'.repeat(200)}`, undefined, (s) => s === 200);
  await step('GET /notes in the default workspace by header', 'GET', '/notes', undefined, (s) => s === 200, { 'X-Octipus-Workspace': 'default' });
  await step('GET /notes in another personal workspace', 'GET', '/notes', undefined, (s) => s === 200, { 'X-Octipus-Workspace': OTHER_WS });

  // ── POST /notes/query ──
  const queries: Array<[string, unknown, number]> = [
    ['empty', {}, 200],
    ['kind', { kind: 'literature' }, 200],
    ['tag', { tag: 'alpha' }, 200],
    ['frontmatter match', { frontmatter: { status: 'active' } }, 200],
    ['frontmatter nested', { frontmatter: { nested: { a: [1] } } }, 200],
    ['frontmatter number', { frontmatter: { priority: 1 } }, 200],
    ['frontmatter empty', { frontmatter: {} }, 200],
    ['sort title asc', { sort: 'title', order: 'asc' }, 200],
    ['sort title desc', { sort: 'title' }, 200],
    ['sort created asc', { sort: 'created', order: 'asc' }, 200],
    ['sort date', { sort: 'date', order: 'asc' }, 200],
    ['sort updated', { sort: 'updated' }, 200],
    ['limit 1', { limit: 1, sort: 'title', order: 'asc' }, 200],
    ['limit 0', { limit: 0, sort: 'title', order: 'asc' }, 200],
    ['limit 5000', { limit: 5000, sort: 'title', order: 'asc' }, 200],
    ['limit 2.5', { limit: 2.5, sort: 'title', order: 'asc' }, 500],
    ['unknown sort', { sort: 'size' }, 422],
    ['unknown order', { order: 'up' }, 422],
    ['limit a string', { limit: '5' }, 422],
    ['frontmatter an array', { frontmatter: [] }, 422],
  ];
  for (const [what, body, want] of queries) await step(`POST /notes/query: ${what}`, 'POST', '/notes/query', body, (s) => s === want);
  await step('POST /notes/query without a body', 'POST', '/notes/query', undefined, (s) => s === 422 || s === 200);

  // ── index and tags ──
  await step('GET /notes/index', 'GET', '/notes/index', undefined, (s, d) => s === 200 && Array.isArray(d.notes));
  await step('GET /notes/tags', 'GET', '/notes/tags', undefined, (s, d) => s === 200 && Array.isArray(d.tags));
  await step('GET /notes/tags in another personal workspace', 'GET', '/notes/tags', undefined, (s) => s === 200, { 'X-Octipus-Workspace': OTHER_WS });

  // ── move ──
  await step('POST /:id/move: empty slug', 'POST', `/notes/${gammaId}/move`, { slug: '' }, (s) => s === 422);
  await step('POST /:id/move: slug too long', 'POST', `/notes/${gammaId}/move`, { slug: 's'.repeat(301) }, (s) => s === 422);
  await step('POST /:id/move: slug empty once normalized', 'POST', `/notes/${gammaId}/move`, { slug: '///' }, (s) => s === 400);
  await step('POST /:id/move: taken slug', 'POST', `/notes/${gammaId}/move`, { slug: 'beta-notes' }, (s) => s === 409);
  await step('POST /:id/move: unknown note', 'POST', `/notes/${MISSING}/move`, { slug: 'anywhere' }, (s) => s === 404);
  await step('POST /:id/move: same slug', 'POST', `/notes/${gammaId}/move`, { slug: 'folder/gamma-note' }, (s) => s === 200);
  await step('POST /:id/move', 'POST', `/notes/${gammaId}/move`, { slug: 'Archive/Gamma Moved' }, (s) => s === 200);
  await step('GET /notes/index after the move (movedFrom)', 'GET', '/notes/index');

  // ── pin ──
  await step('PATCH /:id/pin: not boolean', 'PATCH', `/notes/${betaId}/pin`, { pinned: 'yes' }, (s) => s === 422);
  await step('PATCH /:id/pin: no body', 'PATCH', `/notes/${betaId}/pin`, undefined, (s) => s === 422);
  await step('PATCH /:id/pin: extra property', 'PATCH', `/notes/${betaId}/pin`, { pinned: true, extra: 1 }, (s) => s === 200 || s === 422);
  await step('PATCH /:id/pin', 'PATCH', `/notes/${betaId}/pin`, { pinned: true }, (s, d) => s === 200 && d.pinned === true);
  await step('PATCH /:id/pin: unknown note', 'PATCH', `/notes/${MISSING}/pin`, { pinned: true }, (s) => s === 404);
  await step('PATCH /:id/pin: not a uuid', 'PATCH', '/notes/not-a-uuid/pin', { pinned: true }, (s) => s === 404 || s === 500);
  await step('PATCH /:id/pin: user-level note', 'PATCH', `/notes/${USER_LEVEL}/pin`, { pinned: true }, (s) => s === 200);
  await step('PATCH /:id/pin: other workspace note', 'PATCH', `/notes/${OTHER_WS_NOTE}/pin`, { pinned: true }, (s) => s === 404);
  await step("PATCH /:id/pin: bob's note", 'PATCH', `/notes/${BOB_NOTE}/pin`, { pinned: true }, (s) => s === 404);
  await step('GET /notes after pinning (pinned first)', 'GET', '/notes');
  await step('PATCH /:id/pin: unpin user-level', 'PATCH', `/notes/${USER_LEVEL}/pin`, { pinned: false }, (s) => s === 200);

  // ── GET /:id and suggestions ──
  await step('GET /:id alpha (links, backlinks)', 'GET', `/notes/${alphaId}`, undefined, (s) => s === 200);
  await step('GET /:id beta', 'GET', `/notes/${betaId}`, undefined, (s) => s === 200);
  await step('GET /:id user-level', 'GET', `/notes/${USER_LEVEL}`, undefined, (s) => s === 200);
  await step('GET /:id other workspace note', 'GET', `/notes/${OTHER_WS_NOTE}`, undefined, (s) => s === 404);
  await step('GET /:id not a uuid', 'GET', '/notes/not-a-uuid', undefined, (s) => s === 404 || s === 500);
  await step('GET /:id/suggestions', 'GET', `/notes/${alphaId}/suggestions`, undefined, (s) => s === 200);
  await step('GET /:id/suggestions: unknown note', 'GET', `/notes/${MISSING}/suggestions`, undefined, (s) => s === 404);

  // ── to-dos from task lines ──
  await step('POST /:id/todos: lines not integers', 'POST', `/notes/${alphaId}/todos`, { lines: ['1'] }, (s) => s === 422);
  await step('POST /:id/todos: negative line', 'POST', `/notes/${alphaId}/todos`, { lines: [-1] }, (s) => s === 422);
  await step('POST /:id/todos: unknown note', 'POST', `/notes/${MISSING}/todos`, {}, (s) => s === 404);
  await step('POST /:id/todos: one line', 'POST', `/notes/${alphaId}/todos`, { lines: [4] }, (s) => s === 200);
  await step('POST /:id/todos: every unticked line', 'POST', `/notes/${alphaId}/todos`, {}, (s) => s === 200);
  await step('GET /:id alpha with its to-dos', 'GET', `/notes/${alphaId}`, undefined, (s, d) => s === 200 && Array.isArray(d.linkedTasks));

  // ── capture and daily ──
  await step('POST /notes/capture: no text', 'POST', '/notes/capture', {}, (s) => s === 422);
  await step('POST /notes/capture: invalid date', 'POST', '/notes/capture', { text: 'x', date: 'not a date' }, (s) => s === 400);
  await step('POST /notes/capture', 'POST', '/notes/capture', { text: 'captured [[Alpha plan]] #inbox', date: '2026-03-04' }, (s) => s === 200);
  await step('POST /notes/capture: second line', 'POST', '/notes/capture', { text: 'second capture', date: '2026-03-04' }, (s) => s === 200);
  for (const date of ['2026-03-04', '2026-03-05', '2026-02-29', '2024-02-29', '0099-01-01', '2026-13-01', '26-01-01', '']) {
    await step(`GET /notes/daily?date=${date}`, 'GET', `/notes/daily?date=${date}`, undefined, (s) => [200, 400, 422].includes(s));
  }
  await step('GET /notes/daily without a date', 'GET', '/notes/daily', undefined, (s) => s === 422);
  await step('GET /notes/daily in another personal workspace', 'GET', '/notes/daily?date=2026-03-04', undefined, (s) => s === 200, { 'X-Octipus-Workspace': OTHER_WS });
  await step('POST /notes/daily: bad date', 'POST', '/notes/daily', { date: '2026-3-4' }, (s) => s === 422);
  await step('POST /notes/daily: impossible date', 'POST', '/notes/daily', { date: '2026-02-30' }, (s) => s === 400);
  await step('POST /notes/daily: new day', 'POST', '/notes/daily', { date: '2026-03-06' }, (s) => s === 200);
  await step('POST /notes/daily: existing day', 'POST', '/notes/daily', { date: '2026-03-04' }, (s) => s === 200);
  let dailyId = '';
  await runner.test('archive the 2026-03-06 daily note', async () => {
    const { data } = await send('GET', '/notes/daily?date=2026-03-06');
    dailyId = String(((data.note ?? {}) as Body).id ?? '');
    const { status } = await send('DELETE', `/notes/${dailyId}`);
    check(status === 200, `archive ${status}`);
  });
  await step('GET /notes/daily of an archived day', 'GET', '/notes/daily?date=2026-03-06', undefined, (s) => s === 200);
  await step('POST /notes/daily: archived day', 'POST', '/notes/daily', { date: '2026-03-06' }, (s) => s === 409);
  await step('POST /notes/capture: archived day', 'POST', '/notes/capture', { text: 'late', date: '2026-03-06' }, (s) => s === 409);
  await step('POST /notes/daily: fresh', 'POST', '/notes/daily', { date: '2026-03-06', fresh: true }, (s) => s === 200);
  await step('POST /notes/daily: restore with nothing archived', 'POST', '/notes/daily', { date: '2026-03-06', restore: true }, (s) => s === 200);

  // ── archive, restore, hard delete ──
  await step('DELETE /:id: unknown', 'DELETE', `/notes/${MISSING}`, undefined, (s) => s === 404);
  await step('DELETE /:id archives beta', 'DELETE', `/notes/${betaId}`, undefined, (s) => s === 200);
  await step('DELETE /:id twice', 'DELETE', `/notes/${betaId}`, undefined, (s) => s === 404);
  await step('GET /notes?archived=only after the archive', 'GET', '/notes?archived=only');
  await step('GET /notes/tags after the archive', 'GET', '/notes/tags');
  await step('GET /notes/index after the archive', 'GET', '/notes/index');
  await step('POST /notes/query after the archive', 'POST', '/notes/query', { sort: 'title', order: 'asc' });
  await step('POST /:id/restore', 'POST', `/notes/${betaId}/restore`, undefined, (s) => s === 200);
  await step('POST /:id/restore: not archived', 'POST', `/notes/${betaId}/restore`, undefined, (s) => s === 200 || s === 404);
  await step('POST /:id/restore: unknown', 'POST', `/notes/${MISSING}/restore`, undefined, (s) => s === 404);
  await step('DELETE /:id?hard=true', 'DELETE', `/notes/${gammaId}?hard=true`, undefined, (s) => s === 200);
  await step('DELETE /:id?hard=yes archives', 'DELETE', `/notes/${dailyId}?hard=yes`, undefined, (s) => s === 200 || s === 404);
  await step('GET /notes?includeArchived=true at the end', 'GET', '/notes?includeArchived=true');

  // ── space-only routes in the personal scope: 404 ──
  await step('GET /notes/proposals (personal)', 'GET', '/notes/proposals', undefined, (s) => s === 404);
  await step('GET /notes/proposals: invalid noteId', 'GET', '/notes/proposals?noteId=x', undefined, (s) => s === 422);
  await step('GET /notes/proposals: invalid status', 'GET', '/notes/proposals?status=open', undefined, (s) => s === 422);
  await step('POST /notes/proposals/:id/accept (personal)', 'POST', `/notes/proposals/${MISSING}/accept`, undefined, (s) => s === 404);
  await step('POST /notes/proposals/:id/reject (personal)', 'POST', `/notes/proposals/${MISSING}/reject`, undefined, (s) => s === 404);
  await step('GET /:id/revisions (personal)', 'GET', `/notes/${alphaId}/revisions`, undefined, (s) => s === 404);
  await step('GET /:id/revisions/:rid (personal)', 'GET', `/notes/${alphaId}/revisions/${MISSING}`, undefined, (s) => s === 404);
  await step('POST /:id/revisions/:rid/restore (personal)', 'POST', `/notes/${alphaId}/revisions/${MISSING}/restore`, undefined, (s) => s === 404);
  await step('POST /:id/merge (personal)', 'POST', `/notes/${alphaId}/merge`, { base: 'a', text: 'b' }, (s) => s === 404);
  await step('POST /:id/merge: no text', 'POST', `/notes/${alphaId}/merge`, { base: 'a' }, (s) => s === 422);

  // ── the space scope ──
  await step('space: GET /notes', 'GET', '/notes', undefined, (s) => s === 200, space);
  await step('space: GET /notes/index', 'GET', '/notes/index', undefined, (s) => s === 200, space);
  await step('space: GET /notes/tags', 'GET', '/notes/tags', undefined, (s) => s === 200, space);
  await step('space: POST /notes/query', 'POST', '/notes/query', { sort: 'title', order: 'asc' }, (s) => s === 200, space);
  await step('space: GET /:id', 'GET', `/notes/${SPACE_NOTE}`, undefined, (s) => s === 200, space);
  await step('space: personal note not reachable', 'GET', `/notes/${alphaId}`, undefined, (s) => s === 404, space);
  let spaceSha = '';
  await runner.test('space: read the sha of the space note', async () => {
    const { data } = await send('GET', `/notes/${SPACE_NOTE}`, undefined, space);
    spaceSha = String(data.bodySha256 ?? '');
  });
  await runner.test('space: POST /notes body write without a base', async () => {
    const { status } = await send('POST', '/notes', { id: SPACE_NOTE, title: 'Team plan', body: 'no base' }, space);
    check(status === 400, `status ${status}`);
  });
  await runner.test('space: POST /notes with a base', async () => {
    const { status } = await send('POST', '/notes', { id: SPACE_NOTE, title: 'Team plan', body: '# Team plan\n\nline one changed\nline two\n', baseSha256: spaceSha }, space);
    check(status === 200, `status ${status}`);
  });
  await runner.test('space: POST /notes with a stale base', async () => {
    const { status } = await send('POST', '/notes', { id: SPACE_NOTE, title: 'Team plan', body: '# Team plan\n\nline one other\nline two\n', baseSha256: spaceSha }, space);
    check(status === 409 || status === 200, `status ${status}`);
  });
  await step('space: POST /notes create', 'POST', '/notes', { title: 'Space created', body: 'made in the space' }, (s) => s === 200, space);
  await step('space: POST /:id/merge', 'POST', `/notes/${SPACE_NOTE}/merge`, { base: '# Team plan\n\nline one changed\nline two\n', text: '# Team plan\n\nline one changed\nline two\nline three\n' }, (s) => s === 200 || s === 409, space);
  await step('space: POST /:id/merge unknown note', 'POST', `/notes/${MISSING}/merge`, { base: '', text: '' }, (s) => s === 404, space);
  let revisionId = '';
  await runner.test('space: GET /:id/revisions', async () => {
    const { status, data } = await send('GET', `/notes/${SPACE_NOTE}/revisions`, undefined, space);
    check(status === 200, `status ${status}`);
    const revisions = (data.revisions ?? []) as Body[];
    revisionId = String(revisions[revisions.length - 1]?.id ?? MISSING);
  });
  await step('space: GET /:id/revisions unknown note', 'GET', `/notes/${MISSING}/revisions`, undefined, (s) => s === 404, space);
  await runner.test('space: GET /:id/revisions/:rid', async () => {
    const { status } = await send('GET', `/notes/${SPACE_NOTE}/revisions/${revisionId}`, undefined, space);
    check(status === 200 || status === 404, `status ${status}`);
  });
  await step('space: GET /:id/revisions/:rid unknown', 'GET', `/notes/${SPACE_NOTE}/revisions/${MISSING}`, undefined, (s) => s === 404, space);
  await runner.test('space: POST /:id/revisions/:rid/restore', async () => {
    const { status } = await send('POST', `/notes/${SPACE_NOTE}/revisions/${revisionId}/restore`, undefined, space);
    check(status === 200 || status === 404, `status ${status}`);
  });
  await step('space: POST revision restore unknown', 'POST', `/notes/${SPACE_NOTE}/revisions/${MISSING}/restore`, undefined, (s) => s === 404, space);
  await step('space: GET /notes/proposals', 'GET', '/notes/proposals', undefined, (s) => s === 200, space);
  await step('space: GET /notes/proposals?status=pending', 'GET', `/notes/proposals?status=pending&noteId=${SPACE_NOTE}`, undefined, (s) => s === 200, space);
  await step('space: accept unknown proposal', 'POST', `/notes/proposals/${MISSING}/accept`, undefined, (s) => s >= 400, space);
  await step('space: reject unknown proposal', 'POST', `/notes/proposals/${MISSING}/reject`, undefined, (s) => s >= 400, space);
  await step('space: PATCH /:id/pin', 'PATCH', `/notes/${SPACE_NOTE}/pin`, { pinned: true }, (s) => s === 200, space);
  await step('space: GET /notes/daily', 'GET', '/notes/daily?date=2026-03-04', undefined, (s) => s === 200, space);
  await step('space: GET /:id/suggestions', 'GET', `/notes/${SPACE_NOTE}/suggestions`, undefined, (s) => s === 200, space);

  // ── bob: isolation ──
  await bob('GET /notes lists only his note', 'GET', '/notes', undefined, (s, d) => s === 200 && (d.notes as Body[]).length === 1);
  await bob('GET /notes/index', 'GET', '/notes/index', undefined, (s) => s === 200);
  await bob('GET /notes/tags', 'GET', '/notes/tags', undefined, (s) => s === 200);
  await bob('POST /notes/query', 'POST', '/notes/query', {}, (s) => s === 200);
  await bob("GET /:id of the admin's note", 'GET', `/notes/${alphaId}`, undefined, (s) => s === 404);
  await bob("PATCH /:id/pin of the admin's note", 'PATCH', `/notes/${alphaId}/pin`, { pinned: false }, (s) => s === 404);
  await bob("DELETE /:id of the admin's note", 'DELETE', `/notes/${alphaId}`, undefined, (s) => s === 404);
  await bob('GET /notes/daily', 'GET', '/notes/daily?date=2026-03-04', undefined, (s, d) => s === 200 && d.note === null);
  await runner.test('bob: every space header refusal', async () => {
    for (const [method, path] of [['GET', '/notes'], ['GET', '/notes/tags'], ['PATCH', `/notes/${SPACE_NOTE}/pin`]] as const) {
      const { status, data } = await send(method, path, method === 'PATCH' ? { pinned: true } : undefined, space, BOB_TOKEN);
      check(status === 404 && data.code === 'workspace_denied', `${method} ${path}: ${status} ${JSON.stringify(data)}`);
    }
  });
  await bob('PATCH /:id/pin of his note', 'PATCH', `/notes/${BOB_NOTE}/pin`, { pinned: true }, (s) => s === 200);
  await step('GET /notes after bob pinned his note', 'GET', '/notes');
}
