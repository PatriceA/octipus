/**
 * Spaces, rooms, workspace, workspaces, orgs and companion: record-only
 * contract (item 4f-3, step 1). Every operation of the six groups is called
 * against Node.
 *
 * Nothing here leaves the machine, and no agent turn starts:
 * - room posts are plain (not addressed, no mention) in a room left in
 *   `mention` mode, so no turn is queued; the listen settings are changed,
 *   the mode is not;
 * - no remote space is joined on this stack, so every /remote-spaces/:id
 *   route answers 404 (or 422 on a malformed id/body) before any peer call;
 *   the joined-space paths are pinned by `remote-link`;
 * - Companion supervision is recorded on its settings, a goal's DB rows and
 *   its refusals; a session start, message or adoption is recorded on
 *   invalid bodies or unknown ids, because a real one starts a CLI agent.
 *
 * Filesystem routes (/workspace) work under the stack's temp workspace; the
 * temp dir is a literal the normaliser replaces.
 *
 * Runs after mail-recording on the voice-recording stack (voice admin's
 * token, seeded `conformance_bob`); last, so no earlier recording changes.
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

const UNKNOWN = '5c5c5c5c-5c5c-4c5c-8c5c-5c5c5c5c5c5c';
const UNKNOWN2 = '5d5d5d5d-5d5d-4d5d-8d5d-5d5d5d5d5d5d';
const SHA = '0'.repeat(64);

/** Every operation of the six groups, for the anonymous refusal (API guard or route check). */
const ALL_OPS: Array<[string, string, unknown?]> = [
  ['GET', '/companion/goals'],
  ['POST', '/companion/goals', {}],
  ['GET', `/companion/goals/${UNKNOWN}`],
  ['PATCH', `/companion/goals/${UNKNOWN}`, {}],
  ['GET', `/companion/goals/${UNKNOWN}/actions`],
  ['POST', `/companion/goals/${UNKNOWN}/adopt`, {}],
  ['PUT', `/companion/goals/${UNKNOWN}/authorization`, { expectedRevision: 0, profile: null }],
  ['POST', `/companion/goals/${UNKNOWN}/control`, { sessionId: UNKNOWN2, state: 'paused' }],
  ['POST', `/companion/goals/${UNKNOWN}/incident-decision`, { incidentId: UNKNOWN2, expectedRevision: 0 }],
  ['GET', `/companion/goals/${UNKNOWN}/incidents`],
  ['POST', `/companion/goals/${UNKNOWN}/messages`, {}],
  ['GET', `/companion/goals/${UNKNOWN}/reports`],
  ['POST', `/companion/goals/${UNKNOWN}/sessions`, {}],
  ['GET', `/companion/goals/${UNKNOWN}/sessions/${UNKNOWN2}`],
  ['GET', '/companion/instructions'],
  ['DELETE', `/companion/instructions/${UNKNOWN}`],
  ['GET', '/companion/reports'],
  ['GET', '/companion/settings'],
  ['PUT', '/companion/settings', { expectedRevision: 0, settings: {} }],
  ['POST', '/invites/no-such-token/accept'],
  ['GET', '/me/orgs'],
  ['GET', '/me/workspaces'],
  ['POST', '/me/workspaces', { slug: 'anon', name: 'Anon' }],
  ['DELETE', `/me/workspaces/${UNKNOWN}`],
  ['PATCH', `/me/workspaces/${UNKNOWN}`, { name: 'x' }],
  ['POST', `/me/workspaces/${UNKNOWN}/default`],
  ['POST', `/me/workspaces/${UNKNOWN}/transfer`, { recipientUsername: 'conformance_bob' }],
  ['GET', '/remote-spaces'],
  ['DELETE', `/remote-spaces/${UNKNOWN}`],
  ['GET', `/remote-spaces/${UNKNOWN}`],
  ['PATCH', `/remote-spaces/${UNKNOWN}`, { agentAnswersWhenAddressed: true }],
  ['GET', `/remote-spaces/${UNKNOWN}/files`],
  ['GET', `/remote-spaces/${UNKNOWN}/files/readme.md`],
  ['GET', `/remote-spaces/${UNKNOWN}/members`],
  ['GET', `/remote-spaces/${UNKNOWN}/notes`],
  ['GET', `/remote-spaces/${UNKNOWN}/notes/${UNKNOWN2}`],
  ['POST', `/remote-spaces/${UNKNOWN}/notes/${UNKNOWN2}/proposals`, { baseSha256: SHA, body: 'x' }],
  ['GET', `/remote-spaces/${UNKNOWN}/rooms`],
  ['POST', `/remote-spaces/${UNKNOWN}/rooms/${UNKNOWN2}/agent`],
  ['GET', `/remote-spaces/${UNKNOWN}/rooms/${UNKNOWN2}/inline-ui/${UNKNOWN}`],
  ['PATCH', `/remote-spaces/${UNKNOWN}/rooms/${UNKNOWN2}/me`, { muted: true }],
  ['GET', `/remote-spaces/${UNKNOWN}/rooms/${UNKNOWN2}/messages`],
  ['POST', `/remote-spaces/${UNKNOWN}/rooms/${UNKNOWN2}/messages`, { content: 'hi' }],
  ['GET', `/remote-spaces/${UNKNOWN}/tasks`],
  ['POST', `/remote-spaces/${UNKNOWN}/tasks`, { title: 't' }],
  ['GET', `/remote-spaces/${UNKNOWN}/tasks/${UNKNOWN2}`],
  ['POST', `/remote-spaces/${UNKNOWN}/tasks/${UNKNOWN2}/checkout`],
  ['GET', '/spaces'],
  ['POST', '/spaces', { name: 'Anon' }],
  ['DELETE', `/spaces/${UNKNOWN}`],
  ['GET', `/spaces/${UNKNOWN}`],
  ['PATCH', `/spaces/${UNKNOWN}`, { name: 'x' }],
  ['GET', `/spaces/${UNKNOWN}/activity`],
  ['PUT', `/spaces/${UNKNOWN}/agent-edit-mode`, { mode: 'suggest' }],
  ['GET', `/spaces/${UNKNOWN}/budget`],
  ['PUT', `/spaces/${UNKNOWN}/budget`, { kind: 'space', period: 'day', limitUsd: 1 }],
  ['GET', `/spaces/${UNKNOWN}/file-leases`],
  ['PUT', `/spaces/${UNKNOWN}/funding`, { mode: 'own' }],
  ['DELETE', `/spaces/${UNKNOWN}/github`],
  ['GET', `/spaces/${UNKNOWN}/github`],
  ['PUT', `/spaces/${UNKNOWN}/github`, { token: 'x' }],
  ['GET', `/spaces/${UNKNOWN}/invites`],
  ['POST', `/spaces/${UNKNOWN}/invites`, { role: 'viewer' }],
  ['DELETE', `/spaces/${UNKNOWN}/invites/${UNKNOWN2}`],
  ['GET', `/spaces/${UNKNOWN}/members`],
  ['DELETE', `/spaces/${UNKNOWN}/members/${UNKNOWN2}`],
  ['PATCH', `/spaces/${UNKNOWN}/members/${UNKNOWN2}`, { role: 'viewer' }],
  ['GET', `/spaces/${UNKNOWN}/memory`],
  ['POST', `/spaces/${UNKNOWN}/memory`, { body: 'x' }],
  ['DELETE', `/spaces/${UNKNOWN}/memory/${UNKNOWN2}`],
  ['GET', `/spaces/${UNKNOWN}/rooms`],
  ['PATCH', `/spaces/${UNKNOWN}/rooms/${UNKNOWN2}`, { title: 'x' }],
  ['PATCH', `/spaces/${UNKNOWN}/rooms/${UNKNOWN2}/me`, { muted: true }],
  ['GET', `/spaces/${UNKNOWN}/rooms/${UNKNOWN2}/members`],
  ['DELETE', `/spaces/${UNKNOWN}/rooms/${UNKNOWN2}/members/${UNKNOWN}`],
  ['POST', `/spaces/${UNKNOWN}/rooms/${UNKNOWN2}/members/${UNKNOWN}`],
  ['GET', `/spaces/${UNKNOWN}/rooms/${UNKNOWN2}/messages`],
  ['POST', `/spaces/${UNKNOWN}/rooms/${UNKNOWN2}/messages`, { content: 'hi' }],
  ['PUT', `/spaces/${UNKNOWN}/rooms/${UNKNOWN2}/messages/${UNKNOWN}/feedback`, { value: 1 }],
  ['GET', `/spaces/${UNKNOWN}/rooms/${UNKNOWN2}/mode`],
  ['PUT', `/spaces/${UNKNOWN}/rooms/${UNKNOWN2}/mode`, { quietHoursStart: 22 }],
  ['GET', '/workspace'],
  ['PUT', '/workspace', { additionalPaths: [] }],
  ['GET', '/workspace/repos'],
  ['POST', '/workspace/repos/scan'],
  ['DELETE', `/workspace/repos/${UNKNOWN}`],
  ['GET', `/workspace/repos/${UNKNOWN}`],
  ['GET', '/workspace/repositories'],
  ['POST', '/workspace/repositories', { name: 'anon' }],
  ['POST', '/workspace/validate', { path: '/tmp' }],
];

export async function testSpacesRecording(runner: TestRunner, _client: APIClient): Promise<void> {
  const base = process.env.API_URL ?? '';
  const send = async (method: string, path: string, body?: unknown, token: string | null = fixtures.authToken) => {
    const res = await fetch(`${base}${path}`, {
      method,
      headers: {
        Connection: 'close',
        ...(body !== undefined ? { 'Content-Type': 'application/json' } : {}),
        ...(token ? { Authorization: `Bearer ${token}` } : {}),
      },
      body: body === undefined ? undefined : JSON.stringify(body),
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
  /** A call whose result a later step needs. */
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

  // ── refusals ──
  for (const [method, path, body] of ALL_OPS) {
    await step(`anonymous: ${method} ${path}`, method, path, body, is(401), null);
  }
  await step('anonymous: GET /invites/:token unknown (public route)', 'GET', '/invites/no-such-token', undefined, is(404), null);

  // ── spaces: create, read, rename, settings ──
  await step('POST /spaces without name', 'POST', '/spaces', {}, is(422));
  await step('POST /spaces name too long', 'POST', '/spaces', { name: 'x'.repeat(121) }, is(422));
  await step('POST /spaces extra field', 'POST', '/spaces', { name: 'x', owner: 'bob' }, is(422));
  const space = await take('POST /spaces', 'POST', '/spaces', { name: 'Conf Rooms' }, is(201));
  const S = `/spaces/${space.id as string}`;
  await step('GET /spaces', 'GET', '/spaces', undefined, is(200));
  await step('GET /spaces/:id', 'GET', S, undefined, is(200));
  await step('GET /spaces/unknown', 'GET', `/spaces/${UNKNOWN}`, undefined, is(404));
  await bob('GET /spaces/:id not a member', 'GET', S, undefined, is(404));
  await bob('GET /spaces', 'GET', '/spaces', undefined, is(200));
  await step('PATCH /spaces/:id', 'PATCH', S, { name: 'Conf Rooms 2' }, is(200));
  await step('PATCH /spaces/:id empty name', 'PATCH', S, { name: '' }, is(422));
  await bob('PATCH /spaces/:id not a member', 'PATCH', S, { name: 'Bob' }, is(404));
  await step('PUT /spaces/:id/agent-edit-mode direct', 'PUT', `${S}/agent-edit-mode`, { mode: 'direct' }, is(200));
  await step('PUT /spaces/:id/agent-edit-mode suggest', 'PUT', `${S}/agent-edit-mode`, { mode: 'suggest' }, is(200));
  await step('PUT /spaces/:id/agent-edit-mode bad mode', 'PUT', `${S}/agent-edit-mode`, { mode: 'auto' }, is(422));
  await step('PUT /spaces/:id/funding own', 'PUT', `${S}/funding`, { mode: 'own' }, below500);
  await step('PUT /spaces/:id/funding sponsored by me', 'PUT', `${S}/funding`, { mode: 'sponsored', sponsor: 'me', sponsorModels: ['fake-model'] }, below500);
  await step('PUT /spaces/:id/funding bad mode', 'PUT', `${S}/funding`, { mode: 'free' }, is(422));
  await step('PUT /spaces/:id/funding too many models', 'PUT', `${S}/funding`, { sponsorModels: Array.from({ length: 21 }, (_, i) => `m${i}`) }, is(422));
  await step('GET /spaces/:id/budget', 'GET', `${S}/budget`, undefined, is(200));
  await step('PUT /spaces/:id/budget', 'PUT', `${S}/budget`, { kind: 'space', period: 'month', limitUsd: 25, warnRatio: 0.8 }, is(200));
  await step('PUT /spaces/:id/budget same values', 'PUT', `${S}/budget`, { kind: 'space', period: 'month', limitUsd: 25, warnRatio: 0.8 }, is(200));
  await step('PUT /spaces/:id/budget member cap', 'PUT', `${S}/budget`, { kind: 'space_member', period: 'day', limitUsd: 2 }, is(200));
  await step('PUT /spaces/:id/budget remove', 'PUT', `${S}/budget`, { kind: 'space_member', period: 'day', limitUsd: null }, is(200));
  await step('PUT /spaces/:id/budget negative', 'PUT', `${S}/budget`, { kind: 'space', period: 'day', limitUsd: -1 }, is(400));
  await step('PUT /spaces/:id/budget bad warnRatio', 'PUT', `${S}/budget`, { kind: 'space', period: 'day', limitUsd: 1, warnRatio: 2 }, is(400));
  await step('PUT /spaces/:id/budget bad kind', 'PUT', `${S}/budget`, { kind: 'user', period: 'day', limitUsd: 1 }, is(422));
  await step('GET /spaces/:id/budget after', 'GET', `${S}/budget`, undefined, is(200));
  await step('GET /spaces/:id/github', 'GET', `${S}/github`, undefined, is(200));
  await step('PUT /spaces/:id/github', 'PUT', `${S}/github`, { token: 'ghp_conformanceToken0000000000000000000' }, below500);
  await step('PUT /spaces/:id/github empty', 'PUT', `${S}/github`, { token: '' }, is(422));
  await step('GET /spaces/:id/github after', 'GET', `${S}/github`, undefined, is(200));
  await step('DELETE /spaces/:id/github', 'DELETE', `${S}/github`, undefined, below500);
  await step('GET /spaces/:id/file-leases', 'GET', `${S}/file-leases`, undefined, is(200));
  await bob('GET /spaces/:id/file-leases not a member', 'GET', `${S}/file-leases`, undefined, is(404));

  // ── invites and members ──
  await step('POST /spaces/:id/invites bad role', 'POST', `${S}/invites`, { role: 'owner' }, is(422));
  await step('POST /spaces/:id/invites bad maxUses', 'POST', `${S}/invites`, { role: 'viewer', maxUses: 0 }, is(422));
  await step('POST /spaces/:id/invites bad scope', 'POST', `${S}/invites`, { role: 'guest', scope: { rooms: [UNKNOWN] } }, below500);
  const invite = await take('POST /spaces/:id/invites', 'POST', `${S}/invites`, { role: 'editor', expiresInHours: 24, maxUses: 2 }, is(201));
  const spare = await take('POST /spaces/:id/invites viewer', 'POST', `${S}/invites`, { role: 'viewer' }, is(201));
  await step('GET /spaces/:id/invites', 'GET', `${S}/invites`, undefined, is(200));
  await bob('GET /spaces/:id/invites not a member', 'GET', `${S}/invites`, undefined, is(404));
  await step('GET /invites/:token (public)', 'GET', `/invites/${invite.token as string}`, undefined, is(200), null);
  await bob('POST /invites/unknown/accept', 'POST', '/invites/no-such-token/accept', undefined, below500);
  await bob('POST /invites/:token/accept', 'POST', `/invites/${invite.token as string}/accept`, undefined, is(200));
  await bob('POST /invites/:token/accept again', 'POST', `/invites/${invite.token as string}/accept`, undefined, below500);
  await step('DELETE /spaces/:id/invites/:inviteId', 'DELETE', `${S}/invites/${spare.id as string}`, undefined, is(200));
  await step('DELETE /spaces/:id/invites/unknown', 'DELETE', `${S}/invites/${UNKNOWN}`, undefined, is(404));
  const members = await take('GET /spaces/:id/members', 'GET', `${S}/members`, undefined, is(200));
  const bobId = ((members.members ?? []) as Array<{ userId?: string; username?: string }>).find((m) => m.username === 'conformance_bob')?.userId ?? UNKNOWN;
  const adminId = ((members.members ?? []) as Array<{ userId?: string; username?: string }>).find((m) => m.username !== 'conformance_bob')?.userId ?? UNKNOWN;
  await bob('GET /spaces/:id/members as editor', 'GET', `${S}/members`, undefined, is(200));
  await step('PATCH /spaces/:id/members/:userId commenter', 'PATCH', `${S}/members/${bobId}`, { role: 'commenter' }, is(200));
  await step('PATCH /spaces/:id/members/:userId editor', 'PATCH', `${S}/members/${bobId}`, { role: 'editor' }, is(200));
  await step('PATCH /spaces/:id/members/:userId bad role', 'PATCH', `${S}/members/${bobId}`, { role: 'admin' }, is(422));
  await step('PATCH /spaces/:id/members/unknown', 'PATCH', `${S}/members/${UNKNOWN}`, { role: 'viewer' }, is(404));
  await bob('PATCH /spaces/:id/members/:owner as editor', 'PATCH', `${S}/members/${adminId}`, { role: 'viewer' }, is(403));
  await step('PATCH /spaces/:id/members/:self last owner', 'PATCH', `${S}/members/${adminId}`, { role: 'editor' }, is(409));
  await bob('PUT /spaces/:id/agent-edit-mode as editor', 'PUT', `${S}/agent-edit-mode`, { mode: 'direct' }, is(403));
  await bob('GET /spaces/:id/budget as editor', 'GET', `${S}/budget`, undefined, is(200));
  await bob('PUT /spaces/:id/budget as editor', 'PUT', `${S}/budget`, { kind: 'space', period: 'day', limitUsd: 1 }, is(403));
  await step('GET /spaces/:id/activity', 'GET', `${S}/activity?limit=50`, undefined, is(200));
  await step('GET /spaces/:id/activity before', 'GET', `${S}/activity?before=2000-01-01T00:00:00Z`, undefined, is(200));
  await step('GET /spaces/:id/activity bad limit', 'GET', `${S}/activity?limit=x`, undefined, is(400));
  await step('GET /spaces/:id/activity bad before', 'GET', `${S}/activity?before=yesterday`, undefined, is(400));

  // ── rooms ──
  await step('GET /spaces/:id/rooms', 'GET', `${S}/rooms`, undefined, is(200));
  await step('POST /spaces/:id/rooms bad visibility', 'POST', `${S}/rooms`, { title: 'x', visibility: 'public' }, is(422));
  const room = await take('POST /spaces/:id/rooms', 'POST', `${S}/rooms`, { title: 'Planning', visibility: 'space' }, is(201));
  const priv = await take('POST /spaces/:id/rooms private', 'POST', `${S}/rooms`, { title: 'Owners', visibility: 'private' }, is(201));
  const R = `${S}/rooms/${room.id as string}`;
  const P = `${S}/rooms/${priv.id as string}`;
  await bob('GET /spaces/:id/rooms', 'GET', `${S}/rooms`, undefined, is(200));
  await bob('GET private room messages', 'GET', `${P}/messages`, undefined, is(404));
  await step('PATCH /spaces/:id/rooms/:roomId', 'PATCH', R, { title: 'Planning 2' }, is(200));
  await step('PATCH /spaces/:id/rooms/:roomId bad', 'PATCH', R, { visibility: 'world' }, is(422));
  await step('PATCH /spaces/:id/rooms/unknown', 'PATCH', `${S}/rooms/${UNKNOWN}`, { title: 'x' }, is(404));
  await bob('PATCH /spaces/:id/rooms/:roomId not creator', 'PATCH', R, { title: 'Bob' }, is(403));
  await step('GET /spaces/:id/rooms/:roomId/mode', 'GET', `${R}/mode`, undefined, is(200));
  await step('PUT /spaces/:id/rooms/:roomId/mode quiet hours', 'PUT', `${R}/mode`, { quietHoursStart: 21, quietHoursEnd: 6, timezone: 'Europe/Berlin', maxUnpromptedPerDay: 3, minMinutesBetween: 30 }, below500);
  await step('PUT /spaces/:id/rooms/:roomId/mode bad hour', 'PUT', `${R}/mode`, { quietHoursStart: 24 }, is(422));
  await bob('PUT /spaces/:id/rooms/:roomId/mode not creator', 'PUT', `${R}/mode`, { quietHoursStart: 1 }, is(403));
  await step('GET /spaces/:id/rooms/:roomId/mode after', 'GET', `${R}/mode`, undefined, is(200));
  const posted = await take('POST /spaces/:id/rooms/:roomId/messages', 'POST', `${R}/messages`, { content: 'Agenda for Monday', clientId: 'conf-1' }, is(201));
  await bob('POST /spaces/:id/rooms/:roomId/messages', 'POST', `${R}/messages`, { content: 'Sounds good', addressed: false }, is(201));
  await step('POST /spaces/:id/rooms/:roomId/messages empty', 'POST', `${R}/messages`, { content: '' }, is(422));
  await step('POST /spaces/:id/rooms/:roomId/messages command', 'POST', `${R}/messages`, { content: '/help' }, below500);
  await bob('POST private room message', 'POST', `${P}/messages`, { content: 'x' }, is(404));
  await step('GET /spaces/:id/rooms/:roomId/messages', 'GET', `${R}/messages`, undefined, is(200));
  await step('GET /spaces/:id/rooms/:roomId/messages limit', 'GET', `${R}/messages?limit=1`, undefined, is(200));
  await step('GET /spaces/:id/rooms/:roomId/messages bad limit', 'GET', `${R}/messages?limit=abcd`, undefined, is(422));
  const messageId = ((posted.message as Body | undefined)?.id ?? posted.id ?? UNKNOWN) as string;
  await step('PUT feedback on a prompted post', 'PUT', `${R}/messages/${messageId}/feedback`, { value: 1 }, below500);
  await step('PUT feedback bad value', 'PUT', `${R}/messages/${messageId}/feedback`, { value: 2 }, is(422));
  await step('PUT feedback unknown message', 'PUT', `${R}/messages/${UNKNOWN}/feedback`, { value: null }, below500);
  await step('PATCH /spaces/:id/rooms/:roomId/me muted', 'PATCH', `${R}/me`, { muted: true }, is(200));
  await step('PATCH /spaces/:id/rooms/:roomId/me read', 'PATCH', `${R}/me`, { muted: false, lastReadMessageId: messageId }, below500);
  await step('PATCH /spaces/:id/rooms/:roomId/me nothing', 'PATCH', `${R}/me`, {}, is(400));
  await step('GET /spaces/:id/rooms/:roomId/members', 'GET', `${R}/members`, undefined, is(200));
  await step('GET private room members', 'GET', `${P}/members`, undefined, is(200));
  await step('POST /spaces/:id/rooms/:roomId/members/:userId', 'POST', `${P}/members/${bobId}`, undefined, is(200));
  await bob('GET private room messages as member', 'GET', `${P}/messages`, undefined, is(200));
  await step('POST room member unknown user', 'POST', `${P}/members/${UNKNOWN}`, undefined, below500);
  await step('POST member of a space room', 'POST', `${R}/members/${bobId}`, undefined, below500);
  await step('DELETE /spaces/:id/rooms/:roomId/members/:userId', 'DELETE', `${P}/members/${bobId}`, undefined, is(200));
  await step('DELETE room member again', 'DELETE', `${P}/members/${bobId}`, undefined, is(404));
  await step('GET /spaces/:id/rooms after', 'GET', `${S}/rooms`, undefined, is(200));

  // ── space memory ──
  await step('GET /spaces/:id/memory', 'GET', `${S}/memory`, undefined, is(200));
  await step('POST /spaces/:id/memory too long', 'POST', `${S}/memory`, { body: 'x'.repeat(501) }, is(422));
  const entry = await take('POST /spaces/:id/memory', 'POST', `${S}/memory`, { body: 'Releases ship on Thursdays.' }, is(201));
  await bob('POST /spaces/:id/memory', 'POST', `${S}/memory`, { body: 'Standup at nine.' }, is(201));
  await step('GET /spaces/:id/memory after', 'GET', `${S}/memory`, undefined, is(200));
  await step('DELETE /spaces/:id/memory/:entryId', 'DELETE', `${S}/memory/${entry.id as string}`, undefined, is(200));
  await step('DELETE /spaces/:id/memory/unknown', 'DELETE', `${S}/memory/${UNKNOWN}`, undefined, is(404));

  // ── leave, archive, purge refused ──
  await bob('DELETE /spaces/:id/members/:self (leave)', 'DELETE', `${S}/members/${bobId}`, undefined, is(200));
  await bob('GET /spaces/:id after leaving', 'GET', S, undefined, is(404));
  await step('DELETE /spaces/:id/members/unknown', 'DELETE', `${S}/members/${UNKNOWN}`, undefined, is(404));
  await step('DELETE /spaces/:id not archived', 'DELETE', S, undefined, is(409));
  await step('POST /spaces/:id/archive', 'POST', `${S}/archive`, undefined, is(200));
  await step('POST /spaces/:id/rooms archived', 'POST', `${S}/rooms`, { title: 'x', visibility: 'space' }, is(409));
  await step('DELETE /spaces/:id archived too recently', 'DELETE', S, undefined, is(409));
  await step('DELETE /spaces/unknown', 'DELETE', `/spaces/${UNKNOWN}`, undefined, is(404));

  // ── remote spaces: nothing joined on this stack, so every id is unknown (404) ──
  await step('GET /remote-spaces', 'GET', '/remote-spaces', undefined, below500);
  for (const [method, path, body] of ALL_OPS.filter(([, p]) => p.startsWith('/remote-spaces/'))) {
    await step(`unknown remote space: ${method} ${path}`, method, path, body, is(404));
  }
  await step('POST /remote-spaces/:id/notes/:noteId/proposals bad sha', 'POST', `/remote-spaces/${UNKNOWN}/notes/${UNKNOWN2}/proposals`, { baseSha256: 'x', body: 'x' }, is(422));
  await step('POST /remote-spaces/:id/tasks/:taskId/bad op', 'POST', `/remote-spaces/${UNKNOWN}/tasks/${UNKNOWN2}/steal`, undefined, is(422));
  await step('GET /remote-spaces/:id/notes/not-a-uuid', 'GET', `/remote-spaces/${UNKNOWN}/notes/x`, undefined, is(422));

  // ── /me/workspaces and /me/orgs ──
  const list = await take('GET /me/workspaces', 'GET', '/me/workspaces', undefined, is(200));
  const original = ((list.workspaces ?? []) as Array<{ id: string; isDefault?: boolean }>).find((w) => w.isDefault)?.id ?? UNKNOWN;
  await step('POST /me/workspaces bad slug', 'POST', '/me/workspaces', { slug: 'Not A Slug!', name: 'x' }, below500);
  await step('POST /me/workspaces missing name', 'POST', '/me/workspaces', { slug: 'conf-x' }, is(422));
  const ws = await take('POST /me/workspaces', 'POST', '/me/workspaces', { slug: 'conf-ws', name: 'Conf WS' }, is(201));
  const W = `/me/workspaces/${ws.id as string}`;
  await step('POST /me/workspaces duplicate slug', 'POST', '/me/workspaces', { slug: 'conf-ws', name: 'Again' }, below500);
  await step('PATCH /me/workspaces/:id', 'PATCH', W, { name: 'Conf WS 2' }, is(200));
  await step('PATCH /me/workspaces/unknown', 'PATCH', `/me/workspaces/${UNKNOWN}`, { name: 'x' }, is(404));
  await bob('PATCH /me/workspaces/:id not owner', 'PATCH', W, { name: 'Bob' }, is(404));
  await step('POST /me/workspaces/:id/default', 'POST', `${W}/default`, undefined, is(200));
  await step('POST /me/workspaces/:original/default', 'POST', `/me/workspaces/${original}/default`, undefined, is(200));
  await step('POST /me/workspaces/unknown/default', 'POST', `/me/workspaces/${UNKNOWN}/default`, undefined, is(404));
  await step('POST /me/workspaces/:id/transfer without recipient', 'POST', `${W}/transfer`, {}, is(400));
  await step('POST /me/workspaces/:id/transfer unknown user', 'POST', `${W}/transfer`, { recipientUsername: 'no_such_user' }, is(404));
  await bob('POST /me/workspaces/:id/transfer not owner', 'POST', `${W}/transfer`, { recipientUsername: 'conformance_bob' }, below500);
  await step('POST /me/workspaces/:id/transfer', 'POST', `${W}/transfer`, { recipientUsername: 'conformance_bob' }, is(200));
  await step('DELETE /me/workspaces/:id after transfer', 'DELETE', W, undefined, below500);
  await bob('DELETE /me/workspaces/:id', 'DELETE', W, undefined, below500);
  await step('DELETE /me/workspaces/:default', 'DELETE', `/me/workspaces/${original}`, undefined, below500);
  await step('DELETE /me/workspaces/unknown', 'DELETE', `/me/workspaces/${UNKNOWN}`, undefined, is(404));
  await bob('GET /me/workspaces', 'GET', '/me/workspaces', undefined, is(200));
  await step('GET /me/orgs none', 'GET', '/me/orgs', undefined, is(200));
  // An org (the creator joins as org_admin) with bob as a member, so /me/orgs answers rows for both.
  const org = await take('POST /admin/orgs (setup)', 'POST', '/admin/orgs', { slug: 'conf-org', name: 'Conf Org' }, is(201));
  await bob('GET /me/orgs before joining', 'GET', '/me/orgs', undefined, is(200));
  await step('POST /admin/orgs/:id/members (setup)', 'POST', `/admin/orgs/${org.id as string}/members`, { userId: bobId }, (s) => s >= 200 && s < 300);
  await step('GET /me/orgs', 'GET', '/me/orgs', undefined, (s, d) => s === 200 && (d.orgs as unknown[]).length === 1);
  await bob('GET /me/orgs', 'GET', '/me/orgs', undefined, (s, d) => s === 200 && (d.orgs as unknown[]).length === 1);

  // ── /workspace (files under the stack's temp workspace) ──
  const root = await take('GET /workspace', 'GET', '/workspace', undefined, is(200));
  await bob('GET /workspace (no additional paths)', 'GET', '/workspace', undefined, is(200));
  await bob('PUT /workspace not admin', 'PUT', '/workspace', { additionalPaths: [] }, is(403));
  await bob('POST /workspace/validate not admin', 'POST', '/workspace/validate', { path: '/' }, is(403));
  await step('PUT /workspace denied root', 'PUT', '/workspace', { rootPath: '/etc' }, is(400));
  await step('PUT /workspace root outside home', 'PUT', '/workspace', { rootPath: '/tmp/assistant-none' }, is(400));
  await step('PUT /workspace denied additional path', 'PUT', '/workspace', { additionalPaths: ['/usr'] }, is(400));
  await step('PUT /workspace bad body', 'PUT', '/workspace', { additionalPaths: 'x' }, is(422));
  await step('PUT /workspace no additional paths', 'PUT', '/workspace', { additionalPaths: [] }, is(200));
  await step('POST /workspace/validate root', 'POST', '/workspace/validate', { path: root.rootPath }, is(200));
  await step('POST /workspace/validate missing', 'POST', '/workspace/validate', { path: '/nonexistent/conformance' }, is(200));
  await step('POST /workspace/repositories bad name', 'POST', '/workspace/repositories', { name: '../escape' }, is(400));
  await step('POST /workspace/repositories dot', 'POST', '/workspace/repositories', { name: '..' }, is(400));
  await step('POST /workspace/repositories outside parent', 'POST', '/workspace/repositories', { name: 'x', parentPath: '/etc' }, is(400));
  await step('POST /workspace/repositories', 'POST', '/workspace/repositories', { name: 'conf-repo', initGit: true }, is(200));
  await step('POST /workspace/repositories plain', 'POST', '/workspace/repositories', { name: 'conf-folder' }, is(200));
  await step('POST /workspace/repositories exists', 'POST', '/workspace/repositories', { name: 'conf-repo' }, is(409));
  await step('GET /workspace/repositories', 'GET', '/workspace/repositories', undefined, is(200));
  await bob('GET /workspace/repositories', 'GET', '/workspace/repositories', undefined, is(200));
  await step('GET /workspace/repos', 'GET', '/workspace/repos', undefined, is(200));
  const scan = await take('POST /workspace/repos/scan', 'POST', '/workspace/repos/scan', undefined, is(200));
  const repoId = ((scan.repos ?? []) as Array<{ id: string }>)[0]?.id ?? UNKNOWN;
  await step('GET /workspace/repos after scan', 'GET', '/workspace/repos', undefined, is(200));
  await step('GET /workspace/repos/:id', 'GET', `/workspace/repos/${repoId}`, undefined, below500);
  await bob('GET /workspace/repos/:id not owner', 'GET', `/workspace/repos/${repoId}`, undefined, is(404));
  await bob('DELETE /workspace/repos/:id not owner', 'DELETE', `/workspace/repos/${repoId}`, undefined, is(404));
  await step('GET /workspace/repos/unknown', 'GET', `/workspace/repos/${UNKNOWN}`, undefined, is(404));
  await step('DELETE /workspace/repos/:id', 'DELETE', `/workspace/repos/${repoId}`, undefined, below500);
  await step('DELETE /workspace/repos/unknown', 'DELETE', `/workspace/repos/${UNKNOWN}`, undefined, is(404));

  // ── companion (personal workspace; settings off, no session started) ──
  const settings = await take('GET /companion/settings', 'GET', '/companion/settings', undefined, is(200));
  const revision = (settings.revision ?? 0) as number;
  await step('PUT /companion/settings stale revision', 'PUT', '/companion/settings', { expectedRevision: revision + 99, settings: { enabled: false } }, below500);
  await step('PUT /companion/settings bad field', 'PUT', '/companion/settings', { expectedRevision: revision, settings: { autonomy: 'rogue' } }, is(400));
  await step('PUT /companion/settings missing revision', 'PUT', '/companion/settings', { settings: {} }, is(422));
  await step('PUT /companion/settings', 'PUT', '/companion/settings', { expectedRevision: revision, settings: { enabled: false, autonomy: 'observe', quietHoursStart: 23 } }, is(200));
  await step('GET /companion/settings after', 'GET', '/companion/settings', undefined, is(200));
  await bob('GET /companion/settings', 'GET', '/companion/settings', undefined, is(200));
  await step('GET /companion/goals', 'GET', '/companion/goals', undefined, is(200));
  await step('POST /companion/goals bad body', 'POST', '/companion/goals', { title: 'x' }, is(400));
  const goal = await take('POST /companion/goals', 'POST', '/companion/goals', {
    requestKey: '5e5e5e5e-5e5e-4e5e-8e5e-5e5e5e5e5e5e',
    title: 'Ship the report',
    request: 'Prepare the quarterly report.',
    outcome: 'A reviewed report.',
    acceptanceCriteria: ['Figures checked'],
    priority: 1,
  }, (s) => s >= 200 && s < 300);
  const gid = ((goal.goal as Body | undefined)?.id ?? goal.id ?? UNKNOWN) as string;
  const greve = ((goal.goal as Body | undefined)?.revision ?? goal.revision ?? 0) as number;
  const G = `/companion/goals/${gid}`;
  await step('POST /companion/goals same requestKey', 'POST', '/companion/goals', {
    requestKey: '5e5e5e5e-5e5e-4e5e-8e5e-5e5e5e5e5e5e', title: 'Ship the report', request: 'Prepare the quarterly report.', outcome: 'A reviewed report.', acceptanceCriteria: ['Figures checked'], priority: 1,
  }, below500);
  await step('GET /companion/goals after', 'GET', '/companion/goals', undefined, is(200));
  await step('GET /companion/goals/:id', 'GET', G, undefined, is(200));
  await step('GET /companion/goals/unknown', 'GET', `/companion/goals/${UNKNOWN}`, undefined, is(404));
  await step('GET /companion/goals/not-a-uuid', 'GET', '/companion/goals/x', undefined, is(422));
  await bob('GET /companion/goals/:id other owner', 'GET', G, undefined, is(404));
  const patched = await take('PATCH /companion/goals/:id priority', 'PATCH', G, { expectedRevision: greve, priority: 2 }, is(200));
  const prev = ((patched.goal as Body | undefined)?.revision ?? patched.revision ?? greve) as number;
  await step('PATCH /companion/goals/:id nothing', 'PATCH', G, { expectedRevision: greve }, is(400));
  await step('PATCH /companion/goals/:id stale', 'PATCH', G, { expectedRevision: greve + 99, priority: 3 }, below500);
  await step('GET /companion/goals/:id/actions', 'GET', `${G}/actions`, undefined, is(200));
  await step('GET /companion/goals/:id/incidents', 'GET', `${G}/incidents`, undefined, is(200));
  await step('GET /companion/goals/:id/reports', 'GET', `${G}/reports`, undefined, is(200));
  await step('GET /companion/reports', 'GET', '/companion/reports', undefined, is(200));
  await step('GET /companion/instructions', 'GET', '/companion/instructions', undefined, is(200));
  await step('DELETE /companion/instructions/unknown', 'DELETE', `/companion/instructions/${UNKNOWN}`, undefined, below500);
  await step('GET /companion/goals/:id/sessions/unknown', 'GET', `${G}/sessions/${UNKNOWN}`, undefined, is(404));
  await step('POST /companion/goals/:id/sessions bad body', 'POST', `${G}/sessions`, { surprise: true }, is(400));
  await step('POST /companion/goals/unknown/sessions bad body', 'POST', `/companion/goals/${UNKNOWN}/sessions`, {}, is(400));
  await step('POST /companion/goals/:id/messages bad body', 'POST', `${G}/messages`, { message: '' }, is(400));
  await step('POST /companion/goals/:id/messages unknown session', 'POST', `${G}/messages`, { requestKey: UNKNOWN2, sessionId: UNKNOWN, message: 'Status?' }, below500);
  await step('POST /companion/goals/:id/adopt bad body', 'POST', `${G}/adopt`, { expectedRevision: 0 }, is(400));
  await step('POST /companion/goals/:id/adopt unknown session', 'POST', `${G}/adopt`, { expectedRevision: greve, sessionId: UNKNOWN, purpose: 'Watch it' }, below500);
  await step('POST /companion/goals/:id/control unknown session', 'POST', `${G}/control`, { sessionId: UNKNOWN, state: 'paused' }, below500);
  await step('POST /companion/goals/:id/control bad state', 'POST', `${G}/control`, { sessionId: UNKNOWN, state: 'stopped' }, is(422));
  await step('POST /companion/goals/:id/incident-decision unknown', 'POST', `${G}/incident-decision`, { incidentId: UNKNOWN, expectedRevision: greve }, below500);
  await step('PUT /companion/goals/:id/authorization bad profile', 'PUT', `${G}/authorization`, { expectedRevision: greve, profile: { surprise: true } }, is(400));
  const authorized = await take('PUT /companion/goals/:id/authorization none', 'PUT', `${G}/authorization`, { expectedRevision: prev, profile: null }, below500);
  const arev = ((authorized.goal as Body | undefined)?.revision ?? authorized.revision ?? prev) as number;
  await step('PATCH /companion/goals/:id cancel', 'PATCH', G, { expectedRevision: arev, state: 'cancelled' }, is(200));
  await step('GET /companion/goals/:id final', 'GET', G, undefined, is(200));
}
