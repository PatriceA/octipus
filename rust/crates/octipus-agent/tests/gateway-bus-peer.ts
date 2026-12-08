/**
 * Node side of tests/gateway_bus_parity.rs: runs the ops on stdin through
 * src/core/gateway/event-bus.ts and delta-coalescer.ts and prints one JSON
 * array of answers. The clock is fixed per op; the coalescer's timer never
 * fires (its flushes are explicit ops).
 *
 *   gateway-bus-peer.ts < ops.json   (the ops exceed one argument's size)
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readFileSync } from 'node:fs';
import { DeltaCoalescer } from '@/core/gateway/delta-coalescer';
import { GatewayEventBus } from '@/core/gateway/event-bus';
import type { GatewayEvent, UserGatewayEvent } from '@/core/gateway/protocol';

let now = 0;
Date.now = () => now;
let maxSessions = 500;
const bus = new GatewayEventBus({ maxSessions: () => maxSessions });
const delivered: Array<[string, string]> = [];
const subscriptions = new Map<string, () => void>();
const emitted: unknown[] = [];
const coalescer = new DeltaCoalescer((event) => emitted.push(event), 1e9, 20);

const ids = (events: GatewayEvent[]) => events.map((e) => e.id);
const ops = JSON.parse(readFileSync(0, 'utf8')) as Array<Record<string, unknown>>;
const out: unknown[] = [];
for (const op of ops) {
  now = (op.now as number | undefined) ?? now;
  delivered.length = 0;
  emitted.length = 0;
  const after = op.after as string | undefined;
  switch (op.fn) {
    case 'setMax': maxSessions = op.n as number; out.push({}); break;
    case 'subscribe': subscriptions.set(op.name as string, bus.subscribe(op.pattern as string, (e) => delivered.push([op.name as string, e.id]))); out.push({}); break;
    case 'unsubscribe': subscriptions.get(op.name as string)?.(); out.push({}); break;
    case 'publish': bus.publish(op.event as GatewayEvent); out.push({ delivered: [...delivered] }); break;
    case 'replaySince': { const r = bus.replaySince(op.sessionId as string, after); out.push({ events: ids(r.events), gap: r.gap }); break; }
    case 'getReplay': out.push({ events: ids(bus.getReplay(op.sessionId as string, after)) }); break;
    case 'byPattern': out.push({ events: ids(bus.getReplayByPattern(op.pattern as string, op.sessionId as string, after)) }); break;
    case 'clear': bus.clearReplay(op.sessionId as string); out.push({}); break;
    case 'stats': out.push(bus.getStats()); break;
    case 'delta': coalescer.push(op.event as Omit<UserGatewayEvent, 'id' | 'timestamp'>); out.push({ emitted: [...emitted] }); break;
    case 'flushUser': coalescer.flushUser(op.userId as string); out.push({ emitted: [...emitted] }); break;
    case 'flushAll': coalescer.flushAll(); out.push({ emitted: [...emitted] }); break;
    default: throw new Error(`unknown op ${String(op.fn)}`);
  }
}
console.log(JSON.stringify(out));
