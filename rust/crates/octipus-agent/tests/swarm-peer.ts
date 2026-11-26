/**
 * Node side of tests/swarm_parity.rs: runs the swarm's error mapping and
 * budget cascade (src/core/swarm/errors.ts, spawn-budget.ts) and the pipeline
 * graph and budget (src/core/agent/pipeline-graph.ts, pipeline-budget.ts) on
 * the ops in argv[2] and prints one JSON array of answers.
 *
 *   swarm-peer.ts '<json ops>'
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { ClassifiedError, FailoverReason, RecoveryAction } from '@/core/errors/classification';
import { pipelineBudget } from '@/core/agent/pipeline-budget';
import {
  compileTemplateToGraph,
  isRetryExhausted,
  type NodeOutcome,
  routeExhausted,
  selectEdge,
  validateGraph,
} from '@/core/agent/pipeline-graph';
import type { StageTemplate } from '@/core/agent/templates';
import {
  BudgetExceededError,
  CascadedCancellationError,
  ChildTimeoutError,
  classifyChildError,
  DriftDetectedError,
  DuplicateSpawnError,
  isCancellationError,
} from '@/core/swarm/errors';
import { deriveChildBudget, InsufficientBudgetError } from '@/core/swarm/spawn-budget';
import type { NodeBudget } from '@/core/swarm/types';
import { QuotaExceededError } from '@/security/quota-error';
import { SpendBudgetExceededError } from '@/security/spend-budget-error';

type Err = Record<string, unknown> & { kind: string };

/** An instance of the class without its message formatter's input shape. */
function bare<T extends Error>(cls: { prototype: T }, name: string, message: string): T {
  return Object.assign(Object.create(cls.prototype), { name, message }) as T;
}

function makeError(e: Err): Error {
  const s = (k: string) => e[k] as string;
  const n = (k: string) => e[k] as number;
  switch (e.kind) {
    case 'budget':
      return new BudgetExceededError({ agentId: s('agentId'), used: n('used'), cap: n('cap'), projected: e.projected as number | undefined });
    case 'drift':
      return new DriftDetectedError({ agentId: s('agentId'), consecutive: n('consecutive'), briefSummary: s('briefSummary') });
    case 'timeout':
      return new ChildTimeoutError({ agentId: s('agentId'), elapsedMs: n('elapsedMs'), capMs: n('capMs') });
    case 'duplicate':
      return new DuplicateSpawnError({ topicPath: s('topicPath'), parentNotice: s('parentNotice') });
    case 'cascaded':
      return new CascadedCancellationError({ agentId: s('agentId'), reason: e.reason as string | undefined });
    case 'quota':
      return bare(QuotaExceededError, 'QuotaExceededError', s('message'));
    case 'spend':
      return bare(SpendBudgetExceededError, 'SpendBudgetExceededError', s('message'));
    case 'classified':
      return new ClassifiedError({ reason: e.reason as FailoverReason, recovery: RecoveryAction.NONE, message: s('message') });
    case 'abort': {
      const err = new Error(s('message'));
      err.name = 'AbortError';
      return err;
    }
    default:
      return new Error(s('message'));
  }
}

const ops = JSON.parse(process.argv[2]) as Array<Record<string, unknown>>;
const out = ops.map((op) => {
  switch (op.fn) {
    case 'classify': {
      const err = makeError(op.error as Err);
      return { status: classifyChildError(err), cancellation: isCancellationError(err), message: err.message };
    }
    case 'derive': {
      const p = op.parent as { cap: number; used: number; depth: 0 | 1 | 2 };
      const parent: NodeBudget = {
        tokens: { cap: p.cap, used: p.used },
        wallClockMs: { cap: 0, startedAt: 0 },
        fanOut: { cap: 0, used: 0 },
        depth: p.depth,
      };
      try {
        const b = deriveChildBudget(parent, op.childDepth as 1 | 2);
        return { parentCap: parent.tokens.cap, tokens: b.tokens.cap, wallMs: b.wallClockMs.cap, fanOut: b.fanOut.cap, depth: b.depth };
      } catch (err) {
        if (!(err instanceof InsufficientBudgetError)) throw err;
        return { parentCap: parent.tokens.cap, error: err.message, available: err.available };
      }
    }
    case 'graph': {
      const graph = compileTemplateToGraph(op.stages as StageTemplate[]);
      const traversals = new Map(Object.entries(op.traversals as Record<string, number>));
      const outcomes: NodeOutcome[] = ['ok', 'qa_pass', 'qa_fail', 'audit_gate_failed', 'loop_next', 'loop_done', 'error'];
      const routes = graph.nodes.flatMap((n) =>
        outcomes.map((o) => {
          const e = selectEdge(graph, n.key, o, traversals);
          return {
            from: n.key,
            outcome: o,
            edge: e ? `${e.from}->${e.to}:${e.condition}` : null,
            exhausted: routeExhausted(graph, n.key, o, traversals),
          };
        }),
      );
      return {
        graph,
        errors: validateGraph(graph),
        routes,
        retryExhausted: graph.nodes.map((n) => isRetryExhausted(graph, n.key, traversals)),
      };
    }
    case 'validate':
      return validateGraph(op.graph as Parameters<typeof validateGraph>[0]);
    case 'pipelineBudget': {
      const b = pipelineBudget(
        { metadata: op.metadata } as Parameters<typeof pipelineBudget>[0],
        op.nodes as Parameters<typeof pipelineBudget>[1],
        op.items as Parameters<typeof pipelineBudget>[2],
        op.defaultPool as number,
      );
      const { byItem: _, ...rest } = b;
      return rest;
    }
    default:
      throw new Error(`unknown op ${String(op.fn)}`);
  }
});
console.log(JSON.stringify(out));
