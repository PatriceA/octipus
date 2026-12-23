/**
 * Chat, sessions, agents, swarm, gateway, roles, tools and topics: the
 * per-group coverage of item 3j-3b-5 (docs/handoffs/7da3a509.md). Every
 * operation of the eight groups is called anonymously; the operations no
 * earlier scenario calls are also called as the voice admin (fixtures token)
 * and as the seeded non-admin `conformance_bob`, on their refusals and on the
 * success paths that finish inside their request.
 *
 * Nothing starts work that outlives its request or reaches outside:
 * - no chat turn, agent spawn or learning check runs (a chat turn and a
 *   spawn run the model; a learning check queues a background model run):
 *   their refusals are recorded;
 * - the gateway status routes (live connection timings) are covered by
 *   `gateway` already and are only called anonymously here;
 * - every role, topic and session-model change is undone before the end.
 *
 * Runs after remaining-recording on the voice-recording stack; last, so no
 * earlier recording changes.
 */

import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import { fixtures } from '../node-reference/scripts/e2e/fixtures.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { BOB_TOKEN } from './notifications-scenario.ts';

type Body = Record<string, unknown>;
type Ok = (status: number, data: Body) => boolean;

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

const UNKNOWN = '7e7e7e7e-7e7e-4e7e-8e7e-7e7e7e7e7e7e';
const UNKNOWN2 = '7f7f7f7f-7f7f-4f7f-8f7f-7f7f7f7f7f7f';
const ROLE = 'conf-role';

/** Every operation of the eight groups, called anonymously. */
const ALL_OPS: Array<[string, string, unknown?]> = [
  ['POST', '/chat', { message: 'hi' }],
  ['GET', '/chat/approvals/pending'],
  ['POST', '/chat/approve', { requestId: UNKNOWN, approved: true }],
  ['GET', '/chat/commands'],
  ['GET', '/sessions'],
  ['POST', '/sessions', { channel: 'test' }],
  ['GET', '/sessions/desk'],
  ['GET', '/sessions/stats/active'],
  ['DELETE', `/sessions/${UNKNOWN}`],
  ['GET', `/sessions/${UNKNOWN}`],
  ['PATCH', `/sessions/${UNKNOWN}`, { title: 'x' }],
  ['POST', `/sessions/${UNKNOWN}/attachments`, {}],
  ['GET', `/sessions/${UNKNOWN}/changes`],
  ['GET', `/sessions/${UNKNOWN}/changes/diff?path=a.txt`],
  ['POST', `/sessions/${UNKNOWN}/complete`, {}],
  ['GET', `/sessions/${UNKNOWN}/context`],
  ['GET', `/sessions/${UNKNOWN}/distill-nudge`],
  ['POST', `/sessions/${UNKNOWN}/distill-nudge/${UNKNOWN2}`, { decision: 'dismiss' }],
  ['GET', `/sessions/${UNKNOWN}/execution-environment`],
  ['PUT', `/sessions/${UNKNOWN}/execution-environment`, { environmentId: null }],
  ['GET', `/sessions/${UNKNOWN}/files?path=a.txt`],
  ['PUT', `/sessions/${UNKNOWN}/files?path=a.txt`, { content: 'x' }],
  ['GET', `/sessions/${UNKNOWN}/inline-ui/blk`],
  ['POST', `/sessions/${UNKNOWN}/inline-ui/blk/promote`, { title: 't', slug: 's' }],
  ['GET', `/sessions/${UNKNOWN}/learning`],
  ['POST', `/sessions/${UNKNOWN}/learning`],
  ['GET', `/sessions/${UNKNOWN}/messages`],
  ['GET', `/sessions/${UNKNOWN}/model-controls`],
  ['PUT', `/sessions/${UNKNOWN}/model-controls`, { revision: 0, overrides: [] }],
  ['GET', `/sessions/${UNKNOWN}/model-controls/catalog?modelName=fake-model`],
  ['GET', `/sessions/${UNKNOWN}/monitors`],
  ['POST', `/sessions/${UNKNOWN}/monitors/events`, { type: 'x', payload: null }],
  ['POST', `/sessions/${UNKNOWN}/monitors/${UNKNOWN2}/control`, { action: 'pause' }],
  ['GET', `/sessions/${UNKNOWN}/plan`],
  ['POST', `/sessions/${UNKNOWN}/plan/feedback`, { text: 'x', planId: 'p', revision: 0 }],
  ['GET', '/agents'],
  ['POST', '/agents', { message: 'hi' }],
  ['GET', '/agents/activity'],
  ['GET', '/agents/overview'],
  ['GET', '/agents/pulse'],
  ['GET', '/agents/roster'],
  ['POST', '/agents/route', { message: 'hi' }],
  ['GET', '/agents/triggers'],
  ['DELETE', `/agents/${UNKNOWN}`],
  ['GET', `/agents/${UNKNOWN}`],
  ['GET', `/agents/${UNKNOWN}/events`],
  ['POST', `/agents/${UNKNOWN}/message`, { message: 'hi' }],
  ['GET', `/agents/${UNKNOWN}/run`],
  ['POST', `/agents/${UNKNOWN}/stop`],
  ['GET', `/swarm/nodes?rootSessionId=${UNKNOWN}`],
  ['GET', `/swarm/nodes/${UNKNOWN}`],
  ['POST', `/swarm/nodes/${UNKNOWN}/cancel`],
  ['GET', '/gateway/adapters'],
  ['GET', '/gateway/connections'],
  ['GET', '/gateway/events/stats'],
  ['GET', '/gateway/status'],
  ['GET', '/roles'],
  ['POST', '/roles', { role: ROLE, toolIds: ['filesystem'], systemPromptTemplate: 'x' }],
  ['DELETE', `/roles/${ROLE}`],
  ['PATCH', `/roles/${ROLE}`, {}],
  ['GET', '/tools'],
  ['GET', '/tools/all'],
  ['GET', '/tools/permissions'],
  ['PUT', '/tools/permissions', { toolId: 'filesystem', action: 'read', level: 'allow' }],
  ['DELETE', '/tools/permissions/filesystem/read'],
  ['POST', '/tools/reload'],
  ['GET', '/tools/role-map'],
  ['GET', '/tools/filesystem'],
  ['POST', '/tools/filesystem/tools/read_file/execute', { params: { path: 'x' } }],
  ['GET', '/topics'],
  ['POST', '/topics/assign-all', { model: 'fake-model' }],
  ['PUT', '/topics/everyday/binding', { primary: null }],
  ['PATCH', '/topics/everyday/config', {}],
];

export async function testAgentsRecording(runner: TestRunner, _client: APIClient): Promise<void> {
  const base = process.env.API_URL ?? '';
  const send = async (method: string, path: string, body?: unknown, token: string | null = fixtures.authToken) => {
    const form = body instanceof FormData;
    const res = await fetch(`${base}${path}`, {
      method,
      redirect: 'manual',
      headers: {
        Connection: 'close',
        ...(body !== undefined && !form ? { 'Content-Type': 'application/json' } : {}),
        ...(token ? { Authorization: `Bearer ${token}` } : {}),
      },
      body: body === undefined ? undefined : form ? body : typeof body === 'string' ? body : JSON.stringify(body),
    });
    const text = await res.text();
    let data: Body = {};
    try { data = JSON.parse(text) as Body; } catch { data = { text }; }
    return { status: res.status, data };
  };
  const step = (name: string, method: string, path: string, body?: unknown, ok?: Ok, token?: string | null) =>
    runner.test(name, async () => {
      const { status, data } = await send(method, path, body, token === undefined ? fixtures.authToken : token);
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
  const is = (code: number): Ok => (s) => s === code;
  const below500: Ok = (s) => s < 500;
  const any: Ok = () => true;

  // ── anonymous: every operation ──
  for (const [method, path, body] of ALL_OPS) await step(`anonymous: ${method} ${path}`, method, path, body, any, null);

  // ── chat ──
  await step('GET /chat/commands', 'GET', '/chat/commands', undefined, is(200));
  await bob('GET /chat/commands', 'GET', '/chat/commands', undefined, is(200));
  await step('GET /chat/approvals/pending', 'GET', '/chat/approvals/pending', undefined, is(200));
  await bob('GET /chat/approvals/pending', 'GET', '/chat/approvals/pending', undefined, is(200));
  await step('POST /chat/approve unknown', 'POST', '/chat/approve', { requestId: UNKNOWN, approved: true }, is(200));
  await step('POST /chat/approve bad body', 'POST', '/chat/approve', { requestId: UNKNOWN }, any);
  await bob('POST /chat/approve unknown', 'POST', '/chat/approve', { requestId: UNKNOWN, approved: false, response: 'no' }, is(200));
  await step('POST /chat unknown session', 'POST', '/chat', { message: 'hi', sessionId: UNKNOWN }, is(404));
  await step('POST /chat empty message', 'POST', '/chat', { message: '' }, any);

  // ── sessions ──
  const session = await take('POST /sessions', 'POST', '/sessions', { channel: 'test' }, below500);
  const sid = (session.id as string | undefined) ?? UNKNOWN;
  const bobSession = await take('bob: POST /sessions', 'POST', '/sessions', { channel: 'test' }, below500, BOB_TOKEN);
  const bobSid = (bobSession.id as string | undefined) ?? UNKNOWN2;
  await step('GET /sessions/desk', 'GET', '/sessions/desk', undefined, is(200));
  await bob('GET /sessions/desk', 'GET', '/sessions/desk', undefined, is(200));
  await step('GET /sessions/stats/active', 'GET', '/sessions/stats/active', undefined, below500);
  await bob('GET /sessions/stats/active', 'GET', '/sessions/stats/active', undefined, below500);
  for (const [label, id] of [['own', sid], ['unknown', UNKNOWN], ['bob', bobSid], ['not a uuid', 'not-a-uuid']] as const) {
    await step(`GET /sessions/:id/execution-environment ${label}`, 'GET', `/sessions/${id}/execution-environment`, undefined, any);
    await step(`GET /sessions/:id/learning ${label}`, 'GET', `/sessions/${id}/learning`, undefined, any);
    await step(`GET /sessions/:id/monitors ${label}`, 'GET', `/sessions/${id}/monitors`, undefined, any);
    await step(`GET /sessions/:id/plan ${label}`, 'GET', `/sessions/${id}/plan`, undefined, any);
    await step(`GET /sessions/:id/model-controls ${label}`, 'GET', `/sessions/${id}/model-controls`, undefined, any);
    await step(`GET /sessions/:id/model-controls/catalog ${label}`, 'GET', `/sessions/${id}/model-controls/catalog?modelName=fake-model`, undefined, any);
    await step(`GET /sessions/:id/context ${label}`, 'GET', `/sessions/${id}/context`, undefined, any);
    await step(`GET /sessions/:id/distill-nudge ${label}`, 'GET', `/sessions/${id}/distill-nudge`, undefined, any);
    await step(`GET /sessions/:id/changes ${label}`, 'GET', `/sessions/${id}/changes`, undefined, any);
    await step(`GET /sessions/:id/changes/diff ${label}`, 'GET', `/sessions/${id}/changes/diff?path=conf.txt`, undefined, any);
    await step(`GET /sessions/:id/files ${label}`, 'GET', `/sessions/${id}/files?path=conf.txt`, undefined, any);
    await step(`GET /sessions/:id/inline-ui/:blockId ${label}`, 'GET', `/sessions/${id}/inline-ui/conf-block`, undefined, any);
  }
  await step('GET /sessions/:id/model-controls/catalog no model', 'GET', `/sessions/${sid}/model-controls/catalog`, undefined, any);
  await step('GET /sessions/:id/context agent', 'GET', `/sessions/${sid}/context?agentId=${UNKNOWN}`, undefined, any);
  await step('GET /sessions/:id/changes/diff no path', 'GET', `/sessions/${sid}/changes/diff`, undefined, any);
  // Writes that finish inside the request (no model run).
  await step('PUT /sessions/:id/execution-environment unknown env', 'PUT', `/sessions/${sid}/execution-environment`, { environmentId: 'conf-no-such-env' }, any);
  await step('PUT /sessions/:id/execution-environment stale', 'PUT', `/sessions/${sid}/execution-environment`, { environmentId: null, expectedEnvironmentId: 'conf-stale' }, any);
  await step('PUT /sessions/:id/execution-environment bad body', 'PUT', `/sessions/${sid}/execution-environment`, {}, any);
  await bob('PUT /sessions/:id/execution-environment admin session', 'PUT', `/sessions/${sid}/execution-environment`, { environmentId: null }, any);
  await step('PUT /sessions/:id/model-controls stale', 'PUT', `/sessions/${sid}/model-controls`, { revision: 99, overrides: [] }, any);
  await step('PUT /sessions/:id/model-controls unknown model', 'PUT', `/sessions/${sid}/model-controls`, { revision: 0, overrides: [{ modelName: 'conf-no-such-model', topic: 'everyday' }] }, any);
  await step('PUT /sessions/:id/model-controls bad body', 'PUT', `/sessions/${sid}/model-controls`, { revision: -1, overrides: [] }, any);
  await bob('PUT /sessions/:id/model-controls admin session', 'PUT', `/sessions/${sid}/model-controls`, { revision: 0, overrides: [] }, any);
  await step('POST /sessions/:id/monitors/events', 'POST', `/sessions/${sid}/monitors/events`, { type: 'conf.event', payload: { n: 1 } }, any);
  await step('POST /sessions/:id/monitors/events too large', 'POST', `/sessions/${sid}/monitors/events`, { type: 'conf.event', payload: 'x'.repeat(1_048_577) }, any);
  await step('POST /sessions/:id/monitors/events bad body', 'POST', `/sessions/${sid}/monitors/events`, { type: '' }, any);
  await bob('POST /sessions/:id/monitors/events admin session', 'POST', `/sessions/${sid}/monitors/events`, { type: 'x', payload: null }, any);
  await step('POST /sessions/:id/monitors/:monitorId/control unknown', 'POST', `/sessions/${sid}/monitors/${UNKNOWN}/control`, { action: 'cancel' }, any);
  await step('POST /sessions/:id/monitors/:monitorId/control bad action', 'POST', `/sessions/${sid}/monitors/${UNKNOWN}/control`, { action: 'stop' }, any);
  await step('POST /sessions/:id/plan/feedback no plan', 'POST', `/sessions/${sid}/plan/feedback`, { text: 'Conf feedback', planId: 'conf-plan', revision: 0 }, any);
  await step('POST /sessions/:id/plan/feedback blank', 'POST', `/sessions/${sid}/plan/feedback`, { text: '   ', planId: 'conf-plan', revision: 0 }, any);
  await step('POST /sessions/:id/plan/feedback bad body', 'POST', `/sessions/${sid}/plan/feedback`, { text: 'x' }, any);
  await step('POST /sessions/:id/distill-nudge/:messageId unknown', 'POST', `/sessions/${sid}/distill-nudge/${UNKNOWN}`, { decision: 'dismiss' }, any);
  await step('POST /sessions/:id/distill-nudge/:messageId bad decision', 'POST', `/sessions/${sid}/distill-nudge/${UNKNOWN}`, { decision: 'maybe' }, any);
  await step('POST /sessions/:id/inline-ui/:blockId/promote unknown', 'POST', `/sessions/${sid}/inline-ui/conf-block/promote`, { title: 'Conf', slug: 'conf-block' }, any);
  await step('POST /sessions/:id/inline-ui/:blockId/promote bad body', 'POST', `/sessions/${sid}/inline-ui/conf-block/promote`, { title: 'Conf' }, any);
  await step('PUT /sessions/:id/files bad path', 'PUT', `/sessions/${sid}/files?path=../escape.txt`, { content: 'x' }, any);
  await step('PUT /sessions/:id/files no path', 'PUT', `/sessions/${sid}/files`, { content: 'x' }, any);
  await bob('PUT /sessions/:id/files admin session', 'PUT', `/sessions/${sid}/files?path=conf.txt`, { content: 'x' }, any);
  await step('POST /sessions/:id/learning unknown', 'POST', `/sessions/${UNKNOWN}/learning`, undefined, any);
  await bob('POST /sessions/:id/learning admin session', 'POST', `/sessions/${sid}/learning`, undefined, any);
  const upload = new FormData();
  upload.append('files', new Blob(['conformance attachment\n'], { type: 'text/plain' }), 'conf.txt');
  await bob('POST /sessions/:id/attachments admin session', 'POST', `/sessions/${sid}/attachments`, upload, any);
  await step('POST /sessions/:id/attachments unknown', 'POST', `/sessions/${UNKNOWN}/attachments`, upload, any);
  await step('POST /sessions/:id/attachments no files', 'POST', `/sessions/${sid}/attachments`, new FormData(), any);

  // ── agents ──
  for (const path of ['/agents/overview', '/agents/pulse', '/agents/roster', '/agents/triggers']) {
    await step(`GET ${path}`, 'GET', path, undefined, below500);
    await bob(`GET ${path}`, 'GET', path, undefined, any);
  }
  await step('GET /agents/:id/run unknown', 'GET', `/agents/${UNKNOWN}/run`, undefined, any);
  await bob('GET /agents/:id/run unknown', 'GET', `/agents/${UNKNOWN}/run`, undefined, any);
  await step('DELETE /agents/:id unknown', 'DELETE', `/agents/${UNKNOWN}`, undefined, any);
  await bob('DELETE /agents/:id unknown', 'DELETE', `/agents/${UNKNOWN}`, undefined, any);

  // ── swarm ──
  await step('GET /swarm/nodes own session', 'GET', `/swarm/nodes?rootSessionId=${sid}`, undefined, is(200));
  await bob('GET /swarm/nodes admin session', 'GET', `/swarm/nodes?rootSessionId=${sid}`, undefined, any);
  await step('GET /swarm/nodes/:id unknown', 'GET', `/swarm/nodes/${UNKNOWN}`, undefined, any);
  await bob('GET /swarm/nodes/:id unknown', 'GET', `/swarm/nodes/${UNKNOWN}`, undefined, any);
  await step('POST /swarm/nodes/:id/cancel unknown', 'POST', `/swarm/nodes/${UNKNOWN}/cancel`, undefined, any);
  await bob('POST /swarm/nodes/:id/cancel unknown', 'POST', `/swarm/nodes/${UNKNOWN}/cancel`, undefined, any);

  // ── roles ──
  await step('GET /roles', 'GET', '/roles', undefined, is(200));
  await bob('GET /roles', 'GET', '/roles', undefined, is(200));
  await bob('POST /roles', 'POST', '/roles', { role: ROLE, toolIds: ['filesystem'], systemPromptTemplate: 'x' }, is(403));
  await step('POST /roles built-in id', 'POST', '/roles', { role: 'researcher', toolIds: ['filesystem'], systemPromptTemplate: 'x' }, any);
  await step('POST /roles no tools', 'POST', '/roles', { role: ROLE, toolIds: [], systemPromptTemplate: 'x' }, any);
  await step('POST /roles unknown tool', 'POST', '/roles', { role: ROLE, toolIds: ['conf-no-such-tool'], systemPromptTemplate: 'x' }, any);
  await step('POST /roles bad id', 'POST', '/roles', { role: 'A b', toolIds: ['filesystem'], systemPromptTemplate: 'x' }, any);
  await step('POST /roles bad body', 'POST', '/roles', { role: ROLE }, any);
  await step('POST /roles', 'POST', '/roles', {
    role: ROLE, displayName: 'Conf role', description: 'Conformance role', toolIds: ['filesystem', 'filesystem', ' websearch '],
    coreToolIds: ['filesystem', 'shell'], criticalRules: ['Be brief', ''], defaultTopic: 'everyday', systemPromptTemplate: '  You are a conformance role.  ',
  }, any);
  await step('POST /roles again', 'POST', '/roles', { role: ROLE, toolIds: ['filesystem'], systemPromptTemplate: 'x' }, any);
  await step('PATCH /roles/:role', 'PATCH', `/roles/${ROLE}`, { toolIds: ['filesystem'], description: ' Edited ', readOnly: true, limits: { maxTokens: 1000 } }, any);
  await step('PATCH /roles/:role bad lane', 'PATCH', `/roles/${ROLE}`, { defaultTopic: 'image_generation' }, any);
  await step('PATCH /roles/:role empty tools', 'PATCH', `/roles/${ROLE}`, { toolIds: [] }, any);
  await step('PATCH /roles/:role empty prompt', 'PATCH', `/roles/${ROLE}`, { systemPromptTemplate: ' ' }, any);
  await step('PATCH /roles/:role unknown', 'PATCH', '/roles/conf-no-such-role', {}, any);
  await step('PATCH /roles/:role built-in spawn rule', 'PATCH', '/roles/researcher', { spawns: [] }, any);
  await bob('PATCH /roles/:role', 'PATCH', `/roles/${ROLE}`, {}, is(403));
  await step('GET /roles after edit', 'GET', '/roles', undefined, is(200));
  await bob('DELETE /roles/:role', 'DELETE', `/roles/${ROLE}`, undefined, is(403));
  await step('DELETE /roles/:role system', 'DELETE', '/roles/researcher', undefined, any);
  await step('DELETE /roles/:role', 'DELETE', `/roles/${ROLE}`, undefined, any);
  await step('DELETE /roles/:role again', 'DELETE', `/roles/${ROLE}`, undefined, any);

  // ── tools ──
  await step('GET /tools/role-map', 'GET', '/tools/role-map', undefined, below500);
  await bob('GET /tools/role-map', 'GET', '/tools/role-map', undefined, any);
  await bob('POST /tools/reload', 'POST', '/tools/reload', undefined, any);
  await step('POST /tools/reload', 'POST', '/tools/reload', undefined, below500);
  await step('DELETE /tools/permissions/:toolId/:action unknown', 'DELETE', '/tools/permissions/conf-tool/read', undefined, any);
  await bob('DELETE /tools/permissions/:toolId/:action', 'DELETE', '/tools/permissions/conf-tool/read', undefined, any);

  // ── topics ──
  await bob('PATCH /topics/:topic/config', 'PATCH', '/topics/everyday/config', { temperature: 0.5 }, is(403));
  await step('PATCH /topics/:topic/config unknown', 'PATCH', '/topics/conf-no-such-topic/config', { temperature: 0.5 }, any);
  await step('PATCH /topics/:topic/config', 'PATCH', '/topics/everyday/config', { temperature: 0.5, maxTokens: 1000 }, any);
  await step('PATCH /topics/:topic/config retired name', 'PATCH', '/topics/chat/config', { executorModel: null }, any);
  await step('GET /topics after config', 'GET', '/topics', undefined, is(200));
  await step('PATCH /topics/:topic/config reset', 'PATCH', '/topics/everyday/config', { temperature: null, maxTokens: null }, any);
  await bob('POST /topics/assign-all', 'POST', '/topics/assign-all', { model: 'fake-model' }, any);
  await step('POST /topics/assign-all unknown model', 'POST', '/topics/assign-all', { model: 'conf-no-such-model' }, any);
  await step('POST /topics/assign-all bad body', 'POST', '/topics/assign-all', {}, any);

  // ── cleanup ──
  await step('DELETE /sessions/:id (cleanup)', 'DELETE', `/sessions/${sid}`, undefined, any);
  await bob('DELETE /sessions/:id (cleanup)', 'DELETE', `/sessions/${bobSid}`, undefined, any);
}
