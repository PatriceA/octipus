/**
 * Artifacts, the hosted artifact pages (`/a`, `/__artifacts__`) and pipelines:
 * the per-group coverage of item 3j-3b-6 (docs/handoffs/e261bee9.md). Every
 * operation of the four groups is called anonymously, then as the admin
 * (fixtures token), as the seeded non-admin `conformance_bob`, and in a seeded
 * shared space where bob is a viewer.
 *
 * Nothing starts work that outlives its request or reaches outside:
 * - data sources carry no URL or tool, so a refresh fails inside the request
 *   (`missing config.url`) and fetches nothing;
 * - no agent refresh runs: `/agent-refresh/run` is called only where Node
 *   refuses it (no instruction, a space, another user);
 * - no pipeline run starts: `POST /pipelines` is called on an unknown session
 *   and bad bodies only, and `/resume` on an unknown checkpoint and a running
 *   row. The pipeline rows the plan/checkpoint/settings routes need are seeded
 *   (one paused, one running without a walker).
 *
 * Runs after agents-recording on the voice-recording stack; last, so no
 * earlier recording changes.
 */

import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync } from 'node:fs';
import { join } from 'node:path';
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import { fixtures } from '../node-reference/scripts/e2e/fixtures.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { scenarioPsql, seedSql } from './db.ts';
import { BOB, BOB_TOKEN } from './notifications-scenario.ts';

type Body = Record<string, unknown>;
type Ok = (status: number, data: Body) => boolean;

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

const UNKNOWN = '7e7e7e7e-7e7e-4e7e-8e7e-7e7e7e7e7e7e';
const UNKNOWN2 = '7f7f7f7f-7f7f-4f7f-8f7f-7f7f7f7f7f7f';
const ART_SPACE = '2a2a2a2a-2a2a-4a2a-8a2a-2a2a2a2a2a2a';
const PIPE_PAUSED = '2b2b2b2b-2b2b-4b2b-8b2b-2b2b2b2b2b2b';
const PIPE_RUNNING = '2c2c2c2c-2c2c-4c2c-8c2c-2c2c2c2c2c2c';
const SLUG = 'conf-art-board';

/** Every operation of the four groups, called anonymously. */
const ALL_OPS: Array<[string, string, unknown?]> = [
  ['GET', `/__artifacts__/a/${SLUG}`],
  ['GET', `/__artifacts__/a/${SLUG}/data/feed`],
  ['GET', `/__artifacts__/a/${SLUG}/embed`],
  ['GET', `/__artifacts__/a/${SLUG}/export/csv`],
  ['GET', `/a/${SLUG}`],
  ['GET', `/a/${SLUG}/data/feed`],
  ['GET', `/a/${SLUG}/embed`],
  ['GET', `/a/${SLUG}/export/csv`],
  ['GET', '/api/artifacts'],
  ['POST', '/api/artifacts', { slug: 'x', title: 'x', type: 'html' }],
  ['GET', '/api/artifacts/_meta'],
  ['GET', `/api/artifacts/spec/${SLUG}`],
  ['DELETE', `/api/artifacts/${UNKNOWN}`],
  ['GET', `/api/artifacts/${UNKNOWN}`],
  ['PUT', `/api/artifacts/${UNKNOWN}`, { title: 'x' }],
  ['GET', `/api/artifacts/${UNKNOWN}/agent-refresh`],
  ['PUT', `/api/artifacts/${UNKNOWN}/agent-refresh`, { instruction: 'x' }],
  ['POST', `/api/artifacts/${UNKNOWN}/agent-refresh/run`],
  ['GET', `/api/artifacts/${UNKNOWN}/data-sources`],
  ['POST', `/api/artifacts/${UNKNOWN}/data-sources`, { name: 'x', kind: 'rss' }],
  ['DELETE', `/api/artifacts/${UNKNOWN}/data-sources/${UNKNOWN2}`],
  ['GET', `/api/artifacts/${UNKNOWN}/data/feed`],
  ['GET', `/api/artifacts/${UNKNOWN}/feed.rss`],
  ['POST', `/api/artifacts/${UNKNOWN}/refresh`],
  ['GET', `/api/artifacts/${UNKNOWN}/share-links`],
  ['POST', `/api/artifacts/${UNKNOWN}/share-links`, {}],
  ['DELETE', `/api/artifacts/${UNKNOWN}/share-links/${UNKNOWN2}`],
  ['GET', `/api/artifacts/${UNKNOWN}/versions`],
  ['POST', `/api/artifacts/${UNKNOWN}/versions/${UNKNOWN2}/restore`],
  ['GET', '/api/pipelines'],
  ['POST', '/api/pipelines', { templateName: 'Bug Fix', description: 'x' }],
  ['GET', '/api/pipelines/templates'],
  ['POST', '/api/pipelines/templates', { name: 'x' }],
  ['POST', '/api/pipelines/templates/import', { recipe: '{}' }],
  ['DELETE', `/api/pipelines/templates/${UNKNOWN}`],
  ['PUT', `/api/pipelines/templates/${UNKNOWN}`, { name: 'x' }],
  ['GET', `/api/pipelines/templates/${UNKNOWN}/export`],
  ['GET', '/api/pipelines/types'],
  ['GET', `/api/pipelines/${UNKNOWN}`],
  ['POST', `/api/pipelines/${UNKNOWN}/approve/stage-1`],
  ['GET', `/api/pipelines/${UNKNOWN}/checkpoints`],
  ['PATCH', `/api/pipelines/${UNKNOWN}/checkpoints/1`, { previousOutput: 'x' }],
  ['POST', `/api/pipelines/${UNKNOWN}/pause`],
  ['PUT', `/api/pipelines/${UNKNOWN}/permission-profile`, { profile: {}, confirmed: true }],
  ['GET', `/api/pipelines/${UNKNOWN}/plan`],
  ['POST', `/api/pipelines/${UNKNOWN}/plan`, { items: [] }],
  ['DELETE', `/api/pipelines/${UNKNOWN}/plan/${UNKNOWN2}`],
  ['PATCH', `/api/pipelines/${UNKNOWN}/plan/${UNKNOWN2}`, {}],
  ['POST', `/api/pipelines/${UNKNOWN}/resume`, {}],
  ['PATCH', `/api/pipelines/${UNKNOWN}/settings`, { maxParallelItems: 2 }],
  ['POST', `/api/pipelines/${UNKNOWN}/stop`],
];

/** The viewer token an embed page carries (`<meta name="octipus-artifact-token">`). */
function viewerToken(html: string): string {
  return /name="octipus-artifact-token" content="([^"]+)"/.exec(html)?.[1] ?? '';
}

export async function testArtifactsRecording(runner: TestRunner, _client: APIClient): Promise<void> {
  const base = (process.env.API_URL ?? '').replace(/\/api\/?$/, '');
  const send = async (method: string, path: string, body?: unknown, token: string | null = fixtures.authToken, headers: Record<string, string> = {}) => {
    const res = await fetch(`${base}${path}`, {
      method,
      redirect: 'manual',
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
  const take = async (name: string, method: string, path: string, body: unknown, ok: Ok, token: string | null = fixtures.authToken, headers: Record<string, string> = {}) => {
    let out: Body = {};
    await runner.test(name, async () => {
      const { status, data } = await send(method, path, body, token, headers);
      check(ok(status, data), `${method} ${path}: ${status} ${JSON.stringify(data)}`);
      out = data;
    });
    return out;
  };
  const step = async (name: string, method: string, path: string, body?: unknown, ok: Ok = () => true, token: string | null = fixtures.authToken, headers: Record<string, string> = {}) => {
    await take(name, method, path, body, ok, token, headers);
  };
  const bob = (name: string, method: string, path: string, body?: unknown, ok?: Ok, headers?: Record<string, string>) =>
    step(`bob: ${name}`, method, path, body, ok, BOB_TOKEN, headers);
  const is = (code: number): Ok => (s) => s === code;
  const below500: Ok = (s) => s < 500;
  const inSpace = { 'X-Octipus-Workspace': ART_SPACE };
  const A = '/api/artifacts';
  const P = '/api/pipelines';

  // ── anonymous: every operation ──
  for (const [method, path, body] of ALL_OPS) await step(`anonymous: ${method} ${path}`, method, path, body, () => true, null);

  await step('POST /modules/enable artifacts', 'POST', '/api/modules/enable', { ids: ['artifacts'] }, is(200));
  await runner.test('seed a shared space where bob is a viewer', async () => {
    seedSql(`
      INSERT INTO workspaces (id, slug, name, files_dir, kind) VALUES ('${ART_SPACE}', 'conf-art', 'Conf Art', 'conf-art', 'shared');
      INSERT INTO workspace_members (workspace_id, user_id, role)
        SELECT '${ART_SPACE}', id, 'owner' FROM users WHERE username = 'conformance_voice_admin';
      INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('${ART_SPACE}', '${BOB}', 'viewer');
    `);
  });

  // ── artifacts: create ──
  await step('GET /artifacts/_meta', 'GET', `${A}/_meta`, undefined, is(200));
  await bob('GET /artifacts/_meta', 'GET', `${A}/_meta`, undefined, is(200));
  await step('POST /artifacts invalid slug', 'POST', A, { slug: 'Bad Slug', title: 'x', type: 'html' }, is(400));
  await step('POST /artifacts bad type', 'POST', A, { slug: 'conf-bad', title: 'x', type: 'chart' });
  await step('POST /artifacts no title', 'POST', A, { slug: 'conf-bad', type: 'html' });
  const board = await take('POST /artifacts board', 'POST', A, {
    slug: SLUG, title: 'Conf <Board>', type: 'dashboard', htmlTemplate: '<h1>{{title}}</h1><p>{{data.feed}}</p>', css: 'h1{color:red}',
  }, is(201));
  const boardId = ((board.artifact as Body | undefined)?.id as string | undefined) ?? UNKNOWN;
  await step('POST /artifacts same slug', 'POST', A, { slug: SLUG, title: 'Again', type: 'html' });
  const pub = await take('POST /artifacts public', 'POST', A, { slug: 'conf-art-public', title: 'Conf public', type: 'table', visibility: 'public' }, is(201));
  const pubId = ((pub.artifact as Body | undefined)?.id as string | undefined) ?? UNKNOWN;
  await step('POST /artifacts public taken elsewhere', 'POST', A, { slug: 'conf-art-public', title: 'Again', type: 'table', visibility: 'public' });
  const priv = await take('POST /artifacts private', 'POST', A, { slug: 'conf-art-private', title: 'Conf private', type: 'news', visibility: 'private', createdByAgentId: 'conf-agent' }, is(201));
  const privId = ((priv.artifact as Body | undefined)?.id as string | undefined) ?? UNKNOWN;
  const space = await take('POST /artifacts in a space', 'POST', A, { slug: 'conf-art-space', title: 'Conf space', type: 'rss', htmlTemplate: '<p>space</p>' }, is(201), fixtures.authToken, inSpace);
  const spaceId = ((space.artifact as Body | undefined)?.id as string | undefined) ?? UNKNOWN;
  await bob('POST /artifacts in a space as viewer', 'POST', A, { slug: 'conf-art-bob', title: 'Bob', type: 'html' }, undefined, inSpace);
  await bob('POST /artifacts own workspace public slug taken', 'POST', A, { slug: 'conf-art-public', title: 'Bob', type: 'html', visibility: 'public' });

  // ── artifacts: read ──
  await step('GET /artifacts', 'GET', A, undefined, is(200));
  await step('GET /artifacts in a space', 'GET', A, undefined, is(200), fixtures.authToken, inSpace);
  await bob('GET /artifacts', 'GET', A, undefined, is(200));
  await bob('GET /artifacts in a space', 'GET', A, undefined, is(200), inSpace);
  for (const [label, id] of [['board', boardId], ['private', privId], ['unknown', UNKNOWN], ['not a uuid', 'not-a-uuid']] as const) {
    await step(`GET /artifacts/:id ${label}`, 'GET', `${A}/${id}`);
    await step(`GET /artifacts/:id/versions ${label}`, 'GET', `${A}/${id}/versions`);
    await step(`GET /artifacts/:id/data-sources ${label}`, 'GET', `${A}/${id}/data-sources`);
    await step(`GET /artifacts/:id/share-links ${label}`, 'GET', `${A}/${id}/share-links`);
    await step(`GET /artifacts/:id/feed.rss ${label}`, 'GET', `${A}/${id}/feed.rss`);
    await step(`GET /artifacts/:id/agent-refresh ${label}`, 'GET', `${A}/${id}/agent-refresh`);
    await bob(`GET /artifacts/:id ${label}`, 'GET', `${A}/${id}`);
  }
  await step('GET /artifacts/:id space from personal', 'GET', `${A}/${spaceId}`);
  await step('GET /artifacts/:id space', 'GET', `${A}/${spaceId}`, undefined, is(200), fixtures.authToken, inSpace);
  await bob('GET /artifacts/:id space as viewer', 'GET', `${A}/${spaceId}`, undefined, is(200), inSpace);
  await bob('GET /artifacts/:id/agent-refresh space as viewer', 'GET', `${A}/${spaceId}/agent-refresh`, undefined, undefined, inSpace);
  for (const key of [SLUG, boardId, 'conf-art-private', 'conf-no-such-art', UNKNOWN]) {
    await step(`GET /artifacts/spec/${key}`, 'GET', `${A}/spec/${key}`);
  }
  await bob('GET /artifacts/spec board', 'GET', `${A}/spec/${SLUG}`);

  // ── artifacts: update + versions ──
  await step('PUT /artifacts/:id bad origin', 'PUT', `${A}/${boardId}`, { allowedEmbedOrigins: ['https://ok.example', 'ftp://bad'] }, is(400));
  await step('PUT /artifacts/:id bad visibility', 'PUT', `${A}/${boardId}`, { visibility: 'everyone' });
  await step('PUT /artifacts/:id meta', 'PUT', `${A}/${boardId}`, { title: 'Conf board', allowedEmbedOrigins: ['https://*.example.com', 'https://ok.example:8443'] }, is(200));
  await step('PUT /artifacts/:id css only', 'PUT', `${A}/${boardId}`, { css: 'h1{color:blue}', changeSummary: 'blue' }, is(200));
  await step('PUT /artifacts/:id template', 'PUT', `${A}/${boardId}`, { htmlTemplate: '<h1>{{title}}</h1><ul>{{#each data.feed.items}}<li>{{title}}</li>{{/each}}</ul>' }, is(200));
  await step('PUT /artifacts/:id credential template', 'PUT', `${A}/${boardId}`, { htmlTemplate: '<p>{{secret:conf}}</p>' });
  await step('PUT /artifacts/:id empty body', 'PUT', `${A}/${boardId}`, {}, is(200));
  await step('PUT /artifacts/:id private to public', 'PUT', `${A}/${privId}`, { visibility: 'public' }, is(200));
  await bob('PUT /artifacts/:id board', 'PUT', `${A}/${boardId}`, { title: 'Bob was here' });
  await bob('PUT /artifacts/:id space as viewer', 'PUT', `${A}/${spaceId}`, { title: 'Bob was here' }, undefined, inSpace);
  const versions = await take('GET /artifacts/:id/versions board', 'GET', `${A}/${boardId}/versions`, undefined, is(200));
  const list = (versions.versions as Body[] | undefined) ?? [];
  const firstVersion = (list[list.length - 1]?.id as string | undefined) ?? UNKNOWN;
  await step('POST /artifacts/:id/versions/:versionId/restore first', 'POST', `${A}/${boardId}/versions/${firstVersion}/restore`, undefined, is(200));
  await step('POST /artifacts/:id/versions/:versionId/restore unknown', 'POST', `${A}/${boardId}/versions/${UNKNOWN}/restore`, undefined, is(404));
  await step('POST /artifacts/:id/versions/:versionId/restore other artifact', 'POST', `${A}/${spaceId}/versions/${firstVersion}/restore`, undefined, undefined, fixtures.authToken, inSpace);
  await bob('POST /artifacts/:id/versions/:versionId/restore board', 'POST', `${A}/${boardId}/versions/${firstVersion}/restore`);
  await step('GET /artifacts/:id/versions board after restore', 'GET', `${A}/${boardId}/versions`, undefined, is(200));

  // ── artifacts: data sources, refresh, data, feed ──
  await step('POST /artifacts/:id/data-sources bad kind', 'POST', `${A}/${boardId}/data-sources`, { name: 'x', kind: 'ftp' });
  await step('POST /artifacts/:id/data-sources no name', 'POST', `${A}/${boardId}/data-sources`, { kind: 'rss' });
  const feed = await take('POST /artifacts/:id/data-sources rss', 'POST', `${A}/${boardId}/data-sources`, { name: 'feed', kind: 'rss', config: { note: 'no url' } }, is(201));
  const api = await take('POST /artifacts/:id/data-sources http', 'POST', `${A}/${boardId}/data-sources`, { name: 'api', kind: 'http', refreshSeconds: 60 }, is(201));
  await step('POST /artifacts/:id/data-sources tool', 'POST', `${A}/${boardId}/data-sources`, { name: 'tool', kind: 'tool', config: {} }, is(201));
  await step('POST /artifacts/:id/data-sources tool in a space', 'POST', `${A}/${spaceId}/data-sources`, { name: 'tool', kind: 'tool' }, is(400), fixtures.authToken, inSpace);
  await step('POST /artifacts/:id/data-sources mcp in a space', 'POST', `${A}/${spaceId}/data-sources`, { name: 'mcp', kind: 'mcp' }, is(400), fixtures.authToken, inSpace);
  await step('POST /artifacts/:id/data-sources skill_query in a space', 'POST', `${A}/${spaceId}/data-sources`, { name: 'skill', kind: 'skill_query', config: { skill: 's' } }, is(201), fixtures.authToken, inSpace);
  await bob('POST /artifacts/:id/data-sources space as viewer', 'POST', `${A}/${spaceId}/data-sources`, { name: 'x', kind: 'rss' }, undefined, inSpace);
  await step('GET /artifacts/:id/data-sources board', 'GET', `${A}/${boardId}/data-sources`, undefined, is(200));
  await step('GET /artifacts/:id/data/:sourceName before refresh', 'GET', `${A}/${boardId}/data/feed`, undefined, is(200));
  await step('GET /artifacts/:id/data/:sourceName unknown', 'GET', `${A}/${boardId}/data/conf-none`, undefined, is(404));
  await step('POST /artifacts/:id/refresh board', 'POST', `${A}/${boardId}/refresh`, undefined, is(200));
  await step('POST /artifacts/:id/refresh space', 'POST', `${A}/${spaceId}/refresh`, undefined, is(200), fixtures.authToken, inSpace);
  await bob('POST /artifacts/:id/refresh space as viewer', 'POST', `${A}/${spaceId}/refresh`, undefined, undefined, inSpace);
  await step('GET /artifacts/:id/data-sources board after refresh', 'GET', `${A}/${boardId}/data-sources`, undefined, is(200));
  await step('GET /artifacts/:id/data/:sourceName after refresh', 'GET', `${A}/${boardId}/data/feed`, undefined, is(200));
  await bob('GET /artifacts/:id/data/:sourceName board', 'GET', `${A}/${boardId}/data/feed`);
  await runner.test('seed an rss snapshot for the feed and the data reads', async () => {
    seedSql(`
      INSERT INTO artifact_data_snapshots (source_id, payload_json, captured_at)
        VALUES ('${(feed.source as Body | undefined)?.id ?? UNKNOWN}',
          '{"items":[{"title":"One & <two>","link":"https://example.com/1","pubDate":"2099-01-01T00:00:00Z","summary":"s1"},{"title":"Dup","link":"https://example.com/1"},{"title":"Three","link":"https://example.com/3"}]}',
          '2099-01-01T00:00:00Z');
    `);
  });
  await step('GET /artifacts/:id/data/:sourceName seeded', 'GET', `${A}/${boardId}/data/feed`, undefined, is(200));
  await step('GET /artifacts/:id/feed.rss board', 'GET', `${A}/${boardId}/feed.rss`, undefined, is(200));
  await step('GET /artifacts/:id/spec board with sources', 'GET', `${A}/spec/${SLUG}`, undefined, is(200));
  await step('DELETE /artifacts/:id/data-sources/:sourceId unknown', 'DELETE', `${A}/${boardId}/data-sources/${UNKNOWN}`, undefined, is(404));
  await step('DELETE /artifacts/:id/data-sources/:sourceId other artifact', 'DELETE', `${A}/${pubId}/data-sources/${(api.source as Body | undefined)?.id ?? UNKNOWN}`, undefined, is(404));
  await bob('DELETE /artifacts/:id/data-sources/:sourceId board', 'DELETE', `${A}/${boardId}/data-sources/${(api.source as Body | undefined)?.id ?? UNKNOWN}`);
  await step('DELETE /artifacts/:id/data-sources/:sourceId http', 'DELETE', `${A}/${boardId}/data-sources/${(api.source as Body | undefined)?.id ?? UNKNOWN}`, undefined, is(200));

  // ── artifacts: agent refresh (no run starts) ──
  const ar = `${A}/${boardId}/agent-refresh`;
  await step('POST /artifacts/:id/agent-refresh/run no instruction', 'POST', `${ar}/run`, undefined, is(400));
  await step('PUT /artifacts/:id/agent-refresh interval first', 'PUT', ar, { intervalMinutes: 60 }, is(400));
  await step('PUT /artifacts/:id/agent-refresh bad interval', 'PUT', ar, { instruction: 'Refresh it', intervalMinutes: 1.5 }, is(400));
  await step('PUT /artifacts/:id/agent-refresh blank instruction', 'PUT', ar, { instruction: '   ' }, is(400));
  await step('PUT /artifacts/:id/agent-refresh long instruction', 'PUT', ar, { instruction: 'x'.repeat(4001) }, is(400));
  await step('PUT /artifacts/:id/agent-refresh bad body', 'PUT', ar, { intervalMinutes: 'often' });
  await step('PUT /artifacts/:id/agent-refresh instruction', 'PUT', ar, { instruction: '  Refresh the conformance board.  ' }, is(200));
  await step('PUT /artifacts/:id/agent-refresh interval', 'PUT', ar, { intervalMinutes: 120 }, is(200));
  await step('PUT /artifacts/:id/agent-refresh same interval', 'PUT', ar, { intervalMinutes: 120 }, is(200));
  await step('PUT /artifacts/:id/agent-refresh manual', 'PUT', ar, { intervalMinutes: null }, is(200));
  await step('GET /artifacts/:id/agent-refresh board', 'GET', ar, undefined, is(200));
  await bob('GET /artifacts/:id/agent-refresh board', 'GET', ar);
  await bob('PUT /artifacts/:id/agent-refresh board', 'PUT', ar, { instruction: 'x' });
  await bob('POST /artifacts/:id/agent-refresh/run board', 'POST', `${ar}/run`);
  await step('PUT /artifacts/:id/agent-refresh space', 'PUT', `${A}/${spaceId}/agent-refresh`, { instruction: 'x' }, is(400), fixtures.authToken, inSpace);
  await step('POST /artifacts/:id/agent-refresh/run space', 'POST', `${A}/${spaceId}/agent-refresh/run`, undefined, is(400), fixtures.authToken, inSpace);
  await bob('PUT /artifacts/:id/agent-refresh space as viewer', 'PUT', `${A}/${spaceId}/agent-refresh`, { instruction: 'x' }, undefined, inSpace);

  // ── artifacts: share links ──
  await step('POST /artifacts/:id/share-links bad body', 'POST', `${A}/${boardId}/share-links`, { ttlSeconds: 'soon' });
  const link = await take('POST /artifacts/:id/share-links', 'POST', `${A}/${boardId}/share-links`, { ttlSeconds: 600, scope: { note: 'conf' } }, is(201));
  const shareToken = (link.token as string | undefined) ?? 'none';
  const linkId = (link.id as string | undefined) ?? UNKNOWN;
  await bob('POST /artifacts/:id/share-links board', 'POST', `${A}/${boardId}/share-links`, {});
  await bob('POST /artifacts/:id/share-links space as viewer', 'POST', `${A}/${spaceId}/share-links`, {}, undefined, inSpace);
  await step('GET /artifacts/:id/share-links board', 'GET', `${A}/${boardId}/share-links`, undefined, is(200));

  // ── hosted pages, both mounts ──
  for (const prefix of ['/a', '/__artifacts__/a']) {
    await step(`GET ${prefix}/:slug`, 'GET', `${prefix}/${SLUG}`, undefined, is(200));
    await step(`GET ${prefix}/:slug/embed`, 'GET', `${prefix}/${SLUG}/embed`, undefined, is(200));
    await step(`GET ${prefix}/:slug anonymous entry`, 'GET', `${prefix}/${SLUG}`, undefined, is(200), null);
    await step(`GET ${prefix}/:slug anonymous retry`, 'GET', `${prefix}/${SLUG}`, undefined, is(404), null, { 'X-Octipus-Artifact-Entry': '1' });
    await step(`GET ${prefix}/:slug/embed anonymous`, 'GET', `${prefix}/${SLUG}/embed`, undefined, is(404), null);
    await step(`GET ${prefix}/:slug share link`, 'GET', `${prefix}/${SLUG}?t=${encodeURIComponent(shareToken)}`, undefined, is(200), null);
    await step(`GET ${prefix}/:slug/embed share link`, 'GET', `${prefix}/${SLUG}/embed?t=${encodeURIComponent(shareToken)}`, undefined, is(200), null);
    await step(`GET ${prefix}/:slug/embed bad share link`, 'GET', `${prefix}/${SLUG}/embed?t=conf-not-a-token`, undefined, is(404), null);
    await step(`GET ${prefix}/:slug public anonymous`, 'GET', `${prefix}/conf-art-public`, undefined, is(200), null);
    await step(`GET ${prefix}/:slug/embed public anonymous`, 'GET', `${prefix}/conf-art-public/embed`, undefined, is(200), null);
    await step(`GET ${prefix}/:slug/embed private made public`, 'GET', `${prefix}/conf-art-private/embed`, undefined, is(200));
    await step(`GET ${prefix}/:slug/embed space`, 'GET', `${prefix}/conf-art-space/embed`, undefined, is(200));
    await step(`GET ${prefix}/:slug unknown`, 'GET', `${prefix}/conf-no-such-art`, undefined, is(404));
    await bob(`GET ${prefix}/:slug board`, 'GET', `${prefix}/${SLUG}`);
    await bob(`GET ${prefix}/:slug/embed space as viewer`, 'GET', `${prefix}/conf-art-space/embed`, undefined, is(200));
    await step(`GET ${prefix}/:slug/export/:exportId unknown`, 'GET', `${prefix}/${SLUG}/export/csv`, undefined, is(404));
    await step(`GET ${prefix}/:slug/export/:exportId anonymous`, 'GET', `${prefix}/${SLUG}/export/csv`, undefined, is(404), null);
    let vt = '';
    await runner.test(`${prefix}: embed token for the data read`, async () => {
      const res = await fetch(`${base}${prefix}/${SLUG}/embed`, { headers: { Connection: 'close', Authorization: `Bearer ${fixtures.authToken}` } });
      vt = viewerToken(await res.text());
      check(vt !== '', 'no viewer token in the embed');
    });
    await step(`GET ${prefix}/:slug/data/:sourceName no token`, 'GET', `${prefix}/${SLUG}/data/feed`, undefined, is(401), null);
    await step(`GET ${prefix}/:slug/data/:sourceName bad token`, 'GET', `${prefix}/${SLUG}/data/feed?vt=a.b.c`, undefined, is(401), null);
    await step(`GET ${prefix}/:slug/data/:sourceName`, 'GET', `${prefix}/${SLUG}/data/feed?vt=${vt}`, undefined, is(200), null);
    await step(`GET ${prefix}/:slug/data/:sourceName unknown source`, 'GET', `${prefix}/${SLUG}/data/conf-none?vt=${vt}`, undefined, is(404), null);
    await step(`GET ${prefix}/:slug/data/:sourceName other slug`, 'GET', `${prefix}/conf-art-public/data/feed?vt=${vt}`, undefined, is(401), null);
  }
  await step('DELETE /artifacts/:id/share-links/:linkId unknown', 'DELETE', `${A}/${boardId}/share-links/${UNKNOWN}`, undefined, is(404));
  await step('DELETE /artifacts/:id/share-links/:linkId other artifact', 'DELETE', `${A}/${pubId}/share-links/${linkId}`, undefined, is(404));
  await bob('DELETE /artifacts/:id/share-links/:linkId board', 'DELETE', `${A}/${boardId}/share-links/${linkId}`);
  await step('DELETE /artifacts/:id/share-links/:linkId', 'DELETE', `${A}/${boardId}/share-links/${linkId}`, undefined, is(200));
  await step('GET /a/:slug/embed revoked share link', 'GET', `/a/${SLUG}/embed?t=${encodeURIComponent(shareToken)}`, undefined, is(404), null);
  await step('GET /artifacts/:id/share-links board after revoke', 'GET', `${A}/${boardId}/share-links`, undefined, is(200));

  // ── artifacts: delete (undo everything) ──
  await bob('DELETE /artifacts/:id board', 'DELETE', `${A}/${boardId}`);
  await bob('DELETE /artifacts/:id space as viewer', 'DELETE', `${A}/${spaceId}`, undefined, undefined, inSpace);
  await step('DELETE /artifacts/:id unknown', 'DELETE', `${A}/${UNKNOWN}`, undefined, is(404));
  for (const [label, id, headers] of [['board', boardId, {}], ['public', pubId, {}], ['private', privId, {}], ['space', spaceId, inSpace]] as const) {
    await step(`DELETE /artifacts/:id ${label}`, 'DELETE', `${A}/${id}`, undefined, is(200), fixtures.authToken, headers);
  }
  await step('GET /artifacts/:id board after delete', 'GET', `${A}/${boardId}`, undefined, is(404));
  await step('GET /a/:slug/embed board after delete', 'GET', `/a/${SLUG}/embed`, undefined, is(404));
  await step('GET /artifacts after delete', 'GET', A, undefined, is(200));

  // ── pipelines: templates ──
  await step('GET /pipelines/types', 'GET', `${P}/types`, undefined, is(200));
  await bob('GET /pipelines/types', 'GET', `${P}/types`, undefined, is(200));
  await bob('GET /pipelines/templates', 'GET', `${P}/templates`, undefined, is(200));
  await step('POST /pipelines/templates bad body', 'POST', `${P}/templates`, { description: 'no name' });
  await step('POST /pipelines/templates bad stage', 'POST', `${P}/templates`, { name: 'Conf bad', steps: [{ name: 'Gate', stageType: 'qa_validation', retryTargetStage: 9 }] });
  await step('POST /pipelines/templates bad parameter', 'POST', `${P}/templates`, {
    name: 'Conf bad params', steps: [{ name: 'Plan', promptTemplate: 'Do {{params.missing}}' }], parameters: [{ key: 'Bad Key', inputType: 'text', requirement: 'required' }],
  });
  const tpl = await take('POST /pipelines/templates', 'POST', `${P}/templates`, {
    name: 'Conf recipe', description: 'Conformance recipe',
    steps: [{ name: 'Research', topic: 'general', toolIds: ['websearch'], requiresApproval: true }, { name: 'Write', description: 'Write it up', skillIds: [], autoSkills: true }],
  }, below500);
  const tplId = (tpl.id as string | undefined) ?? UNKNOWN;
  const bobTpl = await take('bob: POST /pipelines/templates', 'POST', `${P}/templates`, { name: 'Bob recipe', steps: [{ name: 'Only' }] }, below500, BOB_TOKEN);
  const bobTplId = (bobTpl.id as string | undefined) ?? UNKNOWN2;
  await step('GET /pipelines/templates', 'GET', `${P}/templates`, undefined, is(200));
  await step('PUT /pipelines/templates/:id', 'PUT', `${P}/templates/${tplId}`, { name: 'Conf recipe 2', steps: [{ name: 'Research' }, { name: 'Review', stageType: 'qa_validation', maxRetries: 2 }] }, below500);
  await step('PUT /pipelines/templates/:id bad stage', 'PUT', `${P}/templates/${tplId}`, { name: 'x', steps: [{ name: 'Gate', stageType: 'qa_validation', retryTargetStage: 9 }] });
  await step('PUT /pipelines/templates/:id bob\'s', 'PUT', `${P}/templates/${bobTplId}`, { name: 'Taken' });
  await bob('PUT /pipelines/templates/:id admin\'s', 'PUT', `${P}/templates/${tplId}`, { name: 'Taken' });
  const exported = await take('GET /pipelines/templates/:id/export', 'GET', `${P}/templates/${tplId}/export`, undefined, below500);
  await step('GET /pipelines/templates/:id/export unknown', 'GET', `${P}/templates/${UNKNOWN}/export`, undefined, is(404));
  await bob('GET /pipelines/templates/:id/export admin\'s', 'GET', `${P}/templates/${tplId}/export`);
  await step('POST /pipelines/templates/import garbage', 'POST', `${P}/templates/import`, { recipe: 'not json' }, is(400));
  await step('POST /pipelines/templates/import wrong shape', 'POST', `${P}/templates/import`, { recipe: '{"format":"other"}' }, is(400));
  const imported = await take('POST /pipelines/templates/import', 'POST', `${P}/templates/import`, { recipe: (exported.recipe as string | undefined) ?? '{}' }, below500);
  await bob('POST /pipelines/templates/import', 'POST', `${P}/templates/import`, { recipe: (exported.recipe as string | undefined) ?? '{}' });
  await step('GET /pipelines/types after import', 'GET', `${P}/types`, undefined, is(200));
  await step('DELETE /pipelines/templates/:id bob\'s', 'DELETE', `${P}/templates/${bobTplId}`);
  for (const [label, id] of [['imported', (imported.id as string | undefined) ?? UNKNOWN], ['created', tplId], ['unknown', UNKNOWN]] as const) {
    await step(`DELETE /pipelines/templates/:id ${label}`, 'DELETE', `${P}/templates/${id}`);
  }
  await bob('DELETE /pipelines/templates/:id own', 'DELETE', `${P}/templates/${bobTplId}`);

  // ── pipelines: create refusals (no run starts) ──
  await step('POST /pipelines no description', 'POST', P, { templateName: 'Bug Fix' });
  await step('POST /pipelines empty template', 'POST', P, { templateName: '', description: 'x' });
  await step('POST /pipelines unknown session', 'POST', P, { templateName: 'bug fix', description: 'Conf run', sessionId: UNKNOWN }, is(404));
  await bob('POST /pipelines unknown session', 'POST', P, { templateName: 'Bug Fix', description: 'Conf run', sessionId: UNKNOWN });
  await bob('POST /pipelines unknown template', 'POST', P, { templateName: 'conf-none', description: 'Conf run' }, is(400));

  // ── pipelines: seeded rows ──
  const session = await take('POST /sessions for the seeded pipelines', 'POST', '/api/sessions', { channel: 'test' }, below500);
  const sid = (session.id as string | undefined) ?? UNKNOWN;
  await runner.test('seed a paused and a running pipeline with checkpoints', async () => {
    seedSql(`
      INSERT INTO pipelines (id, root_agent_id, session_id, user_id, workspace_id, title, type, description, status, current_node_key, created_at, updated_at)
        SELECT '${PIPE_PAUSED}', 'conf-root', id, user_id, workspace_id, 'Conf paused', 'general', 'Seeded', 'paused', 'n2', '2099-01-01T00:00:00Z', '2099-01-01T00:00:00Z'
        FROM sessions WHERE id = '${sid}';
      INSERT INTO pipelines (id, root_agent_id, session_id, user_id, workspace_id, title, type, status, created_at, updated_at)
        SELECT '${PIPE_RUNNING}', 'conf-root', id, user_id, workspace_id, 'Conf running', 'general', 'running', '2099-01-01T00:00:00Z', '2099-01-01T00:00:00Z'
        FROM sessions WHERE id = '${sid}';
      INSERT INTO pipeline_checkpoints (pipeline_id, node_key, state, created_at) VALUES
        ('${PIPE_PAUSED}', 'n1', '{"previousOutput":"first","visits":{"n1":1}}', '2099-01-01T00:00:00Z'),
        ('${PIPE_PAUSED}', 'n2', '{"previousOutput":"second","visits":{"n1":1,"n2":1}}', '2099-01-01T00:00:01Z'),
        ('${PIPE_RUNNING}', 'n1', '{"previousOutput":"run"}', '2099-01-01T00:00:00Z');
    `);
  });
  await step('GET /pipelines', 'GET', P, undefined, is(200));
  await bob('GET /pipelines', 'GET', P, undefined, is(200));
  for (const [label, id] of [['paused', PIPE_PAUSED], ['running', PIPE_RUNNING], ['unknown', UNKNOWN], ['not a uuid', 'not-a-uuid']] as const) {
    await step(`GET /pipelines/:id ${label}`, 'GET', `${P}/${id}`);
    await step(`GET /pipelines/:id/plan ${label}`, 'GET', `${P}/${id}/plan`);
    await step(`GET /pipelines/:id/checkpoints ${label}`, 'GET', `${P}/${id}/checkpoints`);
    await step(`POST /pipelines/:id/approve/:stageId ${label}`, 'POST', `${P}/${id}/approve/n1`);
    await bob(`GET /pipelines/:id ${label}`, 'GET', `${P}/${id}`);
    await bob(`GET /pipelines/:id/checkpoints ${label}`, 'GET', `${P}/${id}/checkpoints`);
  }
  const added = await take('POST /pipelines/:id/plan', 'POST', `${P}/${PIPE_PAUSED}/plan`, {
    items: [{ title: 'Conf item one', detail: 'First', acceptance: ['  it works  ', ''] }, { title: 'Conf item two' }, { title: 'Conf item three', acceptance: [] }],
  }, is(200));
  const items = (added.added as Body[] | undefined) ?? [];
  const item = (i: number) => (items[i]?.id as string | undefined) ?? UNKNOWN;
  await step('POST /pipelines/:id/plan bad body', 'POST', `${P}/${PIPE_PAUSED}/plan`, { items: [{ detail: 'no title' }] });
  await bob('POST /pipelines/:id/plan admin\'s', 'POST', `${P}/${PIPE_PAUSED}/plan`, { items: [{ title: 'Bob' }] });
  await step('PATCH /pipelines/:id/plan/:itemId', 'PATCH', `${P}/${PIPE_PAUSED}/plan/${item(0)}`, { title: 'Conf item one (edited)', detail: 'Edited', acceptance: ['a', ' b '], ordinal: 5 }, is(200));
  await step('PATCH /pipelines/:id/plan/:itemId lanes', 'PATCH', `${P}/${PIPE_PAUSED}/plan/${item(1)}`, { touches: ['src/conf/**', ' src/conf/** ', 'docs/a.md'], dependsOn: [item(0)], parallel: 'serial' }, is(200));
  await step('PATCH /pipelines/:id/plan/:itemId touches null', 'PATCH', `${P}/${PIPE_PAUSED}/plan/${item(1)}`, { touches: null }, is(200));
  await step('PATCH /pipelines/:id/plan/:itemId self dependency', 'PATCH', `${P}/${PIPE_PAUSED}/plan/${item(0)}`, { dependsOn: [item(0)] });
  await step('PATCH /pipelines/:id/plan/:itemId cycle', 'PATCH', `${P}/${PIPE_PAUSED}/plan/${item(0)}`, { dependsOn: [item(1)] });
  await step('PATCH /pipelines/:id/plan/:itemId unknown dependency', 'PATCH', `${P}/${PIPE_PAUSED}/plan/${item(2)}`, { dependsOn: [UNKNOWN] });
  await step('PATCH /pipelines/:id/plan/:itemId bad touches', 'PATCH', `${P}/${PIPE_PAUSED}/plan/${item(2)}`, { touches: ['../outside'] });
  await step('PATCH /pipelines/:id/plan/:itemId bad status', 'PATCH', `${P}/${PIPE_PAUSED}/plan/${item(2)}`, { status: 'done' });
  await step('PATCH /pipelines/:id/plan/:itemId skipped', 'PATCH', `${P}/${PIPE_PAUSED}/plan/${item(2)}`, { status: 'skipped' }, is(200));
  await step('PATCH /pipelines/:id/plan/:itemId unknown item', 'PATCH', `${P}/${PIPE_PAUSED}/plan/${UNKNOWN}`, { title: 'x' });
  await step('PATCH /pipelines/:id/plan/:itemId other pipeline', 'PATCH', `${P}/${PIPE_RUNNING}/plan/${item(0)}`, { title: 'x' });
  await bob('PATCH /pipelines/:id/plan/:itemId admin\'s', 'PATCH', `${P}/${PIPE_PAUSED}/plan/${item(0)}`, { title: 'x' });
  await step('DELETE /pipelines/:id/plan/:itemId skipped', 'DELETE', `${P}/${PIPE_PAUSED}/plan/${item(2)}`);
  await step('DELETE /pipelines/:id/plan/:itemId unknown', 'DELETE', `${P}/${PIPE_PAUSED}/plan/${UNKNOWN}`);
  await bob('DELETE /pipelines/:id/plan/:itemId admin\'s', 'DELETE', `${P}/${PIPE_PAUSED}/plan/${item(1)}`);
  await step('DELETE /pipelines/:id/plan/:itemId pending', 'DELETE', `${P}/${PIPE_PAUSED}/plan/${item(1)}`, undefined, is(200));
  await step('GET /pipelines/:id/plan paused after edits', 'GET', `${P}/${PIPE_PAUSED}/plan`, undefined, is(200));
  // Lanes need the run's repository on Rust (known issue #32, an accepted deviation: Node raises the count without
  // one and fails the lanes later). The paused run gets a disposable repository in its owner's workspace files for
  // this one raise only, set and removed outside the recording; Node never reads it, and no later response shows it.
  const work = process.env.CONFORMANCE_WORK ?? '';
  const owner = scenarioPsql(['-At', '-F', '/', '-c', `SELECT p.user_id, 'workspaces', w.files_dir FROM pipelines p JOIN workspaces w
    ON w.user_id = p.user_id AND (w.id = p.workspace_id OR (p.workspace_id IS NULL AND w.is_default)) WHERE p.id = '${PIPE_PAUSED}'`]).trim();
  if (!work || !owner) throw new Error('CONFORMANCE_WORK is not set, or the paused run has no owner with a workspace');
  const files = join(work, 'workspace', 'users', owner, 'files');
  mkdirSync(files, { recursive: true });
  const repo = mkdtempSync(join(files, 'conf-lanes-'));
  try {
    execFileSync('git', ['init', '-q', repo], { stdio: 'ignore' });
    seedSql(`UPDATE pipelines SET metadata = coalesce(metadata, '{}'::jsonb) || jsonb_build_object('repoPath', '${repo.replaceAll("'", "''")}') WHERE id = '${PIPE_PAUSED}'`);
    await step('PATCH /pipelines/:id/settings', 'PATCH', `${P}/${PIPE_PAUSED}/settings`, { maxParallelItems: 3 }, is(200));
  } finally {
    seedSql(`UPDATE pipelines SET metadata = metadata - 'repoPath' WHERE id = '${PIPE_PAUSED}'`);
    rmSync(repo, { recursive: true, force: true });
  }
  await step('PATCH /pipelines/:id/settings out of range', 'PATCH', `${P}/${PIPE_PAUSED}/settings`, { maxParallelItems: 33 });
  await step('PATCH /pipelines/:id/settings not an integer', 'PATCH', `${P}/${PIPE_PAUSED}/settings`, { maxParallelItems: 1.5 });
  await bob('PATCH /pipelines/:id/settings admin\'s', 'PATCH', `${P}/${PIPE_PAUSED}/settings`, { maxParallelItems: 2 });
  const cps = await take('GET /pipelines/:id/checkpoints paused', 'GET', `${P}/${PIPE_PAUSED}/checkpoints`, undefined, is(200));
  const seq = String(((cps.checkpoints as Body[] | undefined)?.[0]?.seq as number | undefined) ?? 0);
  await step('PATCH /pipelines/:id/checkpoints/:seq', 'PATCH', `${P}/${PIPE_PAUSED}/checkpoints/${seq}`, { previousOutput: 'edited by conformance' }, is(200));
  await step('PATCH /pipelines/:id/checkpoints/:seq not an integer', 'PATCH', `${P}/${PIPE_PAUSED}/checkpoints/1.5`, { previousOutput: 'x' }, is(400));
  await step('PATCH /pipelines/:id/checkpoints/:seq unknown', 'PATCH', `${P}/${PIPE_PAUSED}/checkpoints/999999`, { previousOutput: 'x' }, is(404));
  await step('PATCH /pipelines/:id/checkpoints/:seq bad body', 'PATCH', `${P}/${PIPE_PAUSED}/checkpoints/${seq}`, {});
  await step('PATCH /pipelines/:id/checkpoints/:seq running', 'PATCH', `${P}/${PIPE_RUNNING}/checkpoints/${seq}`, { previousOutput: 'x' }, is(409));
  await bob('PATCH /pipelines/:id/checkpoints/:seq admin\'s', 'PATCH', `${P}/${PIPE_PAUSED}/checkpoints/${seq}`, { previousOutput: 'x' });
  await step('GET /pipelines/:id/checkpoints paused after edit', 'GET', `${P}/${PIPE_PAUSED}/checkpoints`, undefined, is(200));
  await step('POST /pipelines/:id/resume unknown checkpoint', 'POST', `${P}/${PIPE_PAUSED}/resume`, { fromSeq: 999999 }, is(404));
  await step('POST /pipelines/:id/resume running', 'POST', `${P}/${PIPE_RUNNING}/resume`, {}, is(409));
  await step('POST /pipelines/:id/resume running no body', 'POST', `${P}/${PIPE_RUNNING}/resume`, undefined, is(409));
  await bob('POST /pipelines/:id/resume admin\'s', 'POST', `${P}/${PIPE_PAUSED}/resume`, {});
  await step('PUT /pipelines/:id/permission-profile not confirmed', 'PUT', `${P}/${PIPE_PAUSED}/permission-profile`, { profile: {}, confirmed: false });
  await step('PUT /pipelines/:id/permission-profile invalid', 'PUT', `${P}/${PIPE_PAUSED}/permission-profile`, { profile: { commands: 'all' }, confirmed: true }, is(400));
  await bob('PUT /pipelines/:id/permission-profile admin\'s', 'PUT', `${P}/${PIPE_PAUSED}/permission-profile`, { profile: {}, confirmed: true });
  await step('POST /pipelines/:id/pause paused', 'POST', `${P}/${PIPE_PAUSED}/pause`, undefined, is(200));
  await bob('POST /pipelines/:id/pause admin\'s', 'POST', `${P}/${PIPE_RUNNING}/pause`);
  await bob('POST /pipelines/:id/stop admin\'s', 'POST', `${P}/${PIPE_PAUSED}/stop`);
  await step('POST /pipelines/:id/stop paused', 'POST', `${P}/${PIPE_PAUSED}/stop`, undefined, is(200));
  await step('GET /pipelines/:id paused after stop', 'GET', `${P}/${PIPE_PAUSED}`, undefined, is(200));
}
