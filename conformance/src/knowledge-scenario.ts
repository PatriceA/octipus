/**
 * Knowledge scenario: the whole `knowledge` route group (plan item 2-g6), 9
 * contract operations of src/api/routes/knowledge.ts. The e2e `knowledge`
 * suite only reaches the knowledge tool, not these routes. Covers anonymous
 * refusals (the API guard), every route schema (scope literal, search body),
 * the knowledge scopes (personal rows narrowed to the request's workspace,
 * product docs readable by everyone, another user's, a space's and an
 * install row out of reach, `?scope=install` for the admin with its audit row
 * and refused for the seeded non-admin `conformance_bob`), list paging and
 * the purpose filter, an archived note's chunk (listed nowhere, still read by
 * id), the cleanup history per scope, the capability gate (no embedding model
 * is configured here: readiness says so, stats, search and index answer 409)
 * and the writes that stay with Node (delete, cleanup dry run and real run).
 *
 * Runs after skills-native; last, so its writes change no earlier recording.
 */
import type { APIClient } from '../../scripts/e2e/client.ts';
import { fixtures } from '../../scripts/e2e/fixtures.ts';
import type { TestRunner } from '../../scripts/e2e/runner.ts';
import { seedSql } from './db.ts';
import { BOB, BOB_TOKEN, SPACE } from './notifications-scenario.ts';

type Body = Record<string, unknown>;

const KB_WS = '7a7a7a7a-7a7a-4a7a-8a7a-7a7a7a7a7a7a';
const ARCHIVED_NOTE = '7b7b7b7b-7b7b-4b7b-8b7b-7b7b7b7b7b7b';
const OWN_DOC = '7c7c7c7c-7c7c-4c7c-8c7c-7c7c7c7c7c7c';
const OWN_MEMORY = '7d7d7d7d-7d7d-4d7d-8d7d-7d7d7d7d7d7d';
const OWN_DEFAULT_WS = '7e7e7e7e-7e7e-4e7e-8e7e-7e7e7e7e7e7e';
const OWN_OTHER_WS = '7f7f7f7f-7f7f-4f7f-8f7f-7f7f7f7f7f7f';
const OWN_ARCHIVED = '8a8a8a8a-8a8a-4a8a-8a8a-8a8a8a8a8a8a';
const PRODUCT_DOC = '8b8b8b8b-8b8b-4b8b-8b8b-8b8b8b8b8b8b';
const INSTALL_ROW = '8c8c8c8c-8c8c-4c8c-8c8c-8c8c8c8c8c8c';
const BOB_ROW = '8d8d8d8d-8d8d-4d8d-8d8d-8d8d8d8d8d8d';
const SPACE_ROW = '8e8e8e8e-8e8e-4e8e-8e8e-8e8e8e8e8e8e';
const MISSING = '8f8f8f8f-8f8f-4f8f-8f8f-8f8f8f8f8f8f';

const ADMIN = "(SELECT id FROM users WHERE username = 'conformance_user')";
const ADMIN_DEFAULT_WS = `(SELECT id FROM workspaces WHERE user_id = ${ADMIN} AND is_default)`;

function row(id: string, user: string, workspace: string, purpose: string, sourceId: string, content: string, created: string, extra: { abstract?: string; metadata?: string } = {}): string {
  const q = (s: string) => `'${s.replace(/'/g, "''")}'`;
  return `INSERT INTO embeddings (id, user_id, workspace_id, purpose, source_id, content, model, embedding, content_sha256, embedding_version, metadata, abstract, created_at)
    VALUES ('${id}', ${user}, ${workspace}, ${q(purpose)}, ${q(sourceId)}, ${q(content)}, 'conf-embed', '[1,0,0]', md5(${q(content)}), 'conf-v1',
            ${extra.metadata ?? "'{}'"}, ${extra.abstract ? q(extra.abstract) : 'NULL'}, '${created}');`;
}

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

export async function testKnowledgeNative(runner: TestRunner, _client: APIClient): Promise<void> {
  const base = process.env.API_URL ?? '';
  const send = async (method: string, path: string, body?: unknown, token: string | null = fixtures.authToken, headers: Record<string, string> = {}) => {
    const res = await fetch(`${base}${path}`, {
      method,
      headers: {
        Connection: 'close',
        ...(body !== undefined ? { 'Content-Type': 'application/json' } : {}),
        ...(token ? { Authorization: `Bearer ${token}` } : {}),
        ...headers,
      },
      body: body === undefined ? undefined : typeof body === 'string' ? body : JSON.stringify(body),
    });
    const text = await res.text();
    let data: Body = {};
    try { data = JSON.parse(text) as Body; } catch { data = { text }; }
    return { status: res.status, data };
  };
  const step = (name: string, method: string, path: string, body?: unknown, ok?: (status: number, data: Body) => boolean, token?: string | null, headers?: Record<string, string>) =>
    runner.test(name, async () => {
      const { status, data } = await send(method, path, body, token, headers);
      if (ok) check(ok(status, data), `${method} ${path}: ${status} ${JSON.stringify(data)}`);
    });
  const bob = (name: string, method: string, path: string, body?: unknown, ok?: (status: number, data: Body) => boolean) =>
    step(`bob: ${name}`, method, path, body, ok, BOB_TOKEN);
  const anon = (name: string, method: string, path: string, body?: unknown) =>
    step(`anonymous: ${name}`, method, path, body, (s) => s === 401, null);
  const is = (want: number) => (s: number) => s === want;
  const space = { 'X-Octipus-Workspace': SPACE };

  // ── seed: a second personal workspace, an archived note, chunks of every owner kind, cleanup runs ──
  await runner.test('seed knowledge outside the API', async () => {
    seedSql(`
      INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
        SELECT '${KB_WS}', id, 'conf-kb', 'Conf KB', 'conf-kb', false, 'personal' FROM users WHERE username = 'conformance_user';
      INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256, archived_at)
        SELECT '${ARCHIVED_NOTE}', id, NULL, 'conf-kb-archived', 'Archived', 'gone', encode(sha256(convert_to('gone', 'UTF8')), 'hex'), '2026-01-02T00:00:00Z'
          FROM users WHERE username = 'conformance_user';
      ${row(OWN_DOC, ADMIN, 'NULL', 'document', '/conf/kb/guide.md', 'A guide the admin indexed before workspaces.', '2026-01-01T10:00:00Z', { abstract: 'Guide', metadata: `'{"fileName":"guide.md","chunkIndex":0}'` })}
      ${row(OWN_MEMORY, ADMIN, 'NULL', 'memory', 'session:conf', 'Remember the conformance run.', '2026-01-01T11:00:00Z', { metadata: 'NULL' })}
      ${row(OWN_DEFAULT_WS, ADMIN, ADMIN_DEFAULT_WS, 'document', '/conf/kb/default.md', 'In the default workspace.', '2026-01-01T12:00:00Z')}
      ${row(OWN_OTHER_WS, ADMIN, `'${KB_WS}'`, 'document', '/conf/kb/other.md', 'In another personal workspace.', '2026-01-01T13:00:00Z')}
      ${row(OWN_ARCHIVED, ADMIN, 'NULL', 'document', `note:${ARCHIVED_NOTE}`, 'Chunk of an archived note.', '2026-01-01T14:00:00Z')}
      ${row(PRODUCT_DOC, 'NULL', 'NULL', 'document', 'docs/README.md', 'Product documentation.', '2026-01-01T09:00:00Z', { metadata: `'{"source":"octipus-docs"}'` })}
      ${row(INSTALL_ROW, 'NULL', 'NULL', 'document', '/conf/kb/install.md', 'An install row.', '2026-01-01T08:00:00Z')}
      ${row(BOB_ROW, `'${BOB}'`, 'NULL', 'memory', 'session:bob', 'Bob remembers.', '2026-01-01T15:00:00Z')}
      ${row(SPACE_ROW, ADMIN, `'${SPACE}'`, 'document', '/conf/kb/space.md', 'In the team space.', '2026-01-01T16:00:00Z')}
      INSERT INTO cleanup_audit_log (triggered_by, dry_run, orphaned_documents, total_removed, total_before, total_after, duration_ms, created_at, user_id, workspace_id) VALUES
        ('manual', true, 1, 1, 5, 5, 12, '2026-01-03T10:00:00Z', ${ADMIN}, NULL),
        ('manual', false, 0, 0, 5, 5, 9, '2026-01-03T11:00:00Z', ${ADMIN}, NULL),
        ('manual', false, 2, 2, 3, 1, 7, '2026-01-03T12:00:00Z', '${BOB}', NULL),
        ('manual', true, 0, 0, 1, 1, 3, '2026-01-03T13:00:00Z', NULL, '${SPACE}'),
        ('cron', false, 0, 0, 9, 9, NULL, '2026-01-03T14:00:00Z', NULL, NULL);
    `);
  });

  // ── anonymous: the API guard answers before any route ──
  await anon('list', 'GET', '/knowledge');
  await anon('readiness', 'GET', '/knowledge/readiness');
  await anon('stats', 'GET', '/knowledge/stats');
  await anon('search', 'POST', '/knowledge/search', { query: 'x' });
  await anon('one entry', 'GET', `/knowledge/${OWN_DOC}`);
  await anon('cleanup history', 'GET', '/knowledge/cleanup-history');
  await anon('delete', 'DELETE', `/knowledge/${OWN_DOC}`);
  await anon('cleanup', 'POST', '/knowledge/cleanup', {});
  await anon('index', 'POST', '/knowledge/index', { path: 'x.md' });

  // ── readiness: no embedding model, so the knowledge base is off (same answer for a non-admin) ──
  await step('readiness', 'GET', '/knowledge/readiness', undefined, (s, d) => s === 200 && d.configured === false);
  await bob('readiness', 'GET', '/knowledge/readiness', undefined, is(200));
  await step('readiness: ignored query', 'GET', '/knowledge/readiness?scope=install', undefined, is(200));

  // ── list: personal scope, paging, purpose, workspaces ──
  await step('list', 'GET', '/knowledge', undefined, (s, d) => s === 200 && d.total === 5 && (d.entries as unknown[]).length === 4);
  await step('list: page', 'GET', '/knowledge?limit=2&offset=1', undefined, (s, d) => s === 200 && (d.entries as unknown[]).length === 2);
  await step('list: zero limit', 'GET', '/knowledge?limit=0', undefined, is(200));
  await step('list: leading zeros', 'GET', '/knowledge?limit=007&offset=00', undefined, is(200));
  await step('list: empty limit and purpose', 'GET', '/knowledge?limit=&offset=&purpose=', undefined, is(200));
  await step('list: purpose', 'GET', '/knowledge?purpose=memory', undefined, (s, d) => s === 200 && d.total === 1);
  await step('list: unknown purpose', 'GET', '/knowledge?purpose=nothing', undefined, (s, d) => s === 200 && d.total === 0);
  await step('list: personal scope', 'GET', '/knowledge?scope=personal', undefined, is(200));
  await step('list: unknown scope', 'GET', '/knowledge?scope=everything', undefined, is(422));
  await step('list: install scope', 'GET', '/knowledge?scope=install&purpose=document', undefined, (s, d) => s === 200 && d.total === 7);
  await step('list: install scope, every purpose', 'GET', '/knowledge?scope=install', undefined, is(200));
  await step('list: not a number', 'GET', '/knowledge?limit=abc');
  await step('list: negative', 'GET', '/knowledge?limit=-1');
  await step('list: trailing text', 'GET', '/knowledge?limit=2x');
  await step('list: repeated key', 'GET', '/knowledge?limit=1&limit=2');
  // A decoded NUL is rejected by PostgreSQL; the error body is Node's (review of f5a13405).
  await step('list: NUL purpose', 'GET', '/knowledge?purpose=%00');
  await step('list: another personal workspace', 'GET', '/knowledge', undefined, is(200), undefined, { 'X-Octipus-Workspace': KB_WS });
  await step('list: default workspace by header', 'GET', '/knowledge', undefined, is(200), undefined, { 'X-Octipus-Workspace': 'default' });
  await step('space: list', 'GET', '/knowledge', undefined, is(200), undefined, space);
  await bob('list', 'GET', '/knowledge', undefined, (s, d) => s === 200 && d.total === 2);
  await bob('install scope refused', 'GET', '/knowledge?scope=install', undefined, is(403));

  // ── one entry ──
  await step('entry: own', 'GET', `/knowledge/${OWN_DOC}`, undefined, is(200));
  await step('entry: own, null metadata', 'GET', `/knowledge/${OWN_MEMORY}`, undefined, is(200));
  await step('entry: upper-case id', 'GET', `/knowledge/${OWN_DOC.toUpperCase()}`, undefined, is(200));
  await step('entry: archived note chunk', 'GET', `/knowledge/${OWN_ARCHIVED}`, undefined, is(200));
  await step('entry: product doc', 'GET', `/knowledge/${PRODUCT_DOC}`, undefined, is(200));
  await step('entry: other workspace row from the default one', 'GET', `/knowledge/${OWN_OTHER_WS}`, undefined, is(404));
  await step('entry: other workspace row there', 'GET', `/knowledge/${OWN_OTHER_WS}`, undefined, is(200), undefined, { 'X-Octipus-Workspace': KB_WS });
  await step('entry: bob\'s', 'GET', `/knowledge/${BOB_ROW}`, undefined, is(404));
  await step('entry: space row, personal scope', 'GET', `/knowledge/${SPACE_ROW}`, undefined, is(404));
  await step('entry: install row, personal scope', 'GET', `/knowledge/${INSTALL_ROW}`, undefined, is(404));
  await step('entry: install row, install scope', 'GET', `/knowledge/${INSTALL_ROW}?scope=install`, undefined, is(200));
  await step('entry: unknown scope', 'GET', `/knowledge/${OWN_DOC}?scope=team`, undefined, is(422));
  await step('entry: missing', 'GET', `/knowledge/${MISSING}`, undefined, is(404));
  await step('entry: not a uuid', 'GET', '/knowledge/not-a-uuid', undefined, is(404));
  await step('entry: escaped id', 'GET', `/knowledge/${OWN_DOC.slice(0, 35)}%3${OWN_DOC.slice(36)}`);
  await step('space: entry', 'GET', `/knowledge/${SPACE_ROW}`, undefined, is(200), undefined, space);
  await bob('entry: own', 'GET', `/knowledge/${BOB_ROW}`, undefined, is(200));
  await bob('entry: admin\'s', 'GET', `/knowledge/${OWN_DOC}`, undefined, is(404));
  await bob('entry: install scope refused', 'GET', `/knowledge/${INSTALL_ROW}?scope=install`, undefined, is(403));

  // ── cleanup history ──
  await step('cleanup history', 'GET', '/knowledge/cleanup-history', undefined, (s, d) => s === 200 && (d.history as unknown[]).length === 2);
  await step('cleanup history: limit', 'GET', '/knowledge/cleanup-history?limit=1', undefined, is(200));
  await step('cleanup history: zero limit', 'GET', '/knowledge/cleanup-history?limit=0', undefined, is(200));
  // Five seeded runs plus the scheduled run Node's boot records (no user: install only).
  await step('cleanup history: install scope', 'GET', '/knowledge/cleanup-history?scope=install', undefined, (s, d) => s === 200 && (d.history as unknown[]).length === 6);
  await step('cleanup history: unknown scope', 'GET', '/knowledge/cleanup-history?scope=all', undefined, is(422));
  await step('cleanup history: not a number', 'GET', '/knowledge/cleanup-history?limit=many');
  await step('space: cleanup history', 'GET', '/knowledge/cleanup-history', undefined, is(200), undefined, space);
  await bob('cleanup history', 'GET', '/knowledge/cleanup-history', undefined, (s, d) => s === 200 && (d.history as unknown[]).length === 1);
  await bob('cleanup history: install scope refused', 'GET', '/knowledge/cleanup-history?scope=install', undefined, is(403));

  // ── stats: gated on the embedding capability (before the scope) ──
  await step('stats', 'GET', '/knowledge/stats', undefined, is(409));
  await step('stats: install scope', 'GET', '/knowledge/stats?scope=install', undefined, is(409));
  await step('stats: unknown scope', 'GET', '/knowledge/stats?scope=all', undefined, is(422));
  await bob('stats: install scope', 'GET', '/knowledge/stats?scope=install', undefined, is(409));

  // ── search: body schema first, then the capability gate ──
  await step('search', 'POST', '/knowledge/search', { query: 'guide' }, is(409));
  await step('search: every member', 'POST', '/knowledge/search', { query: 'guide', mode: 'keyword', limit: 3, purpose: 'document', minSimilarity: 0.2, repoIds: [] }, is(409));
  await step('search: extra member', 'POST', '/knowledge/search', { query: 'guide', extra: true });
  await step('search: no query', 'POST', '/knowledge/search', {}, is(422));
  await step('search: query not a string', 'POST', '/knowledge/search', { query: 3 }, is(422));
  await step('search: unknown mode', 'POST', '/knowledge/search', { query: 'x', mode: 'fuzzy' }, is(422));
  await step('search: limit as text', 'POST', '/knowledge/search', { query: 'x', limit: '5' });
  await step('search: limit null', 'POST', '/knowledge/search', { query: 'x', limit: null });
  await step('search: repo ids not strings', 'POST', '/knowledge/search', { query: 'x', repoIds: [1] }, is(422));
  await step('search: body an array', 'POST', '/knowledge/search', [], is(422));
  await step('search: not json', 'POST', '/knowledge/search', '{"query":', (s) => s >= 400);
  await step('search: unknown scope', 'POST', '/knowledge/search?scope=all', { query: 'x' }, is(422));
  await step('search: install scope', 'POST', '/knowledge/search?scope=install', { query: 'x' }, is(409));
  await bob('search', 'POST', '/knowledge/search', { query: 'x' }, is(409));
  await step('space: search', 'POST', '/knowledge/search', { query: 'x' }, is(409), undefined, space);

  // ── writes: stay with Node ──
  await step('index', 'POST', '/knowledge/index', { path: 'notes.md' }, is(409));
  await step('index: schema', 'POST', '/knowledge/index', {}, is(422));
  await step('cleanup: dry run', 'POST', '/knowledge/cleanup', { dryRun: true }, is(200));
  await step('cleanup: schema', 'POST', '/knowledge/cleanup', { dryRun: 'yes' }, is(422));
  await bob('cleanup: install scope refused', 'POST', '/knowledge/cleanup?scope=install', { dryRun: true }, is(403));
  await step('delete: bob\'s', 'DELETE', `/knowledge/${BOB_ROW}`, undefined, is(404));
  await step('delete: own', 'DELETE', `/knowledge/${OWN_MEMORY}`, undefined, is(200));
  await step('delete: again', 'DELETE', `/knowledge/${OWN_MEMORY}`, undefined, is(404));
  await step('delete: not a uuid', 'DELETE', '/knowledge/not-a-uuid', undefined, is(404));
  await step('cleanup', 'POST', '/knowledge/cleanup', {}, is(200));
  await step('list after the writes', 'GET', '/knowledge', undefined, is(200));
  await step('cleanup history after the writes', 'GET', '/knowledge/cleanup-history', undefined, is(200));
}
