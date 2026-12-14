/**
 * Node side of tests/swarm_routing_parity.rs: runs the swarm attempt ladder
 * (`SwarmSpawner.runChildWithRetry`: crash retry, lane backup, contract
 * retries, with `singleSpawnAndRun` scripted exactly as
 * src/core/swarm/contract-retry.test.ts does and the lane backup read from
 * the real `resolveModel` over the registry instance), the scorer gate
 * (`runScorers` and its helpers) and receipts on the ops in argv[2], and
 * prints one JSON array of answers.
 *
 *   swarm-routing-peer.ts '<json ops>'
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { getConfig, refreshConfigKey, resetConfig } from '@/config';
import { buildReceipt, formatReceiptBlock, mergeCounters, type SideEffectCounters } from '@/core/swarm/receipt';
import {
  deriveCodeDiffScorer,
  deriveSchemaScorer,
  formatCommandOutput,
  looksCatastrophic,
  renderContractFeedback,
  runScorers,
  type Scorer,
  type ScorerFailure,
} from '@/core/swarm/scorers';
import { applyScorerVerdict, forkOrOrdinary, preferEarlierAttempt, SwarmSpawner } from '@/core/swarm/spawner';
import type { ChildResult } from '@/core/swarm/types';
import { getModelRegistry } from '@/models/model-registry';

type Script = {
  status: ChildResult['status'];
  used: number;
  failures?: ScorerFailure[];
  notes?: string;
  receipt?: { filesChanged: number; commandsRun: number; toolErrors: number; unavailable?: boolean };
};

function counters(r: NonNullable<Script['receipt']>): SideEffectCounters {
  return {
    toolCalls: 0, filesChanged: r.filesChanged, commandsRun: r.commandsRun, approvalsRequired: 0,
    approvalsDenied: 0, autoApproved: 0, permissionDenials: 0, toolErrors: r.toolErrors, byName: {},
  };
}

function scripted(s: Script, nodeId: string, cap: number): ChildResult {
  return {
    nodeId,
    kind: 'agent',
    status: s.status,
    output: s.status === 'ok' ? 'done' : null,
    usedTokens: s.used,
    durationMs: 0,
    spawnedChildren: [],
    ...(s.notes !== undefined ? { notes: s.notes } : {}),
    ...(s.failures ? { scorerOutcome: { passed: false, ran: s.failures.length, failures: s.failures } } : {}),
    ...(s.receipt
      ? { receipt: buildReceipt({ nodeId, kind: 'agent', status: s.status, counters: s.receipt.unavailable ? null : counters(s.receipt), usedTokens: s.used, tokenCap: cap, durationMs: 0 }) }
      : {}),
  } as ChildResult;
}

async function ladder(op: Record<string, unknown>): Promise<unknown> {
  resetConfig();
  getConfig();
  refreshConfigKey('swarm.contractRetries', op.retries as number);
  const backup = op.backup as null | 'throw' | { id: string; name: string };
  const registry = getModelRegistry() as unknown as { getBackupModelForTopic: (t: string) => Promise<unknown> };
  const lanes: string[] = [];
  registry.getBackupModelForTopic = async (topic: string) => {
    lanes.push(topic);
    if (backup === 'throw') throw new Error('registry down');
    return backup ? { modelId: backup.id, name: backup.name, isEnabled: true } : null;
  };

  const results = op.results as Script[];
  const spawner = new SwarmSpawner({} as never);
  const calls: unknown[] = [];
  (spawner as unknown as { singleSpawnAndRun: unknown }).singleSpawnAndRun = async (
    o: { childModel: string; childModelName: string; route?: string; reason: string; childMessage: string; fork?: { model: string }; ordinary?: { childMessage: string }; budget: { tokens: { cap: number }; wallClockMs: { cap: number } } },
    isCrashRetry: boolean,
  ) => {
    // What the attempt actually runs, as `singleSpawnAndRun` decides it.
    const run = forkOrOrdinary(o);
    calls.push({
      model: o.childModel, name: o.childModelName, route: o.route ?? 'primary', reason: o.reason,
      newNode: isCrashRetry, message: run.childMessage, tokensCap: o.budget.tokens.cap,
      wallS: Math.round(o.budget.wallClockMs.cap / 1000),
      ...(op.fork ? { fork: !!run.fork } : {}),
    });
    const s = results[Math.min(calls.length - 1, results.length - 1)];
    return scripted(s, `n${calls.length}`, o.budget.tokens.cap);
  };
  const abort = new AbortController();
  if (op.aborted) abort.abort();
  const model = op.model as { id: string; name: string };
  const final = await (spawner as unknown as { runChildWithRetry: (o: unknown) => Promise<ChildResult> }).runChildWithRetry({
    parent: { id: 'parent-1', rootSessionId: 's1', signal: abort.signal },
    // 'system' reads the install lane's backup straight from the registry (resolveModel).
    parentContext: { userId: 'system' },
    childDepth: 1, childKind: 'agent', childRole: 'coding',
    childModel: model.id, childModelName: model.name, childLane: 'agents', childTools: [],
    allowBackup: op.allowBackup as boolean,
    budget: {
      tokens: { cap: op.tokenCap as number, used: 0 },
      wallClockMs: { cap: op.wallCapMs as number, startedAt: Date.now() - (op.elapsedMs as number) },
      fanOut: { cap: 4, used: 0 }, depth: 1,
    },
    topicPath: 'coding', subtopic: 'x', brief: { taskBrief: 'write notes.md', topicPath: 'coding' }, briefHash: 'h1',
    childMessage: 'ORIGINAL TASK BODY', reason: 'normal', spawnMode: 'await', worktree: null,
    // A fork seeded on `op.fork`'s model (contract-retry.test.ts's forkOnOtherModel case).
    ...(op.fork ? { fork: { model: op.fork }, ordinary: { childTools: [], childMessage: 'ORDINARY TASK BODY' } } : {}),
  });
  return {
    calls,
    lanes,
    final: {
      nodeId: final.nodeId,
      status: final.status,
      usedTokens: final.usedTokens,
      discardedTokens: final.discardedTokens ?? 0,
      notes: final.notes ?? null,
      failures: final.scorerOutcome?.failures.length ?? null,
      policy: final.appliedRoutePolicy,
    },
  };
}

const ops = JSON.parse(process.argv[2]) as Array<Record<string, unknown>>;
const out: unknown[] = [];
for (const op of ops) {
  switch (op.fn) {
    case 'feedback':
      out.push(renderContractFeedback(op.failures as ScorerFailure[], op.attempt as number, op.max as number));
      break;
    case 'score': {
      const r = op.result as { output: string | null; notes?: string; receipt?: Script['receipt'] & { used: number } };
      const receipt = r.receipt
        ? buildReceipt({ nodeId: 'n', kind: 'agent', status: 'ok', counters: r.receipt.unavailable ? null : { ...counters(r.receipt), byName: (r.receipt as { byName?: Record<string, number> }).byName ?? {} }, usedTokens: 0, tokenCap: 0, durationMs: 0 })
        : undefined;
      out.push(await runScorers(op.scorers as Scorer[], { output: r.output, notes: r.notes, receipt }, { filesTouched: (op.filesTouched as number | null) ?? null }));
      break;
    }
    case 'receipt': {
      const receipt = buildReceipt(op.args as Parameters<typeof buildReceipt>[0]);
      out.push({ receipt, block: formatReceiptBlock(receipt) });
      break;
    }
    case 'merge':
      out.push(mergeCounters(op.a as SideEffectCounters, op.b as SideEffectCounters));
      break;
    case 'verdict':
      out.push(applyScorerVerdict(op.outcome as never, (op.notes ?? undefined) as string | undefined));
      break;
    case 'prefer': {
      const [a, b] = [op.current, op.retried].map((s, i) => scripted(s as Script, `n${i}`, 0));
      out.push(preferEarlierAttempt(a, b));
      break;
    }
    case 'formatOutput':
      out.push(formatCommandOutput(op.stdout as string, op.stderr as string));
      break;
    case 'catastrophic':
      out.push(looksCatastrophic(op.pattern as string));
      break;
    case 'derive':
      out.push({ schema: deriveSchemaScorer(op.schema), codeDiff: deriveCodeDiffScorer(op.shape as string | undefined) });
      break;
    case 'ladder':
      out.push(await ladder(op));
      break;
    default:
      throw new Error(`unknown op ${String(op.fn)}`);
  }
}
// Exit only once the answer is flushed: a piped stdout drops what is still
// queued past the first pipe-full when process.exit runs.
process.stdout.write(`${JSON.stringify(out)}\n`, () => process.exit(0));
