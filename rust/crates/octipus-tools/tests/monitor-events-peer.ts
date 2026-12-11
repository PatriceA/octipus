/**
 * Node side of `rust_created_event_monitor_misses_events_until_nodes_refill`
 * (tests/monitor_parity.rs): Node's real gateway subscriber
 * (`startMonitors`, src/core/monitors/service.ts) driven one step per stdin
 * line, so the test can create a monitor through Rust in between.
 *
 *   start          subscribe and run the first tick, then print `ready`
 *   publish <json> publish the gateway event, print `published true` once Node
 *                  reads its candidates (it matches), `published false` if not in 2 s
 *   tick           run one `tickMonitors` (refills `eventTypes`), print `ticked`
 *
 * Only event matching runs: `due` and `pending` answer nothing, so no seeded
 * monitor is checked or delivered, and the 5 s timer is not armed (each tick
 * is the test's). `pending` is the tick's last query, so its call ends a tick.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { createInterface } from 'node:readline';
import { closeDb, initializeDb } from '@/db/postgres';
import { getGatewayHub } from '@/core/gateway/hub';
import type { GatewayEvent } from '@/core/gateway/protocol';
import { monitorRepository } from '@/db/repositories/monitor-repository';
import { startMonitors, stopMonitors, tickMonitors } from '@/core/monitors/service';

await initializeDb();
let tickDone: () => void = () => {};
monitorRepository.due = async () => [];
monitorRepository.pending = async () => { tickDone(); return []; };
const persisted = monitorRepository.eventCandidates.bind(monitorRepository);
let eventDone: () => void = () => {};
monitorRepository.eventCandidates = async (userId: string) => { const rows = await persisted(userId); queueMicrotask(() => eventDone()); return rows; };

try {
  for await (const line of createInterface({ input: process.stdin })) {
    const [step, ...rest] = line.split(' ');
    if (step === 'start') {
      const realSetInterval = globalThis.setInterval;
      const ticked = new Promise<void>(resolve => { tickDone = resolve; });
      globalThis.setInterval = (() => 0) as unknown as typeof setInterval;
      try { startMonitors(); } finally { globalThis.setInterval = realSetInterval; }
      await ticked;
      console.log('ready');
    } else if (step === 'publish') {
      // A matched event persists through `eventCandidates`; a dropped one never calls it.
      const handled = new Promise<boolean>(resolve => { eventDone = () => resolve(true); setTimeout(() => resolve(false), 2000); });
      getGatewayHub().eventBus.publish(JSON.parse(rest.join(' ')) as GatewayEvent);
      console.log(`published ${await handled}`);
    } else if (step === 'tick') {
      await tickMonitors();
      console.log('ticked');
    }
  }
} finally {
  stopMonitors();
  await closeDb();
}
// Exit once stdout has drained: under load a pipe holds as little as 8 KiB.
process.stdout.write('', () => process.exit(0));
