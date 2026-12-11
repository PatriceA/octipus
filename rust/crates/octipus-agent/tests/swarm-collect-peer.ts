/**
 * Node side of tests/swarm_collect_parity.rs: runs the collected-result
 * formatting (src/core/swarm/collect-tool.ts `formatCollectedResults`,
 * swarm-tool.ts `formatChildResult`, attempt-history.ts), the ledger fold
 * (ledger.ts `replayEvents` / `computeReconciliation`) and scripted
 * DetachedChildManager runs (child requests to the user: wake, notices,
 * describeUserRequest) on the input in argv[2] and prints one JSON object.
 *
 *   swarm-collect-peer.ts '<json input>'
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { DetachedChildManager, type ChildRequestSource } from '@/core/agent-worker/detached-child-manager';
import { formatCollectedResults } from '@/core/swarm/collect-tool';
import { computeReconciliation, replayEvents, type SwarmLedgerEvent } from '@/core/swarm/ledger';
import { formatChildResult } from '@/core/swarm/swarm-tool';
import type { ChildResult, PendingChild } from '@/core/swarm/types';

type Op = Record<string, unknown> & { op: string };
interface Scenario { descendants?: Record<string, string>; ops: Op[] }
interface Input {
  format: ChildResult[][];
  ledger: Array<{ events: SwarmLedgerEvent[]; olderThanMs: number; nowMs: number }>;
  detached: Scenario[];
}

const input = JSON.parse(process.argv[2]) as Input;

const format = input.format.map((results) => ({
  collected: formatCollectedResults(results),
  single: results.map(formatChildResult),
}));

const ledger = input.ledger.map(({ events, olderThanMs, nowMs }) => {
  const state = replayEvents(events);
  return {
    nodes: [...state.nodes.values()].sort((a, b) => a.nodeId.localeCompare(b.nodeId)),
    incomplete: state.incomplete,
    actions: computeReconciliation(state, { olderThanMs, nowMs }),
  };
});

async function runScenario(s: Scenario): Promise<unknown[]> {
  type Handler = Parameters<ChildRequestSource['onRequest']>[0];
  type Resolved = Parameters<ChildRequestSource['onResolved']>[0];
  const opened = new Set<Handler>();
  const resolved = new Set<Resolved>();
  const source: ChildRequestSource = {
    onRequest: (h) => { opened.add(h); return () => opened.delete(h); },
    onResolved: (h) => { resolved.add(h); return () => resolved.delete(h); },
  };
  const isDescendant = (agentId: string, ancestorId: string): boolean => {
    for (let a = s.descendants?.[agentId]; a; a = s.descendants?.[a]) if (a === ancestorId) return true;
    return false;
  };
  const m = new DetachedChildManager('parent', () => 0, () => {}, () => false, { requests: () => source, isDescendant });
  const settle = new Map<string, (r: ChildResult) => void>();
  const out: unknown[] = [];

  const apply = (op: Op): void => {
    switch (op.op) {
      case 'child': {
        const id = op.id as string;
        const promise = new Promise<ChildResult>((resolve) => settle.set(id, resolve));
        const pc: PendingChild = { childId: id, startedAt: Date.now(), taskBrief: 'brief', topic: 't', promise };
        m.registerPendingChild(pc);
        if (typeof op.agent === 'string') pc.agentId = op.agent;
        break;
      }
      case 'settle':
        settle.get(op.id as string)?.({ nodeId: op.id as string, kind: 'subagent', status: 'ok', output: op.output as string,
          usedTokens: 3, durationMs: 0, spawnedChildren: [] });
        break;
      case 'open':
        for (const h of [...opened]) h({ requestId: op.requestId as string, agentId: op.agent as string,
          toolId: op.toolId as string, toolName: op.toolName as string, args: op.args as Record<string, unknown> });
        break;
      case 'resolve':
        for (const h of [...resolved]) h({ requestId: op.requestId as string, agentId: '' });
        break;
      default:
        throw new Error(`unknown op ${op.op}`);
    }
  };

  for (const op of s.ops) {
    if (op.op === 'notices') { out.push(m.takeNotices()); continue; }
    if (op.op === 'collect') {
      const wait = m.collectAll(op.timeoutMs as number, { wakeOnUserRequest: op.wake === true });
      // Let the waits register before the ops that happen during them.
      await new Promise((r) => setImmediate(r));
      for (const d of (op.during as Op[] | undefined) ?? []) {
        if (d.op === 'notices') out.push(m.takeNotices()); else apply(d);
      }
      out.push(formatCollectedResults(await wait));
      continue;
    }
    apply(op);
    // A settled child's result lands in `collected` on the next tick.
    await new Promise((r) => setImmediate(r));
  }
  return out;
}

const detached: unknown[][] = [];
for (const s of input.detached) detached.push(await runScenario(s));

// Exit only once the answer is flushed: a piped stdout drops what is still
// queued past the first pipe-full when process.exit runs.
process.stdout.write(`${JSON.stringify({ format, ledger, detached })}\n`, () => process.exit(0));
