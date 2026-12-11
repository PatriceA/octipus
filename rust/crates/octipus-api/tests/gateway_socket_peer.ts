/**
 * Node side of tests/gateway_socket_parity.rs: runs socket ops (open,
 * frames, client close, clock advance, publishes, resource messages, user
 * closes, snapshot provider states) on stdin through Node's real
 * `GatewayHub` + `ConnectionManager` (src/core/gateway/hub.ts,
 * connection-manager.ts) over fake sockets, with stub credentials:
 * `tok-admin` (u1, admin), `tok-user` (u2), `tok-change` (u3, changed while
 * signing in); workspace hint `bad` is unknown. Prints one JSON object:
 * per op, what each connection received and how it was closed, plus the
 * internal `audit` events; and the connection ids by name.
 *
 * The clock and timers are fake: `advance` moves `Date.now()` and fires due
 * `setTimeout`s.
 *
 *   gateway_socket_peer.ts < ops.json
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readFileSync } from 'node:fs';
import { GatewayHub } from '@/core/gateway/hub';
import type { ConnectionContext } from '@/core/gateway/protocol';
import { markUserChanged } from '@/security/user-change-marks';

type Op = Record<string, any>;
const ops = JSON.parse(readFileSync(0, 'utf8')) as Op[];

let now = 1_700_000_000_000;
Date.now = () => now;
interface Timer { due: number; fn: () => void; cancelled: boolean }
const timers: Timer[] = [];
const g = globalThis as any;
g.setTimeout = (fn: () => void, ms?: number) => {
  const t: any = { due: now + (ms ?? 0), fn, cancelled: false };
  t.unref = () => t; t.ref = () => t; t.hasRef = () => true;
  timers.push(t);
  return t;
};
g.clearTimeout = (t: Timer | undefined) => { if (t) t.cancelled = true; };
g.setInterval = () => ({ unref() {}, ref() {} });
g.clearInterval = () => {};

const hub = new GatewayHub();
const ids = new Map<string, string>();
const inbox = new Map<string, unknown[]>();
const closes = new Map<string, [number | undefined, string | undefined]>();
const audit: unknown[] = [];
hub.eventBus.subscribe('audit', (e) => audit.push(e.payload));
hub.setSessionValidator(async (token) => {
  if (token === 'tok-admin') return { userId: 'u1', username: 'a', isAdmin: true };
  if (token === 'tok-user') return { userId: 'u2', username: 'b', isAdmin: false };
  if (token === 'tok-change') { markUserChanged('u3'); return { userId: 'u3', username: 'c', isAdmin: false }; }
  return null;
});
hub.setWorkspaceResolver(async (_userId, hint) => (hint === 'bad' ? null : `ws-${hint ?? 'default'}`));

let snapshotMode: 'ok' | 'fail' | 'hold' = 'ok';
let snapshot = { requests: [] as unknown[], approvals: [] as unknown[] };
let release: (() => void) | null = null;
let snapshotOn = false;
function enableSnapshot(): void {
  if (snapshotOn) return;
  snapshotOn = true;
  hub.setPendingSnapshotProvider(async () => {
    if (snapshotMode === 'fail') throw new Error('boom');
    if (snapshotMode === 'hold') await new Promise<void>((r) => { release = r; });
    return snapshot;
  });
}

function socket(name: string) {
  const ws = {
    data: {},
    readyState: 1,
    send(payload: string) { if (ws.readyState === 1) inbox.get(name)!.push(JSON.parse(payload)); },
    close(code?: number, reason?: string) {
      if (ws.readyState !== 1) return;
      ws.readyState = 2;
      closes.set(name, [code, reason]);
      // The transport's close callback.
      queueMicrotask(() => { const id = ids.get(name); if (id) hub.connectionManager.handleClose(id, code, reason); });
    },
  };
  return ws;
}

const settle = async () => { for (let i = 0; i < 20; i++) await new Promise((r) => setImmediate(r)); };
const contextOf = (name: string): ConnectionContext | undefined => hub.connectionManager.getConnection(ids.get(name) ?? '')?.context ?? undefined;

const out: unknown[] = [];
for (const op of ops) {
  for (const k of inbox.keys()) inbox.set(k, []);
  closes.clear();
  audit.length = 0;
  let opened: string | null | undefined;
  switch (op.op) {
    case 'open': {
      inbox.set(op.conn, []);
      const id = hub.connectionManager.handleOpen(socket(op.conn) as any, op.ip, op.workspace, op.viewerOnly ? { artifactViewerOnly: true } : undefined);
      if (id) ids.set(op.conn, id);
      opened = id ? op.conn : null;
      break;
    }
    case 'msg': await hub.connectionManager.handleMessage(ids.get(op.conn)!, typeof op.raw === 'string' ? op.raw : JSON.stringify(op.frame)); break;
    case 'close': hub.connectionManager.handleClose(ids.get(op.conn)!, op.code, op.reason); break;
    case 'advance': {
      now += op.ms;
      for (const t of timers.splice(0).sort((a, b) => a.due - b.due)) {
        if (t.cancelled) continue;
        if (t.due <= now) t.fn(); else timers.push(t);
      }
      break;
    }
    case 'publish':
      hub.publishEvent(op.event, op.event.type === 'voice.speak' ? (ctx) => ctx.voiceSessionId === op.event.sessionId : undefined);
      break;
    case 'flush': hub.flushDeltas(); break;
    case 'voice': { const c = contextOf(op.conn); if (c) c.voiceSessionId = op.sessionId; break; }
    case 'resource': hub.publishToResource(op.resource, op.message); break;
    case 'closeUser': hub.connectionManager.closeUserConnections(op.user, op.code, op.reason); break;
    case 'snapshot':
      enableSnapshot();
      snapshotMode = op.mode;
      snapshot = { requests: op.requests ?? [], approvals: op.approvals ?? [] };
      break;
    case 'release': { const r = release as (() => void) | null; release = null; r?.(); break; }
    case 'mark': markUserChanged(op.user); break;
    case 'count': case 'list': break;
    default: throw new Error(`unknown op ${op.op}`);
  }
  await settle();
  const frames: Record<string, unknown[]> = {};
  for (const [k, v] of inbox) if (v.length) frames[k] = v;
  const count = hub.connectionManager.getConnectionCount();
  out.push({
    ...(opened !== undefined ? { opened } : {}),
    frames,
    closes: Object.fromEntries(closes),
    audit: [...audit],
    count: [count.total, count.authenticated, count.preAuth],
    ...(op.op === 'list' ? { active: hub.connectionManager.getActiveConnections().map(c => c.connectionId) } : {}),
  });
}
process.stdout.write(`${JSON.stringify({ results: out, ids: Object.fromEntries(ids) })}\n`);
// Exit once stdout has drained: under load a pipe holds as little as 8 KiB.
process.stdout.write('', () => process.exit(0));
