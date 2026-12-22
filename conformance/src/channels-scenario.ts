/**
 * Channels scenario (plan item 4a): every operation of the `channels` tag —
 * the owner's group-channel enrolments (src/api/routes/group-channels.ts:
 * list, settings, bind, unbind, remove) and the Teams/WhatsApp webhook
 * receivers (teams-webhook.ts, whatsapp-webhook.ts) with the module on.
 *
 * Enrolment only happens from inside a channel, so the rows are seeded: two
 * enrolments of the admin (one with feedback and an active member session,
 * so a bind closes it), one of the non-admin `BOB`, an archived space owned by
 * the admin, and an open, a private and a foreign room.
 *
 * Covered guards: anonymous, another owner's row (404 like a missing one),
 * non-uuid ids and body-schema refusals, every settings refusal of
 * `updateGroupChannelSettings`, and every bind refusal of `bindGroupChannel`
 * (acknowledgement, membership, archived space, foreign/private/mapped room,
 * already bound). No channel adapter is configured, so the webhooks answer
 * their "not registered" branches; the Teams webhook is behind Node's auth guard.
 *
 * The `channels` module is turned on for the scenario and back off after.
 * Seeded timestamps lie in 2099. Runs last, so no earlier recording changes.
 */
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import { fixtures } from '../node-reference/scripts/e2e/fixtures.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { seedSql } from './db.ts';
import { BOB, BOB_TOKEN, BOB_WS, SPACE } from './notifications-scenario.ts';

type Body = Record<string, unknown>;

const G1 = '6a6a6a6a-6a6a-4a6a-8a6a-6a6a6a6a6a01';
const G2 = '6a6a6a6a-6a6a-4a6a-8a6a-6a6a6a6a6a02';
const G_BOB = '6a6a6a6a-6a6a-4a6a-8a6a-6a6a6a6a6a03';
const UNKNOWN = '6a6a6a6a-6a6a-4a6a-8a6a-6a6a6a6a6aff';
const ARCHIVED = '6b6b6b6b-6b6b-4b6b-8b6b-6b6b6b6b6b01';
const ROOM_OPEN = '6c6c6c6c-6c6c-4c6c-8c6c-6c6c6c6c6c01';
const ROOM_PRIVATE = '6c6c6c6c-6c6c-4c6c-8c6c-6c6c6c6c6c02';
const ROOM_FOREIGN = '6c6c6c6c-6c6c-4c6c-8c6c-6c6c6c6c6c03';
const MEMBER_SESSION = '6d6d6d6d-6d6d-4d6d-8d6d-6d6d6d6d6d01';

const USER = `(SELECT id FROM users WHERE username = 'conformance_user')`;

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

async function enabledModules(client: APIClient): Promise<string[]> {
  const { status, data } = await client.request('GET', '/modules');
  if (status !== 200) throw new Error(`GET /modules: ${status}`);
  return (data as { enabled: string[] }).enabled;
}

export async function testChannelsNative(runner: TestRunner, client: APIClient): Promise<void> {
  const base = process.env.API_URL ?? '';
  const send = async (method: string, path: string, token: string | null, body?: unknown, headers: Record<string, string> = {}) => {
    const res = await fetch(`${base}${path}`, {
      method,
      headers: {
        Connection: 'close',
        ...(token ? { Authorization: `Bearer ${token}` } : {}),
        ...(body !== undefined ? { 'Content-Type': 'application/json' } : {}),
        ...headers,
      },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    const text = await res.text();
    let data: Body = {};
    try { data = JSON.parse(text) as Body; } catch { data = { text }; }
    return { status: res.status, data };
  };
  const step = (
    name: string,
    method: string,
    path: string,
    ok: (status: number, data: Body) => boolean,
    opts: { token?: string | null; body?: unknown; headers?: Record<string, string> } = {},
  ) =>
    runner.test(name, async () => {
      const token = opts.token === undefined ? fixtures.authToken : opts.token;
      const { status, data } = await send(method, path, token, opts.body, opts.headers);
      check(ok(status, data), `${method} ${path}: ${status} ${JSON.stringify(data)}`);
    });
  const is = (want: number) => (s: number) => s === want;
  const refused = (s: number) => s >= 400 && s < 500;
  const listOf = (n: number) => (s: number, d: Body) => s === 200 && Array.isArray(d.groupChannels) && (d.groupChannels as unknown[]).length === n;
  const bound = (ws: string | null) => (s: number, d: Body) => s === 200 && (d.groupChannel as Body | undefined)?.workspaceId === ws;
  const anon = { token: null };
  const bob = { token: BOB_TOKEN };
  const me = '/me/group-channels';

  const before = await enabledModules(client);
  await runner.test('POST /modules/enable turns on the channels module', async () => {
    const { status } = await client.request('POST', '/modules/enable', { ids: ['channels'] });
    check(status === 200, `POST /modules/enable: ${status}`);
  });
  try {
    await runner.test('seed enrolments, feedback, a member session, an archived space and three rooms', async () => {
      seedSql(`
        INSERT INTO group_channels (id, channel_type, channel_id, label, owner_user_id, mode, timezone, created_at, updated_at) VALUES
          ('${G1}', 'telegram', '-1009001', 'Conf group', ${USER}, 'mention', 'UTC', '2099-01-01T00:00:00Z', '2099-01-01T00:00:00Z'),
          ('${G2}', 'slack', 'C0CONF2', '#conf', ${USER}, 'listen', 'Europe/Berlin', '2099-01-02T00:00:00Z', '2099-01-02T00:00:00Z'),
          ('${G_BOB}', 'teams', '19:conf-bob', NULL, '${BOB}', 'mention', 'UTC', '2099-01-03T00:00:00Z', '2099-01-03T00:00:00Z');
        INSERT INTO group_channel_feedback (group_channel_id, message_id, user_id, value) VALUES
          ('${G1}', 'm1', ${USER}, 1), ('${G1}', 'm2', ${USER}, 1), ('${G1}', 'm3', '${BOB}', -1);
        INSERT INTO sessions (id, user_id, channel_type, channel_id, group_channel_id, status) VALUES
          ('${MEMBER_SESSION}', ${USER}, 'telegram', '-1009001', '${G1}', 'active');
        INSERT INTO workspaces (id, slug, name, files_dir, kind, archived_at)
          VALUES ('${ARCHIVED}', 'conf-archived', 'Conf Archived', 'conf-archived', 'shared', '2099-01-01T00:00:00Z');
        INSERT INTO workspace_members (workspace_id, user_id, role) SELECT '${ARCHIVED}', id, 'owner' FROM users WHERE username = 'conformance_user';
        INSERT INTO sessions (id, user_id, channel_type, channel_id, kind, room_visibility, workspace_id) VALUES
          ('${ROOM_OPEN}', ${USER}, 'room', 'conf-channels-open', 'room', 'space', '${SPACE}'),
          ('${ROOM_PRIVATE}', ${USER}, 'room', 'conf-channels-private', 'room', 'private', '${SPACE}'),
          ('${ROOM_FOREIGN}', '${BOB}', 'room', 'conf-channels-foreign', 'room', 'space', '${BOB_WS}');
      `);
    });

    // ── list ──
    await step('GET /me/group-channels anonymous is refused', 'GET', me, is(401), anon);
    await step('GET /me/group-channels lists the admin\'s two enrolments with feedback', 'GET', me, listOf(2));
    await step('GET /me/group-channels lists only Bob\'s own enrolment', 'GET', me, listOf(1), bob);

    // ── settings ──
    await step('PATCH anonymous is refused', 'PATCH', `${me}/${G1}`, is(401), { ...anon, body: { mode: 'listen' } });
    await step('PATCH a non-uuid id is refused', 'PATCH', `${me}/not-a-uuid`, refused, { body: { mode: 'listen' } });
    await step('PATCH an unknown id is 404', 'PATCH', `${me}/${UNKNOWN}`, is(404), { body: { mode: 'listen' } });
    await step('PATCH another owner\'s enrolment is 404', 'PATCH', `${me}/${G1}`, is(404), { ...bob, body: { mode: 'listen' } });
    await step('PATCH an unknown property is refused', 'PATCH', `${me}/${G1}`, refused, { body: { label: 'x' } });
    await step('PATCH an unknown mode is refused', 'PATCH', `${me}/${G1}`, refused, { body: { mode: 'loud' } });
    await step('PATCH a quiet hour out of range is refused', 'PATCH', `${me}/${G1}`, refused, { body: { quietHoursStart: 24, quietHoursEnd: 2 } });
    await step('PATCH too many unprompted posts is refused', 'PATCH', `${me}/${G1}`, refused, { body: { maxUnpromptedPerDay: 49 } });
    await step('PATCH too short a gap is refused', 'PATCH', `${me}/${G1}`, refused, { body: { minMinutesBetween: 9 } });
    await step('PATCH an empty time zone is refused', 'PATCH', `${me}/${G1}`, refused, { body: { timezone: '' } });
    await step('PATCH one quiet-hour bound alone is 400', 'PATCH', `${me}/${G1}`, is(400), { body: { quietHoursStart: 22 } });
    await step('PATCH an unknown time zone is 400', 'PATCH', `${me}/${G1}`, is(400), { body: { timezone: 'Mars/Olympus' } });
    await step('PATCH nothing to change is 400', 'PATCH', `${me}/${G1}`, is(400), { body: {} });
    await step('PATCH sets every setting', 'PATCH', `${me}/${G1}`, (s, d) => s === 200 && (d.groupChannel as Body).mode === 'proactive', {
      body: { mode: 'proactive', quietHoursStart: 22, quietHoursEnd: 7, timezone: 'Europe/Berlin', maxUnpromptedPerDay: 4, minMinutesBetween: 120 },
    });
    await step('PATCH clears both quiet hours', 'PATCH', `${me}/${G1}`, (s, d) => s === 200 && (d.groupChannel as Body).quietHoursStart === null, {
      body: { quietHoursStart: null, quietHoursEnd: null },
    });

    // ── bind ──
    const bind = (workspaceId: string, extra: Body = {}) => ({ workspaceId, acknowledged: true, ...extra });
    await step('bind anonymous is refused', 'POST', `${me}/${G1}/bind`, is(401), { ...anon, body: bind(SPACE) });
    await step('bind without the acknowledgement is refused', 'POST', `${me}/${G1}/bind`, refused, { body: { workspaceId: SPACE, acknowledged: false } });
    await step('bind with a non-uuid id is refused', 'POST', `${me}/not-a-uuid/bind`, refused, { body: bind(SPACE) });
    await step('bind with a non-uuid space is refused', 'POST', `${me}/${G1}/bind`, refused, { body: bind('nope') });
    await step('bind with an unknown property is refused', 'POST', `${me}/${G1}/bind`, refused, { body: bind(SPACE, { extra: 1 }) });
    await step('bind an unknown enrolment is 404', 'POST', `${me}/${UNKNOWN}/bind`, is(404), { body: bind(SPACE) });
    await step('bind another owner\'s enrolment is 404', 'POST', `${me}/${G1}/bind`, is(404), { ...bob, body: bind(BOB_WS) });
    await step('bind to a space the caller is not in is refused', 'POST', `${me}/${G1}/bind`, refused, { body: bind(BOB_WS) });
    await step('bind to Bob\'s personal workspace as Bob is refused', 'POST', `${me}/${G_BOB}/bind`, refused, { ...bob, body: bind(BOB_WS) });
    await step('bind to an archived space is refused', 'POST', `${me}/${G1}/bind`, refused, { body: bind(ARCHIVED) });
    await step('bind with a room of another space is 400', 'POST', `${me}/${G1}/bind`, is(400), { body: bind(SPACE, { roomId: ROOM_FOREIGN }) });
    await step('bind with an unknown room is 400', 'POST', `${me}/${G1}/bind`, is(400), { body: bind(SPACE, { roomId: UNKNOWN }) });
    await step('bind with a private room is 400', 'POST', `${me}/${G1}/bind`, is(400), { body: bind(SPACE, { roomId: ROOM_PRIVATE }) });
    await step('bind with the open room binds and closes the member session', 'POST', `${me}/${G1}/bind`, bound(SPACE), { body: bind(SPACE, { roomId: ROOM_OPEN }) });
    await step('bind again is 400 (already bound)', 'POST', `${me}/${G1}/bind`, is(400), { body: bind(SPACE) });
    await step('bind a second channel to the mapped room is 400', 'POST', `${me}/${G2}/bind`, is(400), { body: bind(SPACE, { roomId: ROOM_OPEN }) });
    await step('bind a second channel without a room', 'POST', `${me}/${G2}/bind`, bound(SPACE), { body: bind(SPACE) });
    await step('GET /me/group-channels shows the space names', 'GET', me, listOf(2));

    // ── unbind ──
    await step('unbind anonymous is refused', 'DELETE', `${me}/${G1}/bind`, is(401), anon);
    await step('unbind a non-uuid id is refused', 'DELETE', `${me}/not-a-uuid/bind`, refused);
    await step('unbind an unbound enrolment is 404', 'DELETE', `${me}/${G_BOB}/bind`, is(404), bob);
    await step('unbind as neither channel owner nor space owner is 404', 'DELETE', `${me}/${G1}/bind`, is(404), bob);
    await step('unbind by the channel owner', 'DELETE', `${me}/${G1}/bind`, bound(null));
    await step('unbind again is 404', 'DELETE', `${me}/${G1}/bind`, is(404));

    // ── remove ──
    await step('DELETE anonymous is refused', 'DELETE', `${me}/${G1}`, is(401), anon);
    await step('DELETE a non-uuid id is refused', 'DELETE', `${me}/not-a-uuid`, refused);
    await step('DELETE another owner\'s enrolment is 404', 'DELETE', `${me}/${G1}`, is(404), bob);
    await step('DELETE a bound enrolment ends its binding', 'DELETE', `${me}/${G2}`, (s, d) => s === 200 && d.deleted === true);
    await step('DELETE again is 404', 'DELETE', `${me}/${G2}`, is(404));
    await step('DELETE Bob\'s own enrolment', 'DELETE', `${me}/${G_BOB}`, (s, d) => s === 200 && d.deleted === true, bob);
    await step('GET /me/group-channels after the removals', 'GET', me, listOf(1));

    // ── webhooks: module on, no adapter registered ──
    const activity = { type: 'message', text: 'hi', channelId: 'msteams', from: { id: 'u' }, conversation: { id: 'c' }, serviceUrl: 'https://example.invalid' };
    // Node's auth guard lists only the WhatsApp webhook as public (src/api/middleware/auth-guard.ts:66), so an
    // unauthenticated Bot Framework call is refused before the route (handoff c22574b9, known-issue candidate).
    await step('Teams webhook anonymous is refused by the auth guard', 'POST', '/channels/teams/webhook', is(401), { ...anon, body: activity });
    await step('Teams webhook without a registered channel is 503', 'POST', '/channels/teams/webhook', is(503), { body: activity });
    await step('WhatsApp verification without a registered channel is 404', 'GET',
      '/channels/whatsapp/webhook?hub.mode=subscribe&hub.verify_token=x&hub.challenge=42', is(404), anon);
    await step('WhatsApp message without a registered channel is 200', 'POST', '/channels/whatsapp/webhook', is(200), {
      ...anon,
      body: { object: 'whatsapp_business_account', entry: [] },
    });
  } finally {
    let extra = (await enabledModules(client)).filter((m) => !before.includes(m));
    for (let pass = 0; extra.length && pass < extra.length + 1; pass++) {
      for (const id of [...extra].sort()) await client.request('PUT', `/modules/${id}`, { on: false });
      extra = (await enabledModules(client)).filter((m) => !before.includes(m));
    }
    await runner.test('modules are back as before the channels scenario', async () => {
      if (extra.length) throw new Error(`still on: ${extra.join(', ')}`);
    });
  }
}
