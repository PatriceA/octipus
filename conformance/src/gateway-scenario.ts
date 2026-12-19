/**
 * Gateway scenario: every client → server and server → client message type of
 * contract/ws-messages.schema.json that the e2e suites leave out (plan item
 * #76, 3j). The `gateway` and `gateway-ws` suites cover auth, chat.send,
 * command and subscribe; this one covers the rest on `/gateway`:
 *
 * - the handshake refusal (`auth_error`), `ping`/`pong`, `unsubscribe`, a
 *   refused resource subscribe and the `subscribed` acknowledgement;
 * - the agent frames on an idle session: `agent.stop`, `approval.respond`,
 *   `permission.respond` (with its `permission.pending` re-snapshot),
 *   `session.stop` (`session.stopped` events), `replay` (empty, after an
 *   event, a foreign session), `chat.steer` refused, `chat.interject` (a side
 *   answer from the fake provider), `voice.set`;
 * - a seeded space `conf-gateway` with one note: `space.subscribe`,
 *   `file.leases`, the live document (`doc.join`/`update`/`awareness`/`leave`
 *   from two tabs, the note archived at the end → `doc.sync`, `doc.update`, `doc.awareness`, `doc.saved`,
 *   `doc.proposals`, `doc.status`, `doc.closed`, `doc.error`), and a room
 *   (`room.subscribe`/`post`/`read`/`typing`/`cancel_queued`/`unsubscribe` →
 *   `room.posted`, `room.catchup`);
 * - `remote.frame` while visiting is off (`remote.event` with the refusal).
 *
 * Not reachable from here: `remote.link` (needs a linked federation host) and
 * `events_dropped` (Node declares it but never sends it; asserted absent). See
 * the item #76 handoff.
 *
 * Every socket ends with a ping/pong barrier, so frames the server sent before
 * it are recorded whatever the scheduling. `ping` is answered by the hub
 * directly, so frames a handler sends after an await (presence) are waited
 * for explicitly. Runs after vault-native; last.
 */
import * as encoding from 'lib0/encoding';
import * as Y from 'yjs';
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import { fixtures } from '../node-reference/scripts/e2e/fixtures.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { GatewayWSClient, type WsFrame } from '../node-reference/scripts/e2e/ws-client.ts';
import { PSQL_ENV, scenarioPsql, seedSql } from './db.ts';
import { BOB_TOKEN } from './notifications-scenario.ts';
import { unrecorded } from './recorder.ts';

type Body = Record<string, unknown>;

export const GW_SPACE = '3a3a3a3a-3a3a-4a3a-8a3a-3a3a3a3a3a3a';
const GW_NOTE = '3b3b3b3b-3b3b-4b3b-8b3b-3b3b3b3b3b3b';
const GW_PROPOSAL = '3c3c3c3c-3c3c-4c3c-8c3c-3c3c3c3c3c3c';
const MISSING = '3f3f3f3f-3f3f-4f3f-8f3f-3f3f3f3f3f3f';
const NOTE_BODY = '# Gateway plan\n\nfirst line\n';

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

const b64 = (u: Uint8Array) => Buffer.from(u).toString('base64');
const unb64 = (s: string) => new Uint8Array(Buffer.from(s, 'base64'));

/** A y-protocols awareness update of one client (`encodeAwarenessUpdate`'s wire format). */
function awarenessUpdate(client: number, clock: number, state: unknown): string {
  const enc = encoding.createEncoder();
  encoding.writeVarUint(enc, 1);
  encoding.writeVarUint(enc, client);
  encoding.writeVarUint(enc, clock);
  encoding.writeVarString(enc, JSON.stringify(state));
  return b64(encoding.toUint8Array(enc));
}

/** Every frame of a socket's life, for the `events_dropped` absence check. */
const seen: WsFrame[] = [];

async function open(token: string | null = fixtures.authToken, subscribe = true): Promise<GatewayWSClient> {
  const ws = new GatewayWSClient({ token, skipAutoSubscribe: !subscribe });
  // Every inbound frame, awaited or not, for the events_dropped check.
  const inner = ws as unknown as { handleIncoming(data: string): void };
  const handle = inner.handleIncoming.bind(ws);
  inner.handleIncoming = (data) => {
    try {
      seen.push(JSON.parse(data) as WsFrame);
    } catch {
      // not JSON: the client reports it
    }
    handle(data);
  };
  await ws.connect();
  if (subscribe) await ws.waitFor((f) => f.type === 'permission.pending', 5_000);
  return ws;
}

/** Ping/pong barrier: everything the server sent before the pong has arrived. */
async function settle(ws: GatewayWSClient): Promise<void> {
  ws.send({ type: 'ping' });
  await ws.waitFor((f) => f.type === 'pong', 5_000);
}

async function closeAll(...sockets: GatewayWSClient[]): Promise<void> {
  for (const ws of sockets) {
    await settle(ws);
    ws.close();
  }
}

const eventOf = (f: WsFrame) => (f as unknown as { event: { id: string; type: string; payload: Body } }).event;

/** The agents table's ids (psql, not recorded). */
const agentIds = (): string[] => scenarioPsql(['-At', '-c', 'SELECT id FROM agents ORDER BY id']).split('\n').filter(Boolean);

/**
 * KI #61: no step here starts an agent (Node and Rust: 0 new rows in 20 isolated seeded recordings). A full run once
 * recorded one extra agent and audit row from here on, so an agent row appearing during this scenario is an earlier
 * scenario's late work or a defect: fail naming it, instead of a bare count drift in this and every later recording.
 */
export function newAgentsError(before: readonly string[], after: readonly string[], describe: (ids: string[]) => string): string | null {
  const extra = after.filter((id) => !before.includes(id));
  return extra.length ? `agent rows appeared during gateway-native: ${describe(extra)}` : null;
}

export async function testGatewayNative(runner: TestRunner, client: APIClient): Promise<void> {
  // Only the runner has a database (unit tests drive this scenario over fake transports).
  const agentsBefore = process.env[PSQL_ENV] ? agentIds() : null;
  const base = process.env.API_URL ?? '';
  const space = { 'X-Octipus-Workspace': GW_SPACE };
  const send = async (method: string, path: string, body?: unknown, headers: Record<string, string> = {}) => {
    const res = await fetch(`${base}${path}`, {
      method,
      headers: {
        Connection: 'close',
        Authorization: `Bearer ${fixtures.authToken}`,
        ...(body !== undefined ? { 'Content-Type': 'application/json' } : {}),
        ...headers,
      },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    const text = await res.text();
    return { status: res.status, data: (text ? JSON.parse(text) : null) as Body };
  };

  await runner.test('seed a space with a note and a pending edit proposal', async () => {
    const admin = "(SELECT id FROM users WHERE username = 'conformance_user')";
    const q = (s: string) => `'${s.replace(/'/g, "''")}'`;
    seedSql(`
      INSERT INTO workspaces (id, slug, name, files_dir, kind) VALUES ('${GW_SPACE}', 'conf-gateway', 'Conf Gateway', 'conf-gateway', 'shared');
      INSERT INTO workspace_members (workspace_id, user_id, role) SELECT '${GW_SPACE}', id, 'owner' FROM users WHERE username = 'conformance_user';
      INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256)
        VALUES ('${GW_NOTE}', ${admin}, '${GW_SPACE}', 'gateway-plan', 'Gateway plan', ${q(NOTE_BODY)}, encode(sha256(convert_to(${q(NOTE_BODY)}, 'UTF8')), 'hex'));
      INSERT INTO note_edit_proposals (id, note_id, workspace_id, user_id, base_body, base_sha256, body)
        VALUES ('${GW_PROPOSAL}', '${GW_NOTE}', '${GW_SPACE}', ${admin}, ${q(NOTE_BODY)}, encode(sha256(convert_to(${q(NOTE_BODY)}, 'UTF8')), 'hex'), ${q(`${NOTE_BODY}proposed line\n`)});
    `);
  });

  // ── handshake and connection frames ──

  await runner.test('auth with a bad token is answered auth_error and closed', async () => {
    const ws = new WebSocket(fixtures.gatewayUrl);
    const frames: Body[] = [];
    const closed = new Promise<number>((resolve) => ws.addEventListener('close', (ev) => resolve(ev.code)));
    ws.addEventListener('message', (ev) => frames.push(JSON.parse(String(ev.data)) as Body));
    await new Promise<void>((resolve, reject) => {
      ws.addEventListener('open', () => resolve());
      ws.addEventListener('error', () => reject(new Error('ws error')));
    });
    ws.send(JSON.stringify({ type: 'auth', method: 'session_token', credentials: { token: 'not-a-session' }, clientType: 'webchat', clientVersion: '1.0.0' }));
    const code = await Promise.race([closed, new Promise<number>((r) => setTimeout(() => r(-1), 5_000))]);
    check(frames.some((f) => f.type === 'auth_error'), `frames ${JSON.stringify(frames)}`);
    check(code !== -1, 'socket not closed after auth_error');
  });

  await runner.test('ping is answered pong with the server time', async () => {
    const ws = await open();
    ws.send({ type: 'ping' });
    const pong = await ws.waitFor((f) => f.type === 'pong', 5_000);
    check(typeof pong.serverTime === 'string', JSON.stringify(pong));
    await closeAll(ws);
  });

  await runner.test('subscribe to a foreign resource is refused, unsubscribe drops the patterns', async () => {
    const ws = await open();
    ws.send({ type: 'subscribe', resources: [`artifact:${MISSING}`] });
    const err = await ws.waitFor((f) => f.type === 'error', 5_000);
    check(err.code === 'FORBIDDEN', JSON.stringify(err));
    ws.send({ type: 'unsubscribe', patterns: ['*'] });
    // Unsubscribed from every event: a session.stop is no longer delivered to this tab.
    const { data } = await client.request<{ id: string }>('POST', '/sessions', { channel: 'webchat' });
    // The stop is handled after an awaited access check, so the pong of `settle` can overtake it. An unrecorded
    // watcher tab waits for its `session.stopped`; without it a late event reaches the next test's socket.
    const watcher = await unrecorded(() => open());
    ws.send({ type: 'session.stop', sessionId: data.id });
    await watcher.waitForEvent('session.stopped', 5_000, (p) => p?.sessionId === data.id);
    await settle(ws);
    await unrecorded(() => closeAll(watcher));
    await closeAll(ws);
  });

  // ── agent frames on an idle session ──

  let sessionId = '';
  await runner.test('agent.stop, approval.respond and permission.respond for unknown ids are refused', async () => {
    const ws = await open();
    ws.send({ type: 'agent.stop', agentId: MISSING });
    check((await ws.waitFor((f) => f.type === 'error', 5_000)).code === 'AGENT_NOT_FOUND', 'agent.stop');
    ws.send({ type: 'approval.respond', requestId: MISSING, response: 'yes', approved: true });
    const approval = await ws.waitFor((f) => f.type === 'error', 5_000);
    check(String(approval.code).startsWith('APPROVAL_'), JSON.stringify(approval));
    ws.send({ type: 'permission.respond', requestId: MISSING, approved: false });
    check((await ws.waitFor((f) => f.type === 'error', 5_000)).code === 'PERMISSION_ERROR', 'permission.respond');
    await ws.waitFor((f) => f.type === 'permission.pending', 5_000);
    await closeAll(ws);
  });

  await runner.test('session.stop publishes session.stopped and replay serves the missed events', async () => {
    const { data } = await client.request<{ id: string }>('POST', '/sessions', { channel: 'webchat' });
    sessionId = data.id;
    const ws = await open();
    ws.send({ type: 'session.stop', sessionId });
    const first = eventOf(await ws.waitForEvent('session.stopped', 5_000));
    check(first.payload.stopped === 0 && first.payload.droppedQueued === 0, JSON.stringify(first));
    ws.send({ type: 'session.stop', sessionId });
    const second = eventOf(await ws.waitForEvent('session.stopped', 5_000));
    ws.send({ type: 'replay', sessionId, afterEventId: first.id });
    const replay = await ws.waitFor((f) => f.type === 'replay', 5_000);
    const ids = (replay.events as Array<{ id: string }>).map((e) => e.id);
    check(replay.gap === false && ids.includes(second.id) && !ids.includes(first.id), JSON.stringify(replay));
    ws.send({ type: 'replay', sessionId });
    const empty = await ws.waitFor((f) => f.type === 'replay', 5_000);
    check(empty.gap === true && (empty.events as unknown[]).length === 0, JSON.stringify(empty));
    ws.send({ type: 'replay', sessionId: MISSING, afterEventId: first.id });
    check((await ws.waitFor((f) => f.type === 'error', 5_000)).code === 'SESSION_NOT_FOUND', 'replay of a missing session');
    await closeAll(ws);
  });

  await runner.test('another user cannot stop, replay or steer the session', async () => {
    const ws = await open(BOB_TOKEN);
    ws.send({ type: 'session.stop', sessionId });
    check((await ws.waitFor((f) => f.type === 'error', 5_000)).code === 'SESSION_NOT_FOUND', 'session.stop');
    ws.send({ type: 'replay', sessionId, afterEventId: 'x' });
    check((await ws.waitFor((f) => f.type === 'error', 5_000)).code === 'SESSION_NOT_FOUND', 'replay');
    ws.send({ type: 'chat.steer', sessionId, content: 'steer', mode: 'steer' });
    check((await ws.waitFor((f) => f.type === 'error', 5_000)).code === 'SESSION_NOT_FOUND', 'chat.steer');
    await closeAll(ws);
  });

  await runner.test('chat.steer with mode steer on an idle session is refused', async () => {
    const ws = await open();
    ws.send({ type: 'chat.steer', sessionId, content: 'Keep going.', mode: 'steer' });
    const delivery = await ws.waitFor((f) => f.type === 'chat.delivery', 5_000);
    check(delivery.outcome === 'refused' && delivery.mode === 'steer', JSON.stringify(delivery));
    await closeAll(ws);
  });

  await runner.test('chat.interject answers a side question as a chat.message event', async () => {
    const ws = await open();
    ws.send({ type: 'chat.interject', sessionId, content: 'Side question: what is two plus two?' });
    const msg = eventOf(await ws.waitForEvent('chat.message', 30_000));
    check(msg.payload.sideChannel === true && String(msg.payload.content).includes('side question:'), JSON.stringify(msg));
    await closeAll(ws);
  });

  await runner.test('voice.set on and off', async () => {
    const ws = await open();
    ws.send({ type: 'voice.set', sessionId, on: true });
    ws.send({ type: 'voice.set', sessionId, on: false });
    ws.send({ type: 'voice.set', sessionId: MISSING, on: false });
    await closeAll(ws);
  });

  // ── a space: subscription, file leases, the live document ──

  await runner.test('space.subscribe acknowledges, file lease changes arrive as file.leases', async () => {
    const ws = await open();
    ws.send({ type: 'space.subscribe', spaceId: MISSING });
    check((await ws.waitFor((f) => f.type === 'error', 5_000)).code === 'FORBIDDEN', 'foreign space');
    ws.send({ type: 'space.subscribe', spaceId: GW_SPACE });
    const ack = await ws.waitFor((f) => f.type === 'subscribed', 5_000);
    check(JSON.stringify(ack.resources) === JSON.stringify([`space:${GW_SPACE}`]), JSON.stringify(ack));
    await ws.waitForEvent('space.presence', 5_000); // published after the ack (see room.presence below)
    const taken = await send('POST', `/spaces/${GW_SPACE}/file-leases`, { path: 'plan.md' });
    check(taken.status === 200 || taken.status === 201, `lease ${taken.status} ${JSON.stringify(taken.data)}`);
    const leases = await ws.waitFor((f) => f.type === 'file.leases', 5_000);
    check((leases.leases as unknown[]).length === 1, JSON.stringify(leases));
    const released = await send('DELETE', `/spaces/${GW_SPACE}/file-leases?path=plan.md`);
    check(released.status === 200, `release ${released.status}`);
    const after = await ws.waitFor((f) => f.type === 'file.leases', 5_000);
    check((after.leases as unknown[]).length === 0, JSON.stringify(after));
    await closeAll(ws);
  });

  await runner.test('live document: join, update, awareness, save, proposals, status, leave, close', async () => {
    const a = await open();
    const b = await open();
    a.send({ type: 'doc.join', noteId: MISSING });
    check((await a.waitFor((f) => f.type === 'doc.error', 5_000)).code === 'NOT_FOUND', 'join of a missing note');
    a.send({ type: 'doc.update', noteId: GW_NOTE, epoch: 'x', update: '' });
    check((await a.waitFor((f) => f.type === 'error', 5_000)).code === 'INVALID_MESSAGE', 'empty update');
    a.send({ type: 'doc.update', noteId: GW_NOTE, epoch: 'x', update: 'AAA=' });
    check((await a.waitFor((f) => f.type === 'doc.error', 5_000)).code === 'NOT_JOINED', 'update before join');

    a.send({ type: 'doc.join', noteId: GW_NOTE });
    const syncA = await a.waitFor((f) => f.type === 'doc.sync', 5_000);
    const doc = new Y.Doc();
    doc.clientID = 4242;
    Y.applyUpdate(doc, unb64(String(syncA.state)));
    check(doc.getText('body').toString() === NOTE_BODY && syncA.readOnly === false, JSON.stringify(syncA));
    b.send({ type: 'doc.join', noteId: GW_NOTE });
    await b.waitFor((f) => f.type === 'doc.sync', 5_000);

    a.send({ type: 'doc.awareness', noteId: GW_NOTE, update: awarenessUpdate(doc.clientID, 1, { cursor: { anchor: 3 }, user: { color: '#336699' } }) });
    const cursor = await b.waitFor((f) => f.type === 'doc.awareness', 5_000);
    check(typeof cursor.update === 'string', JSON.stringify(cursor));

    const before = Y.encodeStateVector(doc);
    doc.getText('body').insert(NOTE_BODY.length, 'live line\n');
    a.send({ type: 'doc.update', noteId: GW_NOTE, epoch: syncA.epoch, update: b64(Y.encodeStateAsUpdate(doc, before)) });
    const relayed = await b.waitFor((f) => f.type === 'doc.update', 5_000);
    check(relayed.epoch === syncA.epoch, JSON.stringify(relayed));
    a.send({ type: 'doc.update', noteId: GW_NOTE, epoch: 'stale-epoch', update: b64(Y.encodeStateAsUpdate(doc, before)) });
    check((await a.waitFor((f) => f.type === 'doc.error', 5_000)).code === 'STALE_EPOCH', 'stale epoch');
    await a.waitFor((f) => f.type === 'doc.sync', 5_000);
    const savedA = await a.waitFor((f) => f.type === 'doc.saved', 10_000);
    await b.waitFor((f) => f.type === 'doc.saved', 10_000);
    check(typeof savedA.revisionId === 'string', JSON.stringify(savedA));

    const rejected = await send('POST', `/notes/proposals/${GW_PROPOSAL}/reject`, undefined, space);
    check(rejected.status === 200, `reject ${rejected.status} ${JSON.stringify(rejected.data)}`);
    const proposals = await a.waitFor((f) => f.type === 'doc.proposals', 5_000);
    check(proposals.pending === 0, JSON.stringify(proposals));
    await b.waitFor((f) => f.type === 'doc.proposals', 5_000);

    check((await send('POST', `/spaces/${GW_SPACE}/archive`)).status === 200, 'archive');
    const ro = await a.waitFor((f) => f.type === 'doc.status', 5_000);
    check(ro.readOnly === true, JSON.stringify(ro));
    await b.waitFor((f) => f.type === 'doc.status', 5_000);
    check((await send('POST', `/spaces/${GW_SPACE}/unarchive`)).status === 200, 'unarchive');
    check((await a.waitFor((f) => f.type === 'doc.status', 5_000)).readOnly === false, 'writable again');
    await b.waitFor((f) => f.type === 'doc.status', 5_000);

    b.send({ type: 'doc.leave', noteId: GW_NOTE });
    // b's leave and a's awareness travel on two sockets: without this barrier the server could read a's frame
    // first and relay it to b, an extra doc.awareness in b's frames (b30540e6). Node handles b's frames in
    // order, so b's pong comes after its leave; ping/pong are not compared.
    await settle(b);
    a.send({ type: 'doc.awareness', noteId: GW_NOTE, update: awarenessUpdate(doc.clientID, 2, { cursor: { anchor: 4 } }) });
    await settle(b);
    const removed = await send('DELETE', `/notes/${GW_NOTE}`, undefined, space);
    check(removed.status === 200, `delete ${removed.status} ${JSON.stringify(removed.data)}`);
    const closed = await a.waitFor((f) => f.type === 'doc.closed', 5_000);
    check(closed.reason === 'archived', JSON.stringify(closed));
    await closeAll(a, b);
  });

  // ── a room ──

  await runner.test('room frames: subscribe, post, command, read, typing, cancel, catch-up, unsubscribe', async () => {
    const created = await send('POST', `/spaces/${GW_SPACE}/rooms`, { title: 'Gateway room', visibility: 'space' });
    check(created.status === 201, `room ${created.status} ${JSON.stringify(created.data)}`);
    const roomId = String(created.data.id);
    const ws = await open();
    ws.send({ type: 'room.subscribe', roomId: MISSING });
    check((await ws.waitFor((f) => f.type === 'error', 5_000)).code === 'FORBIDDEN', 'foreign room');
    ws.send({ type: 'room.typing', roomId });
    check((await ws.waitFor((f) => f.type === 'error', 5_000)).code === 'FORBIDDEN', 'typing before subscribe');
    ws.send({ type: 'room.subscribe', roomId });
    await ws.waitFor((f) => f.type === 'subscribed', 5_000);
    ws.send({ type: 'room.post', roomId, content: 'Hello room', clientId: 'gw-post-1' });
    const posted = await ws.waitFor((f) => f.type === 'room.posted' && f.clientId === 'gw-post-1', 5_000);
    const messageId = String(posted.messageId);
    await ws.waitForEvent('room.message', 5_000);
    ws.send({ type: 'room.post', roomId, content: '/help', clientId: 'gw-post-2' });
    const command = await ws.waitFor((f) => f.type === 'room.posted' && f.clientId === 'gw-post-2', 5_000);
    check(typeof command.commandResult === 'string', JSON.stringify(command));
    ws.send({ type: 'room.read', roomId, messageId });
    await ws.waitForEvent('room.read', 5_000);
    ws.send({ type: 'room.typing', roomId });
    await ws.waitForEvent('room.typing', 5_000);
    ws.send({ type: 'room.cancel_queued', roomId, messageId });
    check((await ws.waitFor((f) => f.type === 'error', 5_000)).code === 'NOT_QUEUED', 'cancel of a message that is not queued');
    ws.send({ type: 'room.post', roomId, content: 'Second post', clientId: 'gw-post-3' });
    await ws.waitFor((f) => f.type === 'room.posted' && f.clientId === 'gw-post-3', 5_000);
    ws.send({ type: 'room.unsubscribe', roomId });
    ws.send({ type: 'room.subscribe', roomId, afterMessageId: messageId });
    const catchup = await ws.waitFor((f) => f.type === 'room.catchup', 5_000);
    check((catchup.messages as unknown[]).length === 1 && catchup.hasMore === false, JSON.stringify(catchup));
    // Each subscribe publishes room.presence after a name lookup, so after its own reply: waited for, not raced.
    await ws.waitForEvent('room.presence', 5_000);
    await ws.waitForEvent('room.presence', 5_000);
    await closeAll(ws);
  });

  // ── federation ──

  await runner.test('remote.frame while visiting is off comes back as a remote.event refusal', async () => {
    const ws = await open();
    ws.send({ type: 'remote.frame', remoteSpaceId: MISSING, frame: { type: 'ping' } });
    const refusal = await ws.waitFor((f) => f.type === 'remote.event', 5_000);
    check((refusal.event as Body).type === 'error', JSON.stringify(refusal));
    await closeAll(ws);
  });

  await runner.test('no events_dropped frame was sent', async () => {
    check(!seen.some((f) => f.type === 'events_dropped'), 'events_dropped received');
  });

  // Not a runner step: a passing run records exactly what the baseline has; a failing one records this as its crash.
  if (!agentsBefore) return;
  const extra = newAgentsError(agentsBefore, agentIds(), (ids) => scenarioPsql(['-At', '-c',
    `SELECT json_agg(json_build_object('id', id, 'status', status, 'role', role, 'source', source, 'session', session_id, 'parent', parent_agent_id, 'created', created_at) ORDER BY created_at) FROM agents WHERE id IN (${ids.map((id) => `'${id.replace(/'/g, "''")}'`).join(', ')})`]).trim());
  if (extra) throw new Error(extra);
}
