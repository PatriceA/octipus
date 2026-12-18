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
 * is configured here: readiness says so, stats, search and index answer 409),
 * then the same reads with the fake provider's embedding model bound
 * (readiness probes it, stats count, search in every mode, scope and repo
 * filter, successful filtering on known repositories, see `withKnownRepos`; undone afterwards, see
 * `withEmbeddingModel`) and the writes that
 * stay with Node (delete, cleanup dry run and real run).
 *
 * Runs after skills-native; last, so its writes change no earlier recording.
 */
import { mkdirSync, realpathSync, rmSync } from 'node:fs';
import { join } from 'node:path';
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import { fixtures } from '../node-reference/scripts/e2e/fixtures.ts';
import { fakeEmbedder } from '../node-reference/src/test-helpers/fake-embedding.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { scenarioPsql, seedSql } from './db.ts';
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

/** Each seeded chunk's text: seeded with it, embedded from it while an embedding model is bound. */
const CONTENT: Record<string, string> = {
  [OWN_DOC]: 'A guide the admin indexed before workspaces.',
  [OWN_MEMORY]: 'Remember the conformance run.',
  [OWN_DEFAULT_WS]: 'In the default workspace.',
  [OWN_OTHER_WS]: 'In another personal workspace.',
  [OWN_ARCHIVED]: 'Chunk of an archived note.',
  [PRODUCT_DOC]: 'Product documentation.',
  [INSTALL_ROW]: 'An install row.',
  [BOB_ROW]: 'Bob remembers.',
  [SPACE_ROW]: 'In the team space.',
};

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
      ${row(OWN_DOC, ADMIN, 'NULL', 'document', '/conf/kb/guide.md', CONTENT[OWN_DOC], '2026-01-01T10:00:00Z', { abstract: 'Guide', metadata: `'{"fileName":"guide.md","chunkIndex":0}'` })}
      ${row(OWN_MEMORY, ADMIN, 'NULL', 'memory', 'session:conf', CONTENT[OWN_MEMORY], '2026-01-01T11:00:00Z', { metadata: 'NULL' })}
      ${row(OWN_DEFAULT_WS, ADMIN, ADMIN_DEFAULT_WS, 'document', '/conf/kb/default.md', CONTENT[OWN_DEFAULT_WS], '2026-01-01T12:00:00Z')}
      ${row(OWN_OTHER_WS, ADMIN, `'${KB_WS}'`, 'document', '/conf/kb/other.md', CONTENT[OWN_OTHER_WS], '2026-01-01T13:00:00Z')}
      ${row(OWN_ARCHIVED, ADMIN, 'NULL', 'document', `note:${ARCHIVED_NOTE}`, CONTENT[OWN_ARCHIVED], '2026-01-01T14:00:00Z')}
      ${row(PRODUCT_DOC, 'NULL', 'NULL', 'document', 'docs/README.md', CONTENT[PRODUCT_DOC], '2026-01-01T09:00:00Z', { metadata: `'{"source":"octipus-docs"}'` })}
      ${row(INSTALL_ROW, 'NULL', 'NULL', 'document', '/conf/kb/install.md', CONTENT[INSTALL_ROW], '2026-01-01T08:00:00Z')}
      ${row(BOB_ROW, `'${BOB}'`, 'NULL', 'memory', 'session:bob', CONTENT[BOB_ROW], '2026-01-01T15:00:00Z')}
      ${row(SPACE_ROW, ADMIN, `'${SPACE}'`, 'document', '/conf/kb/space.md', CONTENT[SPACE_ROW], '2026-01-01T16:00:00Z')}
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

  await withEmbeddingModel(runner, async () => {
    // ── readiness: the self-check embeds a probe and round-trips a vector row; a non-admin learns only the verdict ──
    await step('embedding: readiness', 'GET', '/knowledge/readiness', undefined, (s, d) => s === 200 && d.ready === true);
    await bob('embedding: readiness', 'GET', '/knowledge/readiness', undefined, (s, d) => s === 200 && d.ready === true && d.checks === undefined);

    // ── stats: the visible rows per scope (DB only) ──
    // The seeded rows plus the chunks catch-up indexing gave earlier scenarios' notes.
    await step('embedding: stats', 'GET', '/knowledge/stats', undefined, (s, d) => s === 200 && (d.total as number) > 5);
    await step('embedding: stats, personal scope', 'GET', '/knowledge/stats?scope=personal', undefined, is(200));
    await step('embedding: stats, install scope', 'GET', '/knowledge/stats?scope=install', undefined, (s, d) => s === 200 && (d.total as number) > 9);
    await step('embedding: stats, another personal workspace', 'GET', '/knowledge/stats', undefined, is(200), undefined, { 'X-Octipus-Workspace': KB_WS });
    await step('embedding: stats, unknown scope', 'GET', '/knowledge/stats?scope=all', undefined, is(422));
    await step('embedding: space stats', 'GET', '/knowledge/stats', undefined, is(200), undefined, space);
    await bob('embedding: stats', 'GET', '/knowledge/stats', undefined, (s, d) => s === 200 && d.total === 2);
    await bob('embedding: stats, install scope refused', 'GET', '/knowledge/stats?scope=install', undefined, is(403));

    // ── search: every mode, its default threshold and an explicit one, purpose, limit, scopes, repo filter ──
    const search = (name: string, body: Body, ok: (s: number, d: Body) => boolean = is(200), query = '', headers?: Record<string, string>) =>
      step(`embedding: search ${name}`, 'POST', `/knowledge/search${query}`, body, ok, undefined, headers);
    const hits = (n: number) => (s: number, d: Body) => s === 200 && (d.results as unknown[]).length === n;
    await search('hybrid (default)', { query: 'guide admin indexed' }, (s, d) => s === 200 && d.mode === 'hybrid' && (d.results as unknown[]).length > 0);
    await search('semantic', { query: 'guide admin indexed', mode: 'semantic' }, (s, d) => s === 200 && d.minSimilarity === 0.35);
    await search('keyword', { query: 'workspace', mode: 'keyword' }, (s, d) => s === 200 && d.minSimilarity === 0);
    await search('keyword, no match', { query: 'zebra', mode: 'keyword' }, hits(0));
    await search('hybrid, keyword hit below the bar', { query: 'workspace', minSimilarity: 0.99 });
    await search('semantic, everything', { query: 'workspace', mode: 'semantic', minSimilarity: 0, limit: 20 });
    await search('semantic, limit', { query: 'workspace', mode: 'semantic', minSimilarity: 0, limit: 1 }, hits(1));
    await search('purpose', { query: 'conformance run', purpose: 'memory', minSimilarity: 0 });
    await search('archived note left out', { query: 'archived note chunk', mode: 'keyword' }, hits(0));
    await search('product docs', { query: 'product documentation', mode: 'keyword' }, hits(1));
    await search('no repo ids', { query: 'guide', repoIds: [] });
    await search('unknown repo id', { query: 'guide', repoIds: [MISSING] }, is(400));
    await search('install scope', { query: 'install row', mode: 'keyword' }, hits(1), '?scope=install');
    await search('another personal workspace', { query: 'personal workspace', mode: 'keyword' }, hits(1), '', { 'X-Octipus-Workspace': KB_WS });
    await search('space', { query: 'team space', mode: 'keyword' }, is(200), '', space);
    await bob('embedding: search', 'POST', '/knowledge/search', { query: 'remembers', mode: 'keyword' }, hits(1));
    await bob('embedding: search, install scope refused', 'POST', '/knowledge/search?scope=install', { query: 'x' }, is(403));
    // The admin's install-scope stats and search each wrote an audit row (removed again with the binding). Read in
    // the database, not through the API: their ids in a recording would renumber every later recording's ids.
    await runner.test('embedding: install-scope audit rows', async () => {
      const n = dbValue(`SELECT count(*) FROM audit_log WHERE action = 'knowledge_install_access' AND details->>'op' IN ('stats', 'search') AND user_id = ${ADMIN}::text`);
      check(n === '2', `audit rows: ${n}`);
    });

    await withKnownRepos(runner, async () => {
      // ── repo filter: known repositories of the requester narrow every mode; another owner's never leak ──
      const repoHits = (want: string[]) => (s: number, d: Body) => {
        const results = (d.results ?? []) as Array<{ id: string; repoId: string | null }>;
        return s === 200 && results.length > 0
          && results.every((r) => want.includes(r.repoId ?? '') && !BOB_REPO_ROWS.includes(r.id))
          && want.every((id) => results.some((r) => r.repoId === id));
      };
      const repoQuery = 'repository guide';
      await search('one known repo, keyword', { query: repoQuery, mode: 'keyword', repoIds: [REPO_A] }, repoHits([REPO_A]));
      await search('one known repo, semantic', { query: repoQuery, mode: 'semantic', minSimilarity: 0, repoIds: [REPO_A] }, repoHits([REPO_A]));
      await search('one known repo, hybrid', { query: repoQuery, minSimilarity: 0, repoIds: [REPO_A] }, repoHits([REPO_A]));
      await search('one known repo, other repo', { query: repoQuery, mode: 'keyword', repoIds: [REPO_B] }, repoHits([REPO_B]));
      await search('two known repos, keyword', { query: repoQuery, mode: 'keyword', repoIds: [REPO_A, REPO_B] }, repoHits([REPO_A, REPO_B]));
      await search('two known repos, semantic', { query: repoQuery, mode: 'semantic', minSimilarity: 0, repoIds: [REPO_B, REPO_A] }, repoHits([REPO_A, REPO_B]));
      await search('two known repos, hybrid', { query: repoQuery, minSimilarity: 0, repoIds: [REPO_A, REPO_B] }, repoHits([REPO_A, REPO_B]));
      await search('known repo twice', { query: repoQuery, mode: 'keyword', repoIds: [REPO_A, REPO_A] }, repoHits([REPO_A]));
      // Without a selection every known repo and the rows outside any repo are candidates; another owner's rows never.
      await search('known repos, no selection', { query: repoQuery, mode: 'keyword', limit: 20 }, (s, d) => {
        const results = d.results as Array<{ id: string; repoId: string | null }>;
        return s === 200 && results.some((r) => r.repoId === REPO_A) && results.some((r) => r.repoId === REPO_B)
          && !results.some((r) => BOB_REPO_ROWS.includes(r.id));
      });
      await search('another owner\'s repo', { query: repoQuery, repoIds: [BOB_REPO] }, is(400));
      await search('known and foreign repo', { query: repoQuery, mode: 'keyword', repoIds: [REPO_A, BOB_REPO] }, is(400));
      await search('known and unknown repo', { query: repoQuery, mode: 'keyword', repoIds: [REPO_A, MISSING] }, is(400));
      await search('repo id not a uuid', { query: repoQuery, mode: 'keyword', repoIds: ['not-a-uuid'] }, is(400));
      // The install scope reads every owner's rows; the repo boundary is still the admin's own registry.
      await search('one known repo, install scope', { query: repoQuery, mode: 'keyword', repoIds: [REPO_A] }, (s, d) =>
        s === 200 && (d.results as Array<{ repoId: string }>).every((r) => r.repoId === REPO_A), '?scope=install');
      await search('another owner\'s repo, install scope', { query: repoQuery, repoIds: [BOB_REPO] }, is(400), '?scope=install');
      // The registry is per personal workspace (its files root): another workspace and a space know none of these.
      await search('known repo, another personal workspace', { query: repoQuery, mode: 'keyword', repoIds: [REPO_A] }, is(400), '', { 'X-Octipus-Workspace': KB_WS });
      await search('known repo, space', { query: repoQuery, mode: 'keyword', repoIds: [REPO_A] }, is(400), '', space);
      await search('no repo ids, space', { query: repoQuery, mode: 'keyword', repoIds: [] }, is(200), '', space);
      await bob('embedding: search, own repo', 'POST', '/knowledge/search', { query: repoQuery, mode: 'keyword', repoIds: [BOB_REPO] }, (s, d) => {
        const results = d.results as Array<{ id: string; repoId: string }>;
        return s === 200 && results.length === 1 && results[0].id === BOB_REPO_DOC;
      });
      await bob('embedding: search, the admin\'s repo', 'POST', '/knowledge/search', { query: repoQuery, mode: 'keyword', repoIds: [REPO_A] }, is(400));
    });
  });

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

const SAVED = 'conf_kb_saved';

/**
 * Wait until `sample` returns the same non-null value `stableRounds` times in a row. Throws when that does
 * not happen within `tries` samples, so a scenario never records against a database still being written.
 */
export async function settle(sample: () => string | null, { stableRounds = 3, tries = 60, intervalMs = 1000 } = {}): Promise<void> {
  let last: string | null = null;
  for (let stable = 0, n = 0; n < tries; n++) {
    const now = sample();
    stable = now !== null && now === last ? stable + 1 : 0;
    if (stable >= stableRounds) return;
    last = now;
    await new Promise((r) => setTimeout(r, intervalMs));
  }
  throw new Error(`not settled after ${tries} samples (last: ${last ?? 'pending'})`);
}

/** One value read in the recording's database: not through the API, so nothing of it is recorded. */
function dbValue(sql: string): string {
  return scenarioPsql(['-At', '-c', sql]).trim();
}
const REPO_A = '9b9b9b9b-9b9b-4b9b-8b9b-9b9b9b9b9b9b';
const REPO_B = '9c9c9c9c-9c9c-4c9c-8c9c-9c9c9c9c9c9c';
const BOB_REPO = '9d9d9d9d-9d9d-4d9d-8d9d-9d9d9d9d9d9d';
const REPO_A_DOC = '9e9e9e9e-9e9e-4e9e-8e9e-9e9e9e9e9e9e';
const REPO_B_DOC = '9f9f9f9f-9f9f-4f9f-8f9f-9f9f9f9f9f9f';
const BOB_REPO_DOC = 'a0a0a0a0-a0a0-4a0a-8a0a-a0a0a0a0a0a0';
/** Bob's chunk tagged with the admin's repo A: the owner scope, not the repo id, keeps it from the admin. */
const BOB_IN_A = 'a1a1a1a1-a1a1-4a1a-8a1a-a1a1a1a1a1a1';
const BOB_REPO_ROWS = [BOB_REPO_DOC, BOB_IN_A];

/**
 * Run `body` with two repositories the admin's registry knows (`workspace_repos` rows whose roots are
 * repositories under the admin's personal files root, so `loadRepoGraph` keeps them), one of Bob's under
 * his, and chunks tagged with each. Inside `withEmbeddingModel`: its restore deletes the chunks; the rows
 * and directories are removed here, so no later recording sees them.
 */
async function withKnownRepos(runner: TestRunner, body: () => Promise<void>): Promise<void> {
  const work = process.env.CONFORMANCE_WORK ?? '';
  const embed = fakeEmbedder();
  const dirs: string[] = [];
  /** A repository root (a `.git` directory) under `owner`'s default personal workspace files root. */
  const repoDir = (owner: string, name: string): string => {
    const filesDir = dbValue(`SELECT files_dir FROM workspaces WHERE user_id = ${owner} AND is_default AND kind = 'personal'`);
    const ownerId = dbValue(`SELECT ${owner}::text`);
    check(filesDir !== '' && ownerId !== '', `no default workspace for ${owner}`);
    const dir = join(work, 'workspace', 'users', ownerId, 'workspaces', filesDir, 'files', name);
    mkdirSync(join(dir, '.git'), { recursive: true });
    dirs.push(dir);
    return realpathSync(dir);
  };
  const chunk = (id: string, user: string, repo: string, sourceId: string, content: string) =>
    `INSERT INTO embeddings (id, user_id, workspace_id, repo_id, purpose, source_id, content, model, embedding, content_sha256, embedding_version, metadata, last_verified_at, created_at)
      VALUES ('${id}', ${user}, NULL, '${repo}', 'document', '${sourceId}', '${content}', 'fake-embed', '[${embed(content).join(',')}]', md5('${content}'), 'conf-v1', '{}', now(), '2026-01-01T17:00:00Z');`;
  await runner.test('seed known repositories', async () => {
    check(work !== '', 'CONFORMANCE_WORK is not set');
    const bob = `'${BOB}'::uuid`;
    const a = repoDir(ADMIN, 'conf-kb-alpha');
    const b = repoDir(ADMIN, 'conf-kb-beta');
    const own = repoDir(bob, 'conf-kb-bob');
    seedSql(`
      INSERT INTO workspace_repos (id, user_id, name, root_path) VALUES
        ('${REPO_A}', ${ADMIN}, 'conf-kb-alpha', '${a}'),
        ('${REPO_B}', ${ADMIN}, 'conf-kb-beta', '${b}'),
        ('${BOB_REPO}', ${bob}, 'conf-kb-bob', '${own}');
      ${chunk(REPO_A_DOC, ADMIN, REPO_A, '/conf/kb/alpha/README.md', 'Repository alpha guide for the parser.')}
      ${chunk(REPO_B_DOC, ADMIN, REPO_B, '/conf/kb/beta/README.md', 'Repository beta guide for the renderer.')}
      ${chunk(BOB_REPO_DOC, bob, BOB_REPO, '/conf/kb/bob/README.md', 'Repository guide Bob keeps.')}
      ${chunk(BOB_IN_A, bob, REPO_A, '/conf/kb/bob/alpha.md', 'Repository alpha guide Bob copied.')}
    `);
  });
  try {
    await body();
  } finally {
    await runner.test('remove known repositories', async () => {
      seedSql(`DELETE FROM workspace_repos WHERE id IN ('${REPO_A}', '${REPO_B}', '${BOB_REPO}');`);
      for (const dir of dirs) rmSync(dir, { recursive: true, force: true });
    });
  }
}

/** An Ollama row (the fake provider at OLLAMA_URL): the bootstrap custom-openai provider has no embeddings. */
const EMBED_MODEL = 'conf-kb-embed';
const EMBED_MODEL_ID = '9a9a9a9a-9a9a-4a9a-8a9a-9a9a9a9a9a9a';

/**
 * Run `body` with the fake provider's model bound to the embedding topic and
 * the seeded chunks embedded by the fake provider's embedder (a seeded Ollama
 * row, bound through the API), then put back
 * everything it changed, so the rows the later scenarios record are the ones
 * they recorded before this part existed: the binding (through the API, so
 * Node's capability snapshot follows), the seeded vectors (verified now, so
 * `ageDays` and the freshness factor do not depend on the recording day), the access counts
 * search bumps, and the rows written meanwhile (catch-up indexing chunks and the backlog it drained, audit, usage). The probe row
 * of the self-check is deleted by the check itself.
 */
async function withEmbeddingModel(runner: TestRunner, body: () => Promise<void>): Promise<void> {
  const base = process.env.API_URL ?? '';
  const bind = (primaryModel: string | null) =>
    runner.test(`embedding model ${primaryModel ? 'bound' : 'unbound'}`, async () => {
      const res = await fetch(`${base}/topics/embedding/binding`, {
        method: 'PUT',
        headers: { Connection: 'close', 'Content-Type': 'application/json', Authorization: `Bearer ${fixtures.authToken}` },
        body: JSON.stringify({ primaryModel }),
      });
      check(res.status === 200, `binding: ${res.status} ${await res.text()}`);
      // Node refreshes its capability snapshot 50 ms after a model write, asynchronously.
      await new Promise((r) => setTimeout(r, 1500));
    });
  const embed = fakeEmbedder();
  await runner.test('embed the seeded chunks', async () => {
    seedSql(`
      CREATE TABLE ${SAVED} AS SELECT id, embedding, access_count, last_accessed_at, last_verified_at FROM embeddings;
      CREATE TABLE ${SAVED}_audit AS SELECT id FROM audit_log;
      CREATE TABLE ${SAVED}_cost AS SELECT id FROM cost_log;
      CREATE TABLE ${SAVED}_backlog AS SELECT * FROM index_backlog;
      INSERT INTO model_config (id, name, provider, model_id) VALUES ('${EMBED_MODEL_ID}', '${EMBED_MODEL}', 'ollama', 'fake-embed');
      ${Object.entries(CONTENT).map(([id, text]) => `UPDATE embeddings SET embedding = '[${embed(text).join(',')}]', last_verified_at = now() WHERE id = '${id}';`).join('\n')}
    `);
  });
  await bind(EMBED_MODEL);
  // A model becoming configured starts Node's catch-up indexing (src/core/rag/index-backlog.ts): the notes of earlier
  // scenarios get chunks. Searched only once it is done, so what a search finds does not depend on timing.
  await runner.test('catch-up indexing settled', async () => {
    // Done when every backlog row this run had to try is gone or carries one more failed attempt
    // (runIndexBacklog tries each row once per run, deletes it after indexing) and the chunks stopped changing.
    await settle(() => {
      const pending = dbValue(`SELECT count(*) FROM ${SAVED}_backlog s JOIN index_backlog b USING (kind, source_id)
        WHERE s.attempts < 5 AND b.attempts = s.attempts`);
      return pending === '0' ? dbValue('SELECT count(*) || \':\' || coalesce(max(created_at)::text, \'\') FROM embeddings') : null;
    });
  });
  try {
    await body();
  } finally {
    await bind(null);
    await runner.test('restore the seeded chunks', async () => {
      // Search counts its hits after it answered: let those writes land first.
      await new Promise((r) => setTimeout(r, 1000));
      seedSql(`
        UPDATE embeddings e SET embedding = s.embedding, access_count = s.access_count, last_accessed_at = s.last_accessed_at,
          last_verified_at = s.last_verified_at
          FROM ${SAVED} s WHERE s.id = e.id;
        DELETE FROM embeddings WHERE id NOT IN (SELECT id FROM ${SAVED});
        DELETE FROM audit_log WHERE id NOT IN (SELECT id FROM ${SAVED}_audit);
        DELETE FROM cost_log WHERE id NOT IN (SELECT id FROM ${SAVED}_cost);
        DELETE FROM model_config WHERE id = '${EMBED_MODEL_ID}';
        DELETE FROM index_backlog;
        INSERT INTO index_backlog SELECT * FROM ${SAVED}_backlog;
        DROP TABLE ${SAVED}; DROP TABLE ${SAVED}_audit; DROP TABLE ${SAVED}_cost; DROP TABLE ${SAVED}_backlog;
      `);
    });
  }
}
