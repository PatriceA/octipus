/**
 * Records `tests/agent_service_node_turns.json`: what Node's gateway sends a
 * webchat socket for two `chat.send` turns, with the socket kept open past
 * `chat.response` (the conformance baseline's client closes on it, so the
 * baseline has no `session.stats` frame), and for a `chat.steer` that reaches
 * the running root (the baseline only has refused steers).
 *
 * Boots the Node backend exactly as a conformance recording does
 * (`conformance/src/run.ts` startStack: throwaway Postgres container, fake
 * provider, fixed environment) and removes it again. Run from the repository
 * root:
 *
 *   node_modules/.bin/tsx --tsconfig tsconfig.json --import ./scripts/md-loader.mjs \
 *     rust/crates/octipus-agent/tests/agent-service-record-peer.ts
 *
 * or `RECORD_AGENT_SERVICE_NODE_FIXTURE=1 cargo nextest run -p octipus-agent
 * --test agent_service node_turns_fixture`. Re-record only when Node's side
 * changes. Deleted with src/ in phase 6 (the fixture stays).
 *
 * Labels, applied before writing: the session ids `<session:a>` /
 * `<session:b>`, the user `<user>`, the socket's connection `<connection>`, every agent/node/worker id `<hex>`, event
 * ids `<id:N>` in arrival order, timestamps `<time>`, durations and latencies
 * `<num>`.
 */
import { writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';

const HERE = import.meta.dirname;
const REPO = resolve(HERE, '../../../..');
const { startStack } = await import(join(REPO, 'conformance/src/run.ts'));

type Frame = Record<string, unknown> & { type: string };

/** Also the Rust replay's script (tests/agent_service.rs reads it from the fixture). */
const SCRIPT = {
  rules: [
    { note: 'The steer is the last user message of the replanned call.', match: { lastUser: '^Keep going\\.$' }, reply: { text: 'Second.' } },
    {
      // Node's last user message is the turn's date header, so match any text.
      note: 'The steered turn: its first call is held so the steer lands while the root runs.',
      match: { anyText: 'Start the work\\.' },
      reply: { text: 'First.', delayMs: 3000 },
      times: 1,
    },
    { note: 'Catch-all, as conformance/scenarios/default.json.', match: {}, reply: { text: 'Conformance fake reply.' } },
  ],
};

class Socket {
  frames: Frame[] = [];
  connectionId = '';
  private waiters: Array<{ pred: (f: Frame) => boolean; done: (f: Frame) => void }> = [];
  private ws: WebSocket;

  constructor(url: string) {
    this.ws = new WebSocket(url);
    this.ws.addEventListener('message', (ev) => {
      const f = JSON.parse(String(ev.data)) as Frame;
      this.frames.push(f);
      this.waiters = this.waiters.filter((w) => (w.pred(f) ? (w.done(f), false) : true));
    });
  }

  async open(token: string): Promise<void> {
    await new Promise<void>((ok, fail) => {
      this.ws.addEventListener('open', () => ok());
      this.ws.addEventListener('error', () => fail(new Error('ws error')));
    });
    this.send({ type: 'auth', method: 'session_token', credentials: { token }, clientType: 'webchat', clientVersion: '1.0.0' });
    this.connectionId = String((await this.wait((f) => f.type === 'auth_ok')).connectionId);
    this.send({ type: 'subscribe', patterns: ['*'] });
    await this.wait((f) => f.type === 'permission.pending');
  }

  send(frame: Record<string, unknown>): void {
    this.ws.send(JSON.stringify(frame));
  }

  /** The first frame from `from` on that matches. */
  wait(pred: (f: Frame) => boolean, from = 0, ms = 30_000): Promise<Frame> {
    const hit = this.frames.slice(from).find(pred);
    if (hit) return Promise.resolve(hit);
    return new Promise((done, fail) => {
      const timer = setTimeout(() => fail(new Error(`timed out; frames ${JSON.stringify(this.frames.slice(from))}`)), ms);
      this.waiters.push({ pred, done: (f) => { clearTimeout(timer); done(f); } });
    });
  }

  /** A quiet second, then a ping/pong barrier: everything sent before it has arrived. */
  async settle(): Promise<void> {
    await new Promise((r) => setTimeout(r, 1000));
    const from = this.frames.length;
    this.send({ type: 'ping' });
    await this.wait((f) => f.type === 'pong', from);
  }

  close(): void {
    this.ws.close();
  }
}

const isEvent = (type: string) => (f: Frame) => f.type === 'event' && (f.event as { type: string }).type === type;

function label(frames: Frame[], ids: Record<string, string>): Frame[] {
  let text = JSON.stringify(frames.filter((f) => f.type !== 'pong'));
  const hex = new Set<string>();
  JSON.stringify(frames, (k, v) => {
    if (['agentId', 'nodeId', 'workerId'].includes(k) && typeof v === 'string') hex.add(v);
    return v;
  });
  // Event ids (also a narration's sourceEventId) in arrival order.
  const events = frames.filter((f) => f.type === 'event').map((f, i) => [(f.event as { id: string }).id, `<id:${i + 1}>`] as const);
  for (const [raw, to] of [...Object.entries(ids), ...[...hex].map((h) => [h, '<hex>'] as const), ...events]) text = text.split(`"${raw}"`).join(`"${to}"`).split(raw).join(to);
  const out = JSON.parse(text) as Frame[];
  for (const f of out) {
    if (f.type !== 'event') continue;
    const e = f.event as Record<string, unknown> & { payload: Record<string, unknown> };
    e.timestamp = '<time>';
    if (typeof e.payload.durationMs === 'number') e.payload.durationMs = '<num>';
    const meta = (e.payload.response as { metadata?: Record<string, unknown> } | undefined)?.metadata;
    if (meta && typeof meta.latencyMs === 'number') meta.latencyMs = '<num>';
    const wall = (e.payload.budgets as { wallClockMs?: Record<string, unknown> } | undefined)?.wallClockMs;
    if (wall?.startedAt) wall.startedAt = '<time>';
  }
  return out;
}

const stack = await startStack('agentsvc');
const cleanup = () => stack.cleanup();
process.once('SIGINT', () => void cleanup().finally(() => process.exit(130)));
process.once('SIGTERM', () => void cleanup().finally(() => process.exit(143)));
try {
  stack.provider.load(SCRIPT);
  const api = `${stack.backend.origin}/api`;
  const reg = await fetch(`${api}/auth/register`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ username: 'conformance_user', password: 'TestP@ssw0rd!2024' }),
  });
  const body = (await reg.json()) as { token?: string; user?: { id: string } };
  const token = body.token ?? /session_token=([^;]+)/.exec(reg.headers.get('set-cookie') ?? '')?.[1];
  if (!token || !body.user?.id) throw new Error(`register failed: ${reg.status} ${JSON.stringify(body)}`);
  // conformance/src/scenarios.ts modelSetup: make the bootstrap model row callable.
  const patch = await fetch(`${api}/models/${encodeURIComponent('custom-openai fake-model')}`, {
    method: 'PATCH',
    headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${token}` },
    body: JSON.stringify({
      supportsTools: true, supportsStreaming: true, contextWindow: 128000,
      metadata: { customProvider: { auth: { type: 'bearer' }, pathOverride: '/chat/completions' } },
    }),
  });
  if (patch.status !== 200) throw new Error(`PATCH model: ${patch.status} ${await patch.text()}`);
  const session = async () => {
    const r = await fetch(`${api}/sessions`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${token}` },
      body: JSON.stringify({ channel: 'webchat' }),
    });
    return ((await r.json()) as { id: string }).id;
  };
  const [a, b] = [await session(), await session()];
  const ws = new Socket(stack.backend.origin.replace(/^http/, 'ws') + '/gateway');
  await ws.open(token);

  // Turn A: the baseline's turn, recorded to its session.stats.
  const sendA = { type: 'chat.send', sessionId: a, content: 'Reply with just the word "ok".' };
  let from = ws.frames.length;
  ws.send(sendA);
  await ws.wait(isEvent('session.stats'), from);
  await ws.settle();
  const chat = ws.frames.slice(from);

  // Turn B: a steer while the root's first model call is held.
  const sendB = { type: 'chat.send', sessionId: b, content: 'Start the work.' };
  const steer = { type: 'chat.steer', sessionId: b, content: 'Keep going.', mode: 'steer' };
  from = ws.frames.length;
  ws.send(sendB);
  await ws.wait(isEvent('agent.iteration'), from);
  ws.send(steer);
  await ws.wait(isEvent('session.stats'), from);
  await ws.settle();
  const steered = ws.frames.slice(from);
  ws.close();

  // The steered turn's message rows, oldest first (what item c9da4a2d's prompt composition adds is left out).
  const { adminPsql } = await import(join(REPO, 'conformance/src/db.ts'));
  const sql = `SELECT coalesce(json_agg(json_build_object('role', role, 'content', content,
      'metadata', metadata - 'promptComposition' - 'promptContext') ORDER BY created_at, role DESC), '[]') FROM messages WHERE session_id = '${b}'`;
  const steeredRows = JSON.parse(adminPsql(stack.db.psql, ['-Atc', sql]));
  const ids = { [a]: '<session:a>', [b]: '<session:b>', [body.user.id]: '<user>', [ws.connectionId]: '<connection>' };
  const fixture = {
    note: 'Recorded from Node by tests/agent-service-record-peer.ts; see its header.',
    script: SCRIPT,
    chat: { send: label([sendA], ids)[0], in: label(chat, ids) },
    steered: { send: label([sendB], ids)[0], steer: label([steer], ids)[0], in: label(steered, ids), rows: label(steeredRows, ids) },
    provider: stack.provider.log.filter((e: { api: string }) => e.api === 'openai')// Rules only: Node's last user message is its date header.
      .map((e: { rule: number | null }) => e.rule),
    unmatched: stack.provider.unmatched.length,
  };
  writeFileSync(join(HERE, 'agent_service_node_turns.json'), `${JSON.stringify(fixture, null, 1)}\n`);
  console.log(JSON.stringify({ chat: fixture.chat.in.length, steered: fixture.steered.in.length, provider: fixture.provider }));
} finally {
  await cleanup();
}
// Exit once stdout has drained: under load a pipe holds as little as 8 KiB.
process.stdout.write('', () => process.exit(0));
