/**
 * Records, cases, evaluations, eval, graph, digest, notifications, heartbeat,
 * webhooks, openai-compat, search, context-hooks, hooks,
 * octipus-artifact-client.js and the `/federation` socket: the contract of
 * item 4f-5, step 1. Every operation of the groups is called against Node
 * (notifications is already covered and native: it is only called anonymously
 * here).
 *
 * Users: the voice admin (fixtures token) and the seeded non-admin
 * `conformance_bob` for isolation and admin refusals.
 *
 * Nothing starts work that outlives its request or reaches outside:
 * - no eval or conformance run is started (both run models in the
 *   background): their refusals and the reads are recorded;
 * - `/v1/chat/completions` is recorded on its refusals only (a success runs an
 *   agent turn);
 * - webhook deliveries are recorded on their refusals only (an accepted one
 *   queues an agent run);
 * - `/federation` is recorded refusing a peer while this install does not host.
 *
 * A form link's token is random: the link is created unrecorded and its hash
 * set to that of a fixed token, so the public form routes and the DB snapshot
 * stay deterministic. The away digest's success depends on the clock: it runs
 * unrecorded with an asserted status.
 *
 * Runs after admin-recording on the voice-recording stack; last, so no earlier
 * recording changes.
 */

import { createHash } from 'node:crypto';
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import { fixtures } from '../node-reference/scripts/e2e/fixtures.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { seedSql } from './db.ts';
import { BOB_TOKEN } from './notifications-scenario.ts';
import { unrecorded } from './recorder.ts';

type Body = Record<string, unknown>;
type Ok = (status: number, data: Body) => boolean;

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

const UNKNOWN = '7c7c7c7c-7c7c-4c7c-8c7c-7c7c7c7c7c7c';
const UNKNOWN2 = '7d7d7d7d-7d7d-4d7d-8d7d-7d7d7d7d7d7d';
const FORM_TOKEN = 'conf-form-token-0000000000000001';
const DEAD_TOKEN = 'conf-form-token-0000000000000000';
const WEBHOOK_SECRET = 'conf-webhook-secret-0001';
const GRAPH_A = '7a7a7a7a-0001-4a7a-8a7a-7a7a7a7a7a01';
const GRAPH_B = '7a7a7a7a-0002-4a7a-8a7a-7a7a7a7a7a02';
const GRAPH_C = '7a7a7a7a-0003-4a7a-8a7a-7a7a7a7a7a03';
const LINK_AB = '7b7b7b7b-0001-4b7b-8b7b-7b7b7b7b7b01';
const LINK_BA = '7b7b7b7b-0002-4b7b-8b7b-7b7b7b7b7b02';
const LINK_BC = '7b7b7b7b-0003-4b7b-8b7b-7b7b7b7b7b03';
const LINK_GHOST = '7b7b7b7b-0004-4b7b-8b7b-7b7b7b7b7b04';

/** Every operation of the groups (paths under /api unless absolute in `ROOT_OPS`). */
const ALL_OPS: Array<[string, string, unknown?]> = [
  ['GET', '/record-types'],
  ['POST', '/record-types', { key: 'anon', name: 'Anon', fields: [] }],
  ['GET', `/record-types/${UNKNOWN}`],
  ['PATCH', `/record-types/${UNKNOWN}`, {}],
  ['DELETE', `/record-types/${UNKNOWN}`],
  ['GET', `/record-types/${UNKNOWN}/form-links`],
  ['POST', `/record-types/${UNKNOWN}/form-links`, { title: 'Anon' }],
  ['DELETE', `/record-types/${UNKNOWN}/form-links/${UNKNOWN2}`],
  ['GET', '/records'],
  ['POST', '/records', { type: 'anon', data: {} }],
  ['GET', `/records/${UNKNOWN}`],
  ['PATCH', `/records/${UNKNOWN}`, { data: {} }],
  ['DELETE', `/records/${UNKNOWN}`],
  ['GET', `/forms/${DEAD_TOKEN}`],
  ['POST', `/forms/${DEAD_TOKEN}`, { data: {} }],
  ['GET', '/cases'],
  ['POST', '/cases', { title: 'Anon' }],
  ['GET', `/cases/linked?entityType=record&entityId=${UNKNOWN}`],
  ['GET', `/cases/${UNKNOWN}`],
  ['PATCH', `/cases/${UNKNOWN}`, {}],
  ['DELETE', `/cases/${UNKNOWN}`],
  ['POST', `/cases/${UNKNOWN}/links`, { entityType: 'record', entityId: UNKNOWN2 }],
  ['DELETE', `/cases/${UNKNOWN}/links/${UNKNOWN2}`],
  ['POST', `/cases/${UNKNOWN}/follow-ups`, { title: 'Anon', remindAt: '2099-01-01' }],
  ['GET', '/evaluations/status'],
  ['POST', '/evaluations/conformance/run', {}],
  ['GET', '/evaluations/conformance/runs'],
  ['GET', `/evaluations/conformance/runs/${UNKNOWN}`],
  ['GET', '/evaluations/eval/datasets'],
  ['GET', '/evaluations/eval/evaluators'],
  ['POST', '/evaluations/eval/run', {}],
  ['GET', '/evaluations/eval/runs'],
  ['GET', `/evaluations/eval/runs/${UNKNOWN}`],
  ['GET', '/evaluations/eval/summary'],
  ['GET', '/eval/status'],
  ['GET', '/eval/results'],
  ['GET', '/eval/results/unknown'],
  ['GET', '/eval/compare?ids=a,b'],
  ['POST', '/eval/run', { type: 'unit' }],
  ['GET', '/graph'],
  ['GET', `/graph/canvas?entryType=note&entryId=${UNKNOWN}`],
  ['GET', '/digest/away'],
  ['GET', '/notifications'],
  ['POST', '/notifications/read-all'],
  ['POST', `/notifications/${UNKNOWN}/read`],
  ['GET', '/heartbeat/me'],
  ['PUT', '/heartbeat/me', { enabled: false }],
  ['POST', '/webhooks/conf-no-such-path', { x: 1 }],
  ['POST', `/hooks/incoming/${UNKNOWN}`, { x: 1 }],
  ['GET', '/search?q=conf'],
  ['GET', '/context-hooks'],
  ['POST', '/context-hooks', { name: 'Anon' }],
  ['POST', '/context-hooks/eval', { cases: [{ question: 'q' }] }],
  ['POST', '/context-hooks/eval/sweep', { cases: [{ question: 'q' }] }],
  ['GET', '/context-hooks/stats'],
  ['PATCH', `/context-hooks/${UNKNOWN}`, {}],
  ['DELETE', `/context-hooks/${UNKNOWN}`],
  ['GET', '/hooks'],
  ['POST', '/hooks', { name: 'Anon', trigger: 'schedule', triggerConfig: {}, action: 'notify', actionConfig: {} }],
  ['POST', '/hooks/briefing', {}],
  ['DELETE', '/hooks/briefing'],
  ['GET', '/hooks/executions/all'],
  ['GET', '/hooks/suggestions'],
  ['POST', '/hooks/suggestions/unknown/apply'],
  ['GET', `/hooks/${UNKNOWN}`],
  ['PATCH', `/hooks/${UNKNOWN}`, {}],
  ['DELETE', `/hooks/${UNKNOWN}`],
  ['GET', `/hooks/${UNKNOWN}/executions`],
  ['POST', `/hooks/${UNKNOWN}/test`, {}],
  ['POST', `/hooks/${UNKNOWN}/toggle`, { enabled: true }],
];

/** Operations outside /api. */
const ROOT_OPS: Array<[string, string, unknown?]> = [
  ['GET', '/octipus-artifact-client.js'],
  ['POST', '/v1/chat/completions', { model: 'octipus', messages: [{ role: 'user', content: 'hi' }] }],
];

export async function testRemainingRecording(runner: TestRunner, _client: APIClient): Promise<void> {
  const base = process.env.API_URL ?? '';
  const origin = new URL(base).origin;
  const send = async (method: string, path: string, body?: unknown, token: string | null = fixtures.authToken, headers: Record<string, string> = {}, root = false) => {
    const res = await fetch(`${root ? origin : base}${path}`, {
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
  const step = (name: string, method: string, path: string, body?: unknown, ok?: Ok, token?: string | null, headers?: Record<string, string>, root = false) =>
    runner.test(name, async () => {
      const { status, data } = await send(method, path, body, token === undefined ? fixtures.authToken : token, headers, root);
      if (ok) check(ok(status, data), `${method} ${path}: ${status} ${JSON.stringify(data)}`);
    });
  const bob = (name: string, method: string, path: string, body?: unknown, ok?: Ok) => step(`bob: ${name}`, method, path, body, ok, BOB_TOKEN);
  const take = async (name: string, method: string, path: string, body: unknown, ok: Ok, token: string | null = fixtures.authToken) => {
    let out: Body = {};
    await runner.test(name, async () => {
      const { status, data } = await send(method, path, body, token);
      check(ok(status, data), `${method} ${path}: ${status} ${JSON.stringify(data)}`);
      out = data;
    });
    return out;
  };
  const quiet = async (name: string, method: string, path: string, body: unknown, ok: Ok) => {
    let out: Body = {};
    await runner.test(`unrecorded: ${name}`, () => unrecorded(async () => {
      const { status, data } = await send(method, path, body);
      check(ok(status, data), `${method} ${path}: ${status} ${JSON.stringify(data)}`);
      out = data;
    }));
    return out;
  };
  const is = (code: number): Ok => (s) => s === code;
  const below500: Ok = (s) => s < 500;
  const any: Ok = () => true;

  await step('POST /modules/enable', 'POST', '/modules/enable', { ids: ['business', 'recall', 'artifacts'] }, is(200));
  // Public forms count as credential attempts (20/min/IP): start a fresh window.
  await runner.test('fresh credential rate-limit window', async () => {
    seedSql(`DELETE FROM kv_store WHERE key LIKE 'ratecount:%'`);
  });

  // ── anonymous: every operation ──
  for (const [method, path, body] of ALL_OPS) await step(`anonymous: ${method} ${path}`, method, path, body, any, null);
  for (const [method, path, body] of ROOT_OPS) await step(`anonymous: ${method} ${path}`, method, path, body, any, null, undefined, true);

  // ── records: types ──
  const FIELDS = [
    { key: 'customer', label: 'Customer', type: 'text', required: true },
    { key: 'amount', label: 'Amount', type: 'money' },
    { key: 'state', label: 'State', type: 'select', options: ['new', 'paid'] },
    { key: 'due', label: 'Due', type: 'date' },
  ];
  await step('POST /record-types bad fields', 'POST', '/record-types', { key: 'conf_bad', name: 'Bad', fields: [{ key: 'X', label: '', type: 'nope' }] }, is(400));
  await step('POST /record-types missing name', 'POST', '/record-types', { key: 'conf_bad', fields: [] }, is(422));
  await step('POST /record-types select without options', 'POST', '/record-types', { key: 'conf_bad', name: 'Bad', fields: [{ key: 'a', label: 'A', type: 'select' }] }, is(400));
  const type = await take('POST /record-types', 'POST', '/record-types', { key: 'conf_invoice', name: 'Invoice', description: 'Conformance', fields: FIELDS, titleField: 'customer', defaultProtectionLevel: 2 }, is(200));
  const typeId = (type.id as string | undefined) ?? UNKNOWN;
  await step('POST /record-types duplicate key', 'POST', '/record-types', { key: 'conf_invoice', name: 'Again', fields: [] }, any);
  await step('GET /record-types', 'GET', '/record-types', undefined, is(200));
  await step('GET /record-types/:id', 'GET', `/record-types/${typeId}`, undefined, is(200));
  await step('GET /record-types/:key', 'GET', '/record-types/conf_invoice', undefined, is(200));
  await step('GET /record-types/unknown', 'GET', `/record-types/${UNKNOWN}`, undefined, is(404));
  await step('GET /record-types/not-a-uuid', 'GET', '/record-types/no_such_key', undefined, is(404));
  await step('PATCH /record-types/:id', 'PATCH', `/record-types/${typeId}`, { description: null, name: 'Invoice (conf)' }, is(200));
  await step('PATCH /record-types/:id bad fields', 'PATCH', `/record-types/${typeId}`, { fields: [{ key: 'a', label: 'A', type: 'text' }, { key: 'a', label: 'B', type: 'text' }] }, is(400));
  await step('PATCH /record-types/:id extra field', 'PATCH', `/record-types/${typeId}`, { nope: 1 }, any);
  await step('PATCH /record-types/unknown', 'PATCH', `/record-types/${UNKNOWN}`, { name: 'X' }, is(404));
  await bob('GET /record-types', 'GET', '/record-types', undefined, is(200));
  await bob('GET /record-types/:id', 'GET', `/record-types/${typeId}`, undefined, is(404));
  await bob('PATCH /record-types/:id', 'PATCH', `/record-types/${typeId}`, { name: 'Bob' }, is(404));
  await bob('DELETE /record-types/:id', 'DELETE', `/record-types/${typeId}`, undefined, is(404));
  const spare = await take('POST /record-types (spare)', 'POST', '/record-types', { key: 'conf_spare', name: 'Spare', fields: [] }, is(200));
  await step('DELETE /record-types/:id', 'DELETE', `/record-types/${(spare.id as string | undefined) ?? UNKNOWN}`, undefined, is(200));
  await step('DELETE /record-types/unknown', 'DELETE', `/record-types/${UNKNOWN}`, undefined, is(404));

  // ── records: records ──
  await step('POST /records unknown type', 'POST', '/records', { type: 'conf_nope', data: {} }, any);
  await step('POST /records invalid data', 'POST', '/records', { type: 'conf_invoice', data: { amount: 'lots', state: 'lost', due: '2026-13-01' } }, is(400));
  await step('POST /records missing data', 'POST', '/records', { type: 'conf_invoice' }, is(422));
  const rec = await take('POST /records', 'POST', '/records', { type: 'conf_invoice', data: { customer: 'ACME GmbH', amount: 12.5, state: 'new', due: '2026-12-31' } }, is(200));
  const recId = (rec.id as string | undefined) ?? UNKNOWN;
  await take('POST /records by id, level', 'POST', '/records', { type: typeId, data: { customer: 'Beta AG' }, protectionLevel: 3 }, is(200));
  await step('GET /records', 'GET', '/records', undefined, is(200));
  await step('GET /records?type=key', 'GET', '/records?type=conf_invoice&limit=1', undefined, is(200));
  await step('GET /records?q', 'GET', '/records?q=acme', undefined, is(200));
  await step('GET /records?type=unknown', 'GET', '/records?type=conf_nope', undefined, is(200));
  await step('GET /records/:id', 'GET', `/records/${recId}`, undefined, is(200));
  await step('GET /records/unknown', 'GET', `/records/${UNKNOWN}`, undefined, is(404));
  await step('PATCH /records/:id', 'PATCH', `/records/${recId}`, { data: { customer: 'ACME GmbH', amount: 13, state: 'paid' } }, is(200));
  await step('PATCH /records/:id invalid', 'PATCH', `/records/${recId}`, { data: { customer: '' } }, is(400));
  await step('PATCH /records/unknown', 'PATCH', `/records/${UNKNOWN}`, { data: {} }, is(404));
  await bob('GET /records', 'GET', '/records', undefined, is(200));
  await bob('GET /records/:id', 'GET', `/records/${recId}`, undefined, is(404));
  await bob('PATCH /records/:id', 'PATCH', `/records/${recId}`, { data: { customer: 'Bob' } }, is(404));
  await bob('DELETE /records/:id', 'DELETE', `/records/${recId}`, undefined, is(404));
  await bob('POST /records into admin type', 'POST', '/records', { type: typeId, data: { customer: 'Bob' } }, any);

  // ── records: form links and public forms ──
  await step('GET /record-types/:id/form-links', 'GET', `/record-types/${typeId}/form-links`, undefined, is(200));
  await step('GET /record-types/unknown/form-links', 'GET', `/record-types/${UNKNOWN}/form-links`, undefined, is(404));
  await step('POST form-links blank title', 'POST', `/record-types/${typeId}/form-links`, { title: '   ' }, is(400));
  await step('POST form-links bad expiresAt', 'POST', `/record-types/${typeId}/form-links`, { title: 'Contact', expiresAt: 'soon' }, is(400));
  await step('POST form-links bad maxSubmissions', 'POST', `/record-types/${typeId}/form-links`, { title: 'Contact', maxSubmissions: 0 }, is(422));
  await step('POST form-links unknown type', 'POST', `/record-types/${UNKNOWN}/form-links`, { title: 'Contact' }, is(404));
  await bob('POST form-links on admin type', 'POST', `/record-types/${typeId}/form-links`, { title: 'Bob' }, is(404));
  const link = await quiet('POST form-links', 'POST', `/record-types/${typeId}/form-links`, { title: 'Contact us', intro: 'Tell us', caseKind: 'Inquiry', maxSubmissions: 2 }, is(200));
  const linkId = (link.id as string | undefined) ?? UNKNOWN;
  await runner.test('fix the form link token', async () => {
    const hash = createHash('sha256').update(FORM_TOKEN).digest('hex');
    seedSql(`UPDATE form_links SET token_hash = '${hash}' WHERE id = '${linkId}'`);
  });
  await step('GET /record-types/:id/form-links after', 'GET', `/record-types/${typeId}/form-links`, undefined, is(200));
  await step('GET /forms/:token', 'GET', `/forms/${FORM_TOKEN}`, undefined, is(200), null);
  await step('GET /forms/unknown', 'GET', `/forms/${DEAD_TOKEN}`, undefined, is(404), null);
  await step('GET /forms/short', 'GET', '/forms/short', undefined, is(404), null);
  await step('POST /forms/:token invalid', 'POST', `/forms/${FORM_TOKEN}`, { data: { amount: 'x' } }, is(400), null);
  await step('POST /forms/:token missing data', 'POST', `/forms/${FORM_TOKEN}`, {}, is(422), null);
  await step('POST /forms/:token', 'POST', `/forms/${FORM_TOKEN}`, { data: { customer: 'Form Sender', amount: 1 } }, is(200), null);
  await step('POST /forms/:token second', 'POST', `/forms/${FORM_TOKEN}`, { data: { customer: 'Form Sender 2' } }, is(200), null);
  await step('POST /forms/:token full', 'POST', `/forms/${FORM_TOKEN}`, { data: { customer: 'Form Sender 3' } }, is(404), null);
  await step('GET /forms/:token full', 'GET', `/forms/${FORM_TOKEN}`, undefined, is(404), null);
  await bob('DELETE form-links on admin type', 'DELETE', `/record-types/${typeId}/form-links/${linkId}`, undefined, is(404));
  await step('DELETE /record-types/:id/form-links/:linkId', 'DELETE', `/record-types/${typeId}/form-links/${linkId}`, undefined, is(200));
  await step('DELETE form-links again', 'DELETE', `/record-types/${typeId}/form-links/${linkId}`, undefined, is(404));

  // ── cases ──
  await step('POST /cases blank title', 'POST', '/cases', { title: '  ' }, is(400));
  await step('POST /cases bad status', 'POST', '/cases', { title: 'X', status: 'closed' }, is(422));
  const kase = await take('POST /cases', 'POST', '/cases', { title: 'Conformance case', kind: ' Claim ', status: 'open', summary: 'A case', protectionLevel: 2 }, is(200));
  const caseId = (kase.id as string | undefined) ?? UNKNOWN;
  await take('POST /cases (waiting)', 'POST', '/cases', { title: 'Waiting case', status: 'waiting' }, is(200));
  await step('GET /cases', 'GET', '/cases', undefined, is(200));
  await step('GET /cases?status', 'GET', '/cases?status=waiting', undefined, is(200));
  await step('GET /cases?active&kind&q', 'GET', '/cases?active=true&kind=claim&q=conformance&limit=5', undefined, is(200));
  await step('GET /cases?status bad', 'GET', '/cases?status=closed', undefined, is(422));
  await step('GET /cases/:id', 'GET', `/cases/${caseId}`, undefined, is(200));
  await step('GET /cases/unknown', 'GET', `/cases/${UNKNOWN}`, undefined, is(404));
  await step('PATCH /cases/:id', 'PATCH', `/cases/${caseId}`, { status: 'waiting', kind: null, summary: 'Updated' }, is(200));
  await step('PATCH /cases/:id blank title', 'PATCH', `/cases/${caseId}`, { title: ' ' }, is(400));
  await step('PATCH /cases/unknown', 'PATCH', `/cases/${UNKNOWN}`, { summary: 'x' }, is(404));
  await step('POST /cases/:id/links bad entity type', 'POST', `/cases/${caseId}/links`, { entityType: 'planet', entityId: recId }, is(422));
  await step('POST /cases/:id/links unknown record', 'POST', `/cases/${caseId}/links`, { entityType: 'record', entityId: UNKNOWN }, is(400));
  const caseLink = await take('POST /cases/:id/links', 'POST', `/cases/${caseId}/links`, { entityType: 'record', entityId: recId, role: 'evidence' }, is(200));
  await step('POST /cases/:id/links twice', 'POST', `/cases/${caseId}/links`, { entityType: 'record', entityId: recId }, any);
  await step('POST /cases/unknown/links', 'POST', `/cases/${UNKNOWN}/links`, { entityType: 'record', entityId: recId }, is(404));
  await step('GET /cases/linked', 'GET', `/cases/linked?entityType=record&entityId=${recId}`, undefined, is(200));
  await step('GET /cases/linked bad type', 'GET', `/cases/linked?entityType=planet&entityId=${recId}`, undefined, is(422));
  await step('GET /records/:id with case', 'GET', `/records/${recId}`, undefined, is(200));
  await step('POST /cases/:id/follow-ups bad date', 'POST', `/cases/${caseId}/follow-ups`, { title: 'Call back', remindAt: 'someday' }, is(400));
  await step('POST /cases/:id/follow-ups', 'POST', `/cases/${caseId}/follow-ups`, { title: 'Call back', remindAt: '2099-01-02', dueAt: '2099-01-03', notes: 'Ask about the invoice', tz: 'Europe/Berlin' }, is(200));
  await step('POST /cases/unknown/follow-ups', 'POST', `/cases/${UNKNOWN}/follow-ups`, { title: 'X', remindAt: '2099-01-02' }, is(404));
  await step('GET /cases/:id after links', 'GET', `/cases/${caseId}`, undefined, is(200));
  await bob('GET /cases', 'GET', '/cases', undefined, is(200));
  await bob('GET /cases/:id', 'GET', `/cases/${caseId}`, undefined, is(404));
  await bob('PATCH /cases/:id', 'PATCH', `/cases/${caseId}`, { summary: 'Bob' }, is(404));
  await bob('POST /cases/:id/links', 'POST', `/cases/${caseId}/links`, { entityType: 'record', entityId: recId }, any);
  await bob('DELETE /cases/:id/links/:linkId', 'DELETE', `/cases/${caseId}/links/${(caseLink.id as string | undefined) ?? UNKNOWN}`, undefined, is(404));
  await bob('DELETE /cases/:id', 'DELETE', `/cases/${caseId}`, undefined, is(404));
  await step('DELETE /cases/:id/links/:linkId', 'DELETE', `/cases/${caseId}/links/${(caseLink.id as string | undefined) ?? UNKNOWN}`, undefined, is(200));
  await step('DELETE /cases/:id/links/:linkId again', 'DELETE', `/cases/${caseId}/links/${(caseLink.id as string | undefined) ?? UNKNOWN}`, undefined, is(404));
  await step('DELETE /cases/:id', 'DELETE', `/cases/${caseId}`, undefined, is(200));
  await step('DELETE /cases/:id again', 'DELETE', `/cases/${caseId}`, undefined, is(404));
  await step('DELETE /records/:id', 'DELETE', `/records/${recId}`, undefined, is(200));
  await step('DELETE /records/:id again', 'DELETE', `/records/${recId}`, undefined, is(404));
  await step('DELETE /record-types/:id with records', 'DELETE', `/record-types/${typeId}`, undefined, any);

  // ── graph ──
  // Seeded outside the API: a note write queues async indexing and resolves wikilinks later, so API-made notes
  // would leave a timing-dependent index backlog and link order in the snapshot.
  const noteAId = GRAPH_A;
  await runner.test('seed graph notes and links', async () => {
    const note = (id: string, slug: string, title: string, archived = 'NULL') =>
      `INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256, archived_at)
         SELECT '${id}', id, NULL, '${slug}', '${title}', '', encode(sha256(convert_to('', 'UTF8')), 'hex'), ${archived}
           FROM users WHERE username = 'conformance_user';`;
    const link = (id: string, from: string, to: string | null, ref: string, type: string) =>
      `INSERT INTO knowledge_links (id, user_id, workspace_id, from_type, from_id, to_type, to_id, to_ref, link_type, origin, created_at)
         SELECT '${id}', id, NULL, 'note', '${from}', ${to ? `'note', '${to}'` : 'NULL, NULL'}, '${ref}', '${type}', 'wikilink', '2026-01-01T00:00:00Z'
           FROM users WHERE username = 'conformance_user';`;
    seedSql([
      note(GRAPH_A, 'conf-graph-a', 'Conf Graph A'),
      note(GRAPH_B, 'conf-graph-b', 'Conf Graph B'),
      note(GRAPH_C, 'conf-graph-c', 'Conf Graph C (archived)', `'2026-01-02T00:00:00Z'`),
      link(LINK_AB, GRAPH_A, GRAPH_B, 'conf-graph-b', 'references'),
      link(LINK_BA, GRAPH_B, GRAPH_A, 'conf-graph-a', 'mentions'),
      link(LINK_BC, GRAPH_B, GRAPH_C, 'conf-graph-c', 'references'),
      link(LINK_GHOST, GRAPH_A, null, 'conf-graph-missing', 'references'),
    ].join('\n'));
  });
  await step('GET /graph', 'GET', '/graph', undefined, is(200));
  await step('GET /graph neighbourhood', 'GET', `/graph?entryType=note&entryId=${noteAId}&hops=1`, undefined, is(200));
  await step('GET /graph neighbourhood two hops', 'GET', `/graph?entryType=note&entryId=${noteAId}&hops=2`, undefined, is(200));
  await step('GET /graph neighbourhood bad hops', 'GET', `/graph?entryType=note&entryId=${noteAId}&hops=x`, undefined, is(200));
  await step('GET /graph neighbourhood unknown', 'GET', `/graph?entryType=note&entryId=${UNKNOWN}&hops=9`, undefined, is(200));
  await step('GET /graph/canvas', 'GET', `/graph/canvas?entryType=note&entryId=${noteAId}`, undefined, below500);
  await step('GET /graph/canvas hops', 'GET', `/graph/canvas?entryType=note&entryId=${noteAId}&hops=2`, undefined, below500);
  await step('GET /graph/canvas unknown', 'GET', `/graph/canvas?entryType=note&entryId=${UNKNOWN}`, undefined, below500);
  await step('GET /graph/canvas missing entry', 'GET', '/graph/canvas?entryType=note', undefined, is(422));
  await bob('GET /graph', 'GET', '/graph', undefined, is(200));
  await bob('GET /graph neighbourhood of admin note', 'GET', `/graph?entryType=note&entryId=${noteAId}`, undefined, is(200));

  // ── context hooks ──
  await step('GET /context-hooks', 'GET', '/context-hooks', undefined, is(200));
  await step('POST /context-hooks unknown kind', 'POST', '/context-hooks', { name: 'Conf', kind: 'nope' }, is(400));
  await step('POST /context-hooks bad event', 'POST', '/context-hooks', { name: 'Conf', kind: 'recall', events: ['nope'] }, is(400));
  await step('PATCH /context-hooks/builtin unknown', 'PATCH', '/context-hooks/builtin:nope', { enabled: false }, is(404));
  await step('POST /context-hooks bad body', 'POST', '/context-hooks', { name: 'x'.repeat(200) }, is(422));
  const hook = await take('POST /context-hooks', 'POST', '/context-hooks', { name: 'Conf notes', kind: 'notes_index', enabled: false }, is(201));
  const ctxId = (hook.id as string | undefined) ?? UNKNOWN;
  await step('GET /context-hooks after', 'GET', '/context-hooks', undefined, is(200));
  await step('PATCH /context-hooks/:id', 'PATCH', `/context-hooks/${ctxId}`, { enabled: true, name: 'Conf notes 2' }, any);
  await step('PATCH /context-hooks/builtin', 'PATCH', '/context-hooks/builtin:knowledge-recall', { enabled: false }, is(200));
  await step('PATCH /context-hooks/unknown', 'PATCH', `/context-hooks/${UNKNOWN}`, { enabled: false }, any);
  await bob('PATCH /context-hooks/:id', 'PATCH', `/context-hooks/${ctxId}`, { enabled: false }, any);
  await bob('DELETE /context-hooks/:id', 'DELETE', `/context-hooks/${ctxId}`, undefined, is(404));
  await step('GET /context-hooks/stats', 'GET', '/context-hooks/stats', undefined, is(200));
  await step('GET /context-hooks/stats days', 'GET', '/context-hooks/stats?days=500', undefined, is(200));
  await step('GET /context-hooks/stats days too long', 'GET', '/context-hooks/stats?days=12345', undefined, is(422));
  await step('POST /context-hooks/eval', 'POST', '/context-hooks/eval', { cases: [{ question: 'What is the invoice?', expect: ['ACME'] }] }, any);
  await step('POST /context-hooks/eval no cases', 'POST', '/context-hooks/eval', { cases: [] }, is(422));
  await step('POST /context-hooks/eval/sweep', 'POST', '/context-hooks/eval/sweep', { cases: [{ question: 'What is the invoice?' }], thresholds: [0.2, 0.5] }, any);
  await step('POST /context-hooks/eval/sweep bad threshold', 'POST', '/context-hooks/eval/sweep', { cases: [{ question: 'q' }], thresholds: [2] }, is(422));
  await step('DELETE /context-hooks/:id', 'DELETE', `/context-hooks/${ctxId}`, undefined, any);
  await step('DELETE /context-hooks/unknown', 'DELETE', `/context-hooks/${UNKNOWN}`, undefined, is(404));

  // ── evaluations (model conformance + eval runs; none started) ──
  await step('GET /evaluations/status', 'GET', '/evaluations/status', undefined, is(200));
  await step('POST /evaluations/conformance/run unknown model', 'POST', '/evaluations/conformance/run', { models: ['conf-no-such-model'] }, any);
  await step('POST /evaluations/conformance/run bad body', 'POST', '/evaluations/conformance/run', { models: 'all' }, is(422));
  await step('GET /evaluations/conformance/runs', 'GET', '/evaluations/conformance/runs?limit=5', undefined, is(200));
  await step('GET /evaluations/conformance/runs/unknown', 'GET', `/evaluations/conformance/runs/${UNKNOWN}`, undefined, is(404));
  await step('GET /evaluations/eval/datasets', 'GET', '/evaluations/eval/datasets', undefined, is(200));
  await step('GET /evaluations/eval/evaluators', 'GET', '/evaluations/eval/evaluators', undefined, is(200));
  await step('POST /evaluations/eval/run bad body', 'POST', '/evaluations/eval/run', { dataset: 3 }, any);
  await step('POST /evaluations/eval/run unknown dataset', 'POST', '/evaluations/eval/run', { model: 'fake-model', dataset: 'conf-no-such-dataset' }, is(400));
  await bob('POST /evaluations/eval/run', 'POST', '/evaluations/eval/run', { model: 'fake-model', dataset: 'conf-no-such-dataset' }, any);
  await step('GET /evaluations/eval/runs', 'GET', '/evaluations/eval/runs', undefined, is(200));
  await step('GET /evaluations/eval/runs/unknown', 'GET', `/evaluations/eval/runs/${UNKNOWN}`, undefined, is(404));
  await step('GET /evaluations/eval/summary', 'GET', '/evaluations/eval/summary', undefined, is(200));
  await bob('GET /evaluations/status', 'GET', '/evaluations/status', undefined, is(200));
  await bob('GET /evaluations/conformance/runs', 'GET', '/evaluations/conformance/runs', undefined, is(200));

  // ── eval (operator suites; none started) ──
  await bob('GET /eval/status', 'GET', '/eval/status', undefined, is(403));
  await bob('GET /eval/results', 'GET', '/eval/results', undefined, is(403));
  await bob('GET /eval/results/:id', 'GET', '/eval/results/unknown', undefined, is(403));
  await bob('GET /eval/compare', 'GET', '/eval/compare?ids=a,b', undefined, is(403));
  await bob('POST /eval/run', 'POST', '/eval/run', { type: 'unit' }, is(403));
  await step('GET /eval/status', 'GET', '/eval/status', undefined, is(200));
  await step('GET /eval/results/unknown', 'GET', '/eval/results/conf-no-such-result', undefined, is(404));
  await step('GET /eval/results/traversal', 'GET', '/eval/results/..%2Fpackage', undefined, below500);
  await step('GET /eval/compare one id', 'GET', '/eval/compare?ids=a', undefined, is(400));
  await step('GET /eval/compare unknown ids', 'GET', '/eval/compare?ids=conf-a,conf-b', undefined, is(404));
  // Refused before any process starts: an unsafe argument (buildEvalRunArgv).
  await step('POST /eval/run unsafe suite', 'POST', '/eval/run', { suite: 'all; rm -rf /' }, is(400));
  await step('POST /eval/run unsafe model', 'POST', '/eval/run', { model: '--model=$(id)' }, is(400));
  // The results list reads the checkout's eval results directory: asserted, not recorded.
  await quiet('GET /eval/results', 'GET', '/eval/results', undefined, is(200));

  // ── digest ──
  await step('GET /digest/away bad since', 'GET', '/digest/away?since=yesterday', undefined, is(400));
  await step('GET /digest/away long since', 'GET', `/digest/away?since=${'1'.repeat(41)}`, undefined, is(422));
  await quiet('GET /digest/away', 'GET', '/digest/away', undefined, is(200));
  await quiet('GET /digest/away since', 'GET', '/digest/away?since=2026-01-01T00:00:00Z', undefined, is(200));

  // ── heartbeat ──
  await step('GET /heartbeat/me', 'GET', '/heartbeat/me', undefined, is(200));
  await step('PUT /heartbeat/me bad interval', 'PUT', '/heartbeat/me', { intervalMinutes: 1 }, is(400));
  await step('PUT /heartbeat/me bad type', 'PUT', '/heartbeat/me', { enabled: 'yes' }, is(422));
  await step('PUT /heartbeat/me', 'PUT', '/heartbeat/me', { enabled: false, intervalMinutes: 120, watchEmail: false }, is(200));
  await step('PUT /heartbeat/me clear interval', 'PUT', '/heartbeat/me', { intervalMinutes: null }, is(200));
  await step('GET /heartbeat/me after', 'GET', '/heartbeat/me', undefined, is(200));
  await bob('GET /heartbeat/me', 'GET', '/heartbeat/me', undefined, is(200));

  // ── hooks (the operations the e2e suite leaves out) ──
  const notify = await take('POST /hooks notify', 'POST', '/hooks', { name: 'Conf notify', trigger: 'message_received', triggerConfig: {}, action: 'notify', actionConfig: { message: 'Conformance' }, isEnabled: false }, is(200));
  const notifyId = (notify.id as string | undefined) ?? UNKNOWN;
  const wh = await take('POST /hooks webhook with secret', 'POST', '/hooks', { name: 'Conf webhook', trigger: 'webhook', triggerConfig: { webhookPath: 'conf-wh', webhookSecret: WEBHOOK_SECRET }, action: 'notify', actionConfig: { message: 'Webhook' }, isEnabled: true }, is(200));
  const whId = (wh.id as string | undefined) ?? UNKNOWN;
  const open = await take('POST /hooks webhook without secret', 'POST', '/hooks', { name: 'Conf open webhook', trigger: 'webhook', triggerConfig: { webhookPath: 'conf-open' }, action: 'notify', actionConfig: { message: 'Open' }, isEnabled: true }, is(200));
  const beat = await take('POST /hooks heartbeat', 'POST', '/hooks', { name: 'Conf heartbeat', trigger: 'schedule', triggerConfig: { cron: '0 9 * * *' }, action: 'notify', actionConfig: { message: 'Daily' }, isEnabled: false }, below500);
  await step('POST /hooks/:id/test', 'POST', `/hooks/${notifyId}/test`, { message: 'Conformance test' }, is(200));
  await step('POST /hooks/:id/test bad context', 'POST', `/hooks/${notifyId}/test`, { context: 'nope' }, any);
  await step('POST /hooks/unknown/test', 'POST', `/hooks/${UNKNOWN}/test`, {}, any);
  await bob('POST /hooks/:id/test', 'POST', `/hooks/${notifyId}/test`, {}, any);
  await step('GET /hooks/:id/executions', 'GET', `/hooks/${notifyId}/executions`, undefined, is(200));
  await step('GET /hooks/:id/executions limit', 'GET', `/hooks/${notifyId}/executions?limit=1`, undefined, is(200));
  await step('GET /hooks/unknown/executions', 'GET', `/hooks/${UNKNOWN}/executions`, undefined, any);
  await bob('GET /hooks/:id/executions', 'GET', `/hooks/${notifyId}/executions`, undefined, any);
  await step('GET /hooks/executions/all', 'GET', '/hooks/executions/all', undefined, is(200));
  await step('GET /hooks/executions/all limit', 'GET', '/hooks/executions/all?limit=2', undefined, is(200));
  await bob('GET /hooks/executions/all', 'GET', '/hooks/executions/all', undefined, is(200));
  await step('POST /hooks/briefing', 'POST', '/hooks/briefing', { timezone: 'Europe/Berlin', cronExpression: '0 8 * * 1-5' }, is(200));
  await step('POST /hooks/briefing again', 'POST', '/hooks/briefing', {}, is(200));
  await step('POST /hooks/briefing bad body', 'POST', '/hooks/briefing', { timezone: 'x'.repeat(65) }, is(422));
  await step('DELETE /hooks/briefing', 'DELETE', '/hooks/briefing', undefined, is(200));
  await step('DELETE /hooks/briefing again', 'DELETE', '/hooks/briefing', undefined, is(200));
  await step('POST /hooks/suggestions/unknown/apply', 'POST', '/hooks/suggestions/conf-no-such-suggestion/apply', undefined, any);

  // ── webhooks (refusals only: an accepted delivery queues a run) ──
  const raw = JSON.stringify({ event: 'ping' });
  await step('POST /webhooks/unknown', 'POST', '/webhooks/conf-no-such-path', raw, is(404), null);
  await step('POST /webhooks/:path unsigned', 'POST', '/webhooks/conf-wh', raw, any, null);
  await step('POST /webhooks/:path bad signature', 'POST', '/webhooks/conf-wh', raw, any, null, { 'X-Hub-Signature-256': `sha256=${'0'.repeat(64)}` });
  await step('POST /webhooks/:path no secret', 'POST', '/webhooks/conf-open', raw, any, null);
  await step('POST /hooks/incoming/unknown', 'POST', `/hooks/incoming/${UNKNOWN}`, raw, is(404), null);
  await step('POST /hooks/incoming/:id not a webhook', 'POST', `/hooks/incoming/${notifyId}`, raw, any, null);
  await step('POST /hooks/incoming/:id disabled', 'POST', `/hooks/incoming/${(beat.id as string | undefined) ?? UNKNOWN}`, raw, any, null);
  await step('POST /hooks/incoming/:id no secret', 'POST', `/hooks/incoming/${(open.id as string | undefined) ?? UNKNOWN}`, raw, is(401), null);
  await step('POST /hooks/incoming/:id wrong secret', 'POST', `/hooks/incoming/${whId}`, raw, is(401), null, { 'X-Webhook-Secret': 'wrong' });
  await step('POST /hooks/incoming/:id wrong bearer', 'POST', `/hooks/incoming/${whId}`, raw, is(401), 'wrong');
  for (const id of [notifyId, whId, (open.id as string | undefined) ?? UNKNOWN, (beat.id as string | undefined) ?? UNKNOWN]) {
    await step('DELETE /hooks/:id (cleanup)', 'DELETE', `/hooks/${id}`, undefined, any);
  }

  // ── openai-compat (refusals only: a success runs an agent turn) ──
  await step('POST /v1/chat/completions no messages', 'POST', '/v1/chat/completions', { model: 'octipus', messages: [] }, any, undefined, undefined, true);
  await step('POST /v1/chat/completions bad body', 'POST', '/v1/chat/completions', { model: 'octipus' }, any, undefined, undefined, true);

  // ── search ──
  await step('GET /search short', 'GET', '/search?q=a', undefined, is(200));
  await step('GET /search', 'GET', '/search?q=conf&limit=5', undefined, is(200));
  await step('GET /search missing q', 'GET', '/search', undefined, is(422));
  await bob('GET /search', 'GET', '/search?q=conf', undefined, is(200));

  // ── the artifact SDK script ──
  await step('GET /octipus-artifact-client.js', 'GET', '/octipus-artifact-client.js', undefined, below500, null, undefined, true);

  // ── /federation: a peer while this install does not host ──
  await runner.test('/federation refuses a peer while not hosting', async () => {
    const ws = new WebSocket(`${origin.replace(/^http/, 'ws')}/federation`);
    const code = await new Promise<number>((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error('no close within 5 s')), 5_000);
      ws.addEventListener('close', (ev) => { clearTimeout(timer); resolve(ev.code); });
      ws.addEventListener('error', () => undefined);
    });
    check(code === 4403 || code === 1006, `close code ${code}`);
  });
}
