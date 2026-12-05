import type { ContextTurnHandle } from '@/core/context-hooks';
import { EGRESS_ROLE_CHAIN_KEY, withEgressRoleChain } from '@/security/egress-policy';
import { executionEnvironmentFor, pathInEnvironment } from '@/security/execution-environments';
import { recordSkippedAttempt, runDelegationAttempt, type DelegationAttempt } from './attempt-history';
import { routeAroundUnavailable, routeMismatchMessage } from './lane-availability';
import { isConcurrencyLimitError } from '@/core/errors/concurrency-limit';
import { getConfig } from '@/config';
import type { AnyAgentWorker } from '@/core/agent-manager';
import { getAgentManager } from '@/core/agent-manager';
import { isResumableCliModel } from '@/core/cli-agent-factory';
import { sessionRepository } from '@/db/repositories/session-repository';
import { isPlanMode, stripMutatingTools } from '@/core/agent/plan-mode';
import type { AgentWorker, ToolHandler } from '@/core/agent-worker';
import { FORK_KEY, FORK_REFUSED_TOOLS_KEY, type ForkSeed, forkAllowed, forkRefusedTools, forkTaskMessage } from './fork';
import { FILE_CHANGES_REFUSED_KEY } from '@/core/tool-executor';
import type { GatewayHub } from '@/core/gateway/hub';
import { getGatewayHub } from '@/core/gateway/hub';
import { getAgentHooks } from '@/core/agent/hooks';
import { buildSecurityReminder, guardInput } from '@/core/agent/input-guard';
import { estimateToolSchemaTokens, logPromptComposition } from '@/core/agent/prompt-budget';
import { formatCriticalRules, getRoleConfig, getToolsForRole } from '@/core/agent/roles';
import { applyToolCap, isSmallModel } from '@/core/agent/small-model';
import type { AgentRole } from '@/core/agent/types';
import { stageChildMetadata } from '@/core/agent/worker-spawner';
import { countChangedFiles, snapshotWorkspace, type WorkspaceSnapshot } from '@/core/agent/workspace-snapshot';
import { recordSwarmSpawn } from '@/core/telemetry';
import { withSpan } from '@/core/tracing';
import type { AgentContext } from '@/core/types';
import { agentRepository } from '@/db/repositories/agent-repository';
import { verificationEvidenceRepository } from '@/db/repositories/verification-evidence-repository';
import { getModelRegistry } from '@/models/model-registry';
import type { SpaceRole } from '@/db/schema/organizations';
import { resolveModel } from '@/models/resolve-model';
import { getTopicConfig } from '@/models/topic-config';
import { premiseNoteFor } from '@/core/premise';
import { WorkspaceFS } from '@/security/workspace-fs';
import { withoutPersonalOnlyTools } from '@/security/space-tools';
import { randomUUID } from 'node:crypto';
import { getCLIToolConfig, isCLIProvider, resolveCliModelEntry } from '@/core/cli-agent-factory';
import {
  attemptTreeOf,
  createWorktree,
  finishWorktree,
  gitTopLevelOf,
  hasTrackedChanges,
  inheritedTreeMetadata,
  recordAttemptTree,
  releaseWorktree,
  removeWorktree,
  type WorktreeHandle,
  worktreeCwdOverride,
  worktreesRoot,
} from './worktree';

/**
 * The directories a premise check may look in for a user's workspace.
 *
 * The dev-mode project comes first: it is where the child actually runs (its
 * CLI cwd and `shell__run` both resolve there), so a brief naming
 * `sidecar/tests/x.ts` relative to that project must be checked against it.
 * Checking only the per-user sandbox told a QA child its real subject file was
 * missing and to stop. Mirrors `premiseRoots` in `worker-spawner.ts`.
 * Best-effort: a resolution failure means no check, never a failed spawn.
 */
export async function premiseRootsFor(context: AgentContext): Promise<string[]> {
  const roots: string[] = [];
  const projectPath = await devProjectPathForSession(context.sessionId);
  if (projectPath) roots.push(projectPath);
  if (!context.userId) return roots;
  try {
    roots.push(WorkspaceFS.forAgent(context).root);
  } catch {
    /* no sandbox root resolvable — the project path (if any) still counts */
  }
  return roots;
}
import { formatDateTimeContext } from '@/utils/date-context';
import { coreLogger } from '@/utils/logger';
import { taskFingerprint as _taskFingerprint, getCallGraph } from './call-graph';
import {
  BudgetExceededError,
  CascadedCancellationError,
  ChildTimeoutError,
  classifyChildError,
  DuplicateSpawnError,
  isCancellationError,
} from './errors';
import { getSwarmLedger } from './ledger';
import { swarmNodeRepository } from './node-repository';
import { buildReceipt } from './receipt';
import {
  deriveCodeDiffScorer,
  deriveSchemaScorer,
  deriveToolOutageScorer,
  renderContractFeedback,
  scorerEnvironmentError,
  runScorers,
  type Scorer,
  type ScorerContext,
  type ScorerOutcome,
} from './scorers';
import { buildSiblingScopeBrief, recordChildScope } from './session-scope';
import {
  deriveChildBudget,
  InsufficientBudgetError,
  MIN_CHILD_TOKENS,
  MIN_RETRY_WALL_MS,
  poolSpend,
  shouldWarnBudget,
  syncParentTokenUsage,
} from './spawn-budget';
import { lookupCacheHit } from './spawn-cache';
import {
  checkConcurrency,
  checkDepth,
  checkFanOut,
  checkSameRole,
  denialResult as denialResultFn,
} from './spawn-validator';
import { asLane } from '@/core/agent/lane-intent';
import type { ToolAdvertisement } from '@/core/agent-base';
import { applyRoleFit, buildDelegationGuidance } from './swarm-tool';
import { clampToRoleLimits, spawnRefusal } from '@/core/agent/role-registry';
import { isProviderQuotaError } from '@/core/errors/classification';
import { inheritScope, writesWithheld } from '@/core/agent/context';
import { withUntrustedGuidance } from '@/security/untrusted-envelope';
import {
  type AgentNode,
  type ChildResult,
  type ChildResultStatus,
  getLevelDefault,
  type NodeBudget,
  type PendingChild,
  type PlanStep,
  type SpawnChildParams,
  type TaskBrief,
} from './types';

/** Re-exported (moved into `call-graph.ts` in Phase 2). */
export const taskFingerprint = _taskFingerprint;

/**
 * Upper bound on `taskBriefPreview` length, both in the DB column and on
 * the wire (WS swarm.node_spawned event). The swarm-tree "view brief"
 * modal reads this verbatim, so the slice must be wide enough to carry a
 * real brief — earlier the WS event was sliced to 200 chars, which made
 * the UI brief look truncated until a REST reload.
 */
export const TASK_BRIEF_PREVIEW_MAX = 4000;

/**
 * Per-entry cap on `TaskBrief.ancestry`. The chain is at most a couple of
 * levels deep (depth ≤ 2), so this keeps the "why" block a few lines long.
 */
export const ANCESTRY_ENTRY_MAX = 300;

function clipAncestryEntry(entry: string): string {
  const flat = entry.trim().replace(/\s+/g, ' ');
  return flat.length > ANCESTRY_ENTRY_MAX ? `${flat.slice(0, ANCESTRY_ENTRY_MAX - 1)}…` : flat;
}

/**
 * The ancestor task briefs a spawning agent carries in its context metadata
 * (`taskAncestry`, root-most first). The root has none: its "brief" is the
 * user request, which the child already sees verbatim.
 */
function readTaskAncestry(metadata: Record<string, unknown> | undefined): string[] {
  const raw = metadata?.taskAncestry;
  return Array.isArray(raw) ? raw.filter((e): e is string => typeof e === 'string') : [];
}

/**
 * A child's context-hook record (`contextForAgentStart`), one per child
 * whatever its attempts: every attempt spreads the same `opts`, which copies
 * this reference.
 */
interface ChildContextHooks {
  turn: ContextTurnHandle | null;
  /** A fork's hooks, run once when an attempt runs as the ordinary child (`forkOrOrdinary`); the block. */
  forOrdinary?: () => Promise<string>;
}

/** Options accepted by spawnChild internally — extends the tool params. */
export interface SpawnChildInternalOpts {
  dispatchId?: string;
  /**
   * The parent's fork seed, taken when `spawn_child` was called, before any
   * await: by the time the spawn body reaches it, a detached spawn has
   * returned and the parent may have moved on (swarm/fork.ts).
   */
  forkSeed?: ForkSeed;
  /** Used by `escalate_to_other_lane` to pick a different expert. */
  excludeExpertId?: string;
  /** Tag logged on spawn — distinguishes normal spawns from escalation. */
  reason?: 'normal' | 'escalation' | 'retry';
  /**
   * The RESOLVED root agent tier for this turn, threaded down from
   * `createSpawnChildTool`. Only `resolveChildRole` reads it, to decide whether
   * the deterministic role-fit rewrite applies (it is a small-model workaround).
   *
   * Threaded rather than re-derived: `resolvePromptTier` already resolved
   * it once for this turn, using the model's `metadata.paramCount` when the id
   * carries no size tag. Deriving it a second time from the id alone would give
   * a different answer for the same model.
   */
  rootIsLite?: boolean;
  /**
   * Called with the child's agent id each time an attempt's worker is spawned
   * (a retry spawns a new worker under a new id). A detached spawn uses it to
   * map its handle to the live worker for `steer_child`.
   */
  onWorkerStarted?: (agentId: string) => void;
}

/**
 * The key a CLI child continues its vendor session under:
 * `<parent scope>><child role>:<task id>`, or undefined when no scope is safe.
 *
 * The parent scope keeps unrelated parents in one root session from resuming
 * each other's task sessions:
 *  - a keyed parent (a depth-1 child spawned with its own `resumeKey`) scopes
 *    by that key, so grandchildren carry the full lineage;
 *  - a ROOT parent scopes by its role. Never an agent or node id: the root is
 *    a new worker every turn, and a root re-spawning the same task in a LATER
 *    turn has to land on the same key;
 *  - any other parent has no stable identity, and its role alone would let
 *    unrelated same-role parents collide, so its children do not resume.
 */
export function childResumeKey(parentContext: AgentContext, parent: AgentNode, childRole: AgentRole, taskId: string): string | undefined {
  const parentKey = (parentContext.metadata as Record<string, unknown> | undefined)?.resumeKey;
  if (typeof parentKey === 'string' && parentKey) return `${parentKey}>${childRole}:${taskId}`;
  if (parent.kind === 'root') return `${parent.role}>${childRole}:${taskId}`;
  coreLogger.info({ parentNodeId: parent.id, childRole }, 'resumeKey ignored: an unkeyed non-root parent has no stable scope — child starts cold');
  return undefined;
}

/**
 * Splits a keyed child's system prompt at VOLATILE_MARKER. Deliberately no
 * timestamp: the stable prefix before it stays byte-identical across runs.
 */
const KEYED_CHILD_VOLATILE_MARKER = '\n\nCURRENT DATE/TIME: as stated in the task message.';

/**
 * `SwarmSpawner` — Phase 2 full implementation.
 *
 * Responsibilities:
 *  - Depth enforcement: depth 0→1 (Agent), 1→2 (Subagent), 2→throw.
 *    Subagent receives no `spawn_child` (hard leaf).
 *  - Per-turn fan-out cap enforced against `parent.budget.fanOut`.
 *  - Full budget cascade via `deriveChildBudget` — child's cap is the min of
 *    `LEVEL_DEFAULT[depth]` and `parent.remaining - RESERVE`. Enforced in
 *    `AgentWorker.run()` pre-LLM-call check (see agent-worker.ts::loop).
 *  - Cycle protection via `SwarmCallGraph` — fingerprint set + ancestor-chain.
 *  - Permission intersection: `child.allowedToolIds = parent.allowedToolIds ∩ roleTools`.
 *  - Model tier clamp (Q1) via `costPerInputToken + costPerOutputToken`.
 *  - Concurrency pre-check (Q3) against `config.agent.maxConcurrentAgents`.
 *  - Result cache (Q4) scoped to `rootSessionId`.
 *  - Failure recovery per §Failure Modes:
 *      provider_error → 1 retry on same node
 *      tool_error (crash) → 1 retry on new node
 *      others → surface as ChildResult.status; parent LLM decides
 *  - `parentAgentId` + `AbortSignal` chain → AgentManager.spawn.
 *  - Emit `swarm.node_spawned` / `swarm.node_completed`.
 */
export class SwarmSpawner {
  private _hub: GatewayHub | null;
  /**
   * Nodes that have already warned about their pool. One warning per node, not
   * one per spawn: the narration bridge renders every `swarm.budget_warning`
   * into a line for the user, and a parent that keeps spawning past the
   * threshold would narrate the same sentence on each one.
   *
   * Pruned when a node reaches a terminal status. The spawner is a
   * process-lifetime singleton, so an id added and never removed is a leak that
   * grows with every run the process serves.
   */
  private readonly budgetWarned = new Set<string>();

  constructor(hub?: GatewayHub) {
    this._hub = hub ?? null;
  }

  private get hub(): GatewayHub {
    if (!this._hub) this._hub = getGatewayHub();
    return this._hub;
  }

  /**
   * Say so, once, when a node's token pool crosses the warning threshold.
   *
   * Best-effort by construction: a warning that could fail a spawn would be
   * worse than no warning at all.
   */
  private emitBudgetWarning(node: AgentNode): void {
    if (!shouldWarnBudget(node.budget)) return;
    if (this.budgetWarned.has(node.id)) return;
    const { cap, used } = node.budget.tokens;
    this.budgetWarned.add(node.id);
    try {
      this.hub.publishEvent({
        type: 'swarm.budget_warning',
        source: `swarm:${node.id}`,
        userId: node.userId,
        sessionId: node.rootSessionId,
        payload: {
          nodeId: node.id,
          depth: node.depth,
          role: node.role,
          tokensUsed: used,
          tokenCap: cap,
          remaining: Math.max(0, cap - used),
        },
      });
    } catch (err) {
      coreLogger.debug({ err, nodeId: node.id }, 'budget warning not published');
    }
  }

  // ── Public API ─────────────────────────────────────────────────────

  /**
   * Spawn a child agent and await its result. Returns a structured
   * `ChildResult` the parent LLM can synthesize against.
   *
   * Thin wrapper around `spawnChildInner` that runs the dispatch waterfall:
   * `spawn:before` (may rewrite nothing, but may DENY or substitute a result)
   * and `spawn:after` on every exit path. The wrapper exists so the many
   * return points inside the spawn body stay untouched — every one of them
   * still reports exactly once.
   */
  async spawnChild(
    parent: AgentNode,
    params: SpawnChildParams,
    parentContext: AgentContext,
    internal: SpawnChildInternalOpts = {},
  ): Promise<ChildResult> {
    const hooks = getAgentHooks();
    const childDepth = parent.depth + 1;
    const startedAt = Date.now();

    let childRole: AgentRole;
    try {
      childRole = this.resolveChildRole(params, internal.rootIsLite);
    } catch (err) {
      // A malformed spawn reports too: `spawn:after` is the seam subscribers
      // count on, and this throw happens before `spawn:before` could fire.
      await hooks.fire('spawn:after', {
        parentNodeId: parent.id,
        childRole: params.role ?? 'general',
        childDepth,
        status: 'failed',
        reason: (err as Error)?.message,
        durationMs: Date.now() - startedAt,
      });
      throw err;
    }
    // Resolved ONCE. The inner body resolves again from `params`, so the
    // role-fit rewrite (and its log line) must already be baked in here.
    const spawnParams = { ...params, role: childRole };

    const before = await hooks.fireWaterfall('spawn:before', {
      parentNodeId: parent.id,
      parentRole: parent.role,
      childDepth,
      childRole,
      topicPath: this.buildTopicPath(parent.topicPath, params.topic, params.subtopic),
      planned: !!params.plan?.length,
      agent: {
        userId: parentContext.userId,
        sessionId: parentContext.sessionId,
        role: parent.role,
        metadata: parentContext.metadata as Record<string, unknown> | undefined,
      },
    });

    const reportAfter = (status: 'completed' | 'denied' | 'failed', reason?: string) =>
      hooks.fire('spawn:after', {
        parentNodeId: parent.id,
        childRole,
        childDepth,
        status,
        reason,
        durationMs: Date.now() - startedAt,
      });

    if (before.shortCircuit) {
      const sc = before.shortCircuit;
      if ('deny' in sc) {
        await reportAfter('denied', sc.deny);
        return this.denialResult(parent, `spawn_child refused by policy: ${sc.deny}`);
      }
      await reportAfter('completed');
      return sc.result as ChildResult;
    }

    let result: ChildResult;
    try {
      result = await withSpan('agent.child', {
        'octipus.agent.parent_id': parent.id,
        'octipus.agent.role': childRole,
        'octipus.agent.depth': childDepth,
        'octipus.agent.planned': !!params.plan?.length,
      }, async (span) => {
        const child = await this.spawnChildInner(parent, spawnParams, parentContext, internal);
        span.setAttributes({ 'octipus.agent.child_status': child.status });
        if (child.status !== 'ok' && child.status !== 'cache_hit') span.failWith(`child_${child.status}`);
        return child;
      });
    } catch (err) {
      await reportAfter('failed', (err as Error)?.message);
      throw err;
    }
    await reportAfter(
      result.status === 'ok' || result.status === 'cache_hit' ? 'completed' : 'failed',
      result.status === 'ok' || result.status === 'cache_hit' ? undefined : result.status,
    );
    return result;
  }

  private async spawnChildInner(
    parent: AgentNode,
    params: SpawnChildParams,
    parentContext: AgentContext,
    internal: SpawnChildInternalOpts = {},
  ): Promise<ChildResult> {
    // ── Depth enforcement (Phase 2) ─────────────────────────────────
    // Agent (depth 1) spawns Subagent (depth 2). Subagent can NOT spawn.
    const depthDenial = checkDepth(parent);
    if (depthDenial) return depthDenial;

    const childDepth: 1 | 2 = (parent.depth + 1) as 1 | 2;
    const childKind: 'agent' | 'subagent' = childDepth === 1 ? 'agent' : 'subagent';
    const childRole = this.resolveChildRole(params, internal.rootIsLite);
    const topicPath = this.buildTopicPath(parent.topicPath, params.topic, params.subtopic);

    // WS4 observability — count spawns that clear the depth gate, by child role,
    // depth, and planned-ness. (Later input-guard/same-role denials are rare;
    // this tracks the fan-out shape well enough for capacity/cost dashboards.)
    // `planned` is the label that shows whether the cheap planner→executor
    // split is actually being exercised — planned=false on every spawn means
    // the executorModel lane is configured but dead.
    recordSwarmSpawn(childRole, childDepth, !!params.plan?.length);

    // ── Same-role guard ─────────────────────────────────────────────
    // At depth 0→1 (Root agent → Agent): Root agent role is unique, so
    // same-role is effectively impossible — but we keep the guard for
    // escalation safety.
    // At depth 1→2 (Agent → Subagent): ALLOWED. Lets a research agent fan
    // out to per-datapoint research subagents (per-page scrape, per-row
    // audit, etc.). The Agent still has to justify it against the
    // "datapoint vs dependency" rule in the role prompt — the system
    // doesn't block the fan-out, but bad uses burn budget fast.
    const sameRoleDenial = checkSameRole(parent, childRole, childDepth);
    if (sameRoleDenial) return sameRoleDenial;

    // ── Runtime role rules ──────────────────────────────────────────
    // A runtime role may say which roles it spawns and which may spawn it, and
    // the child role may have been removed (its plugin disabled) since the
    // parent's menu was built. Either way the spawn is refused by name —
    // never run as some other role.
    const roleDenial = spawnRefusal(parent.role, childRole);
    if (roleDenial) return this.denialResult(parent, `spawn_child refused: ${roleDenial}`);

    // ── Defense-in-depth: guard raw inputs BEFORE composition ───────
    // The composed child message is already guarded downstream, but
    // guarding the inputs here means an injection attempt in
    // `taskBrief`, the inherited `parentSummary` or an ancestry entry is rejected at the
    // boundary — closer to the source, with a more specific error,
    // and before any expensive composition work.
    const rawTaskBrief = params.taskBrief;
    const rawParentSummary =
      ((parentContext.metadata as Record<string, unknown>)?.parentSummary as string) || '';
    const rawAncestry = readTaskAncestry(parentContext.metadata as Record<string, unknown> | undefined);

    for (const [field, value] of [
      ['taskBrief', rawTaskBrief] as const,
      ['parentSummary', rawParentSummary] as const,
      ...rawAncestry.map((entry, i) => [`ancestry[${i}]`, entry] as const),
    ]) {
      if (!value) continue;
      const guard = guardInput(value);
      if (guard.action === 'block') {
        return this.denialResult(
          parent,
          `spawn_child refused: ${field} blocked by input guard ` +
            `(${guard.flags.join(', ')})${guard.blockReason ? `: ${guard.blockReason}` : ''}.`,
        );
      }
    }

    // ── Assemble brief ──────────────────────────────────────────────
    const brief: TaskBrief = {
      originalUserRequest:
        ((parentContext.metadata as Record<string, unknown>)?.originalRequest as string) ||
        rawTaskBrief,
      topicPath,
      parentSummary: rawParentSummary,
      ancestry: rawAncestry,
      taskBrief: rawTaskBrief,
      constraints: params.constraints || [],
      inputArtifacts: [],
      expectedOutput: {
        shape: params.expectedOutput.shape,
        schema: params.expectedOutput.schema,
        maxTokens: params.expectedOutput.maxTokens ?? 2000,
      },
      // Subagent MUST NOT spawn (hard leaf). Tool intersection already drops
      // the tool; the `forbidden` field is belt-and-suspenders for the LLM prompt.
      forbidden: childDepth >= 2 ? ['Do not spawn children'] : [],
      // Explicit execution plan (optional). Presence routes the child to the
      // lane's executorModel and switches it to mechanical-execution mode.
      plan: params.plan,
      // A fork of the same brief is a different child: part of the fingerprint.
      ...(params.fork ? { fork: true } : {}),
    };

    // ── Cycle protection (Phase 2) ──────────────────────────────────
    const graph = getCallGraph(parent.rootSessionId);
    // Lazy-ensure the parent is registered so ancestor-walks work.
    graph.registerRoot({
      id: parent.id,
      topicPath: parent.topicPath,
      role: parent.role,
    });

    let briefHash: string;
    try {
      ({ fingerprint: briefHash } = graph.checkSpawn(parent.id, brief));
    } catch (err) {
      if (err instanceof DuplicateSpawnError) {
        coreLogger.info(
          { parentNodeId: parent.id, topicPath, existing: err.existingNodeId },
          'Swarm duplicate spawn rejected',
        );
        try {
          this.hub.publishEvent({
            type: 'swarm.call_graph_cycle_blocked',
            source: `swarm:${parent.id}`,
            userId: parent.userId,
            sessionId: parent.rootSessionId,
            payload: {
              rootSessionId: parent.rootSessionId,
              parentNodeId: parent.id,
              topicPath,
              existingNodeId: err.existingNodeId,
            },
          });
        } catch { /* best effort */ }
        return {
          nodeId: err.existingNodeId ?? '',
          kind: childKind,
          status: 'cancelled',
          output: null,
          usedTokens: 0,
          durationMs: 0,
          spawnedChildren: [],
          notes: err.parentNotice,
        };
      }
      throw err;
    }

    // `checkSpawn` RESERVED briefHash. Every exit before `register()` (deep in
    // singleSpawnAndRun) must release it, or that brief is wrongly deduped for
    // the rest of the root session. `releaseFingerprint` is a no-op once a node
    // owns the fingerprint, so releasing on the final success path too is safe.
    // Two helpers cover the two exit shapes: `denyAndRelease` for early-return
    // denials, `releaseOnThrow` for an awaited call that rejects.
    const denyAndRelease = <T>(denial: T): T => {
      graph.releaseFingerprint(briefHash);
      return denial;
    };
    const releaseOnThrow = async <T>(fn: () => T | Promise<T>): Promise<T> => {
      try {
        return await fn();
      } catch (err) {
        graph.releaseFingerprint(briefHash);
        throw err;
      }
    };

    // ── Fan-out cap: children of this node running at once ──────────
    const fanOutDenial = checkFanOut(parent, childKind);
    if (fanOutDenial) return denyAndRelease(fanOutDenial);

    // ── Cache lookup (Q4) ───────────────────────────────────────────
    // Note: a cache hit creates no new node and appends no ledger event — the
    // cached node already carries its own spawn+terminal ledger history from
    // its original run, so there is nothing in-flight to reconcile here.
    const cacheHit = await releaseOnThrow(() => lookupCacheHit(parent, briefHash, topicPath, childKind, childDepth, childRole));
    if (cacheHit) {
      this.emitNodeCompleted(parent, cacheHit.completedPayload);
      return denyAndRelease(cacheHit.result);
    }

    // ── Concurrency pre-check (Q3) ──────────────────────────────────
    const agentManager = getAgentManager();
    const maxConcurrent = getConfig().agent.maxConcurrentAgents;
    const concurrencyDenial = checkConcurrency(
      parent,
      childKind,
      agentManager.getRunningCount(),
      maxConcurrent,
    );
    if (concurrencyDenial) return denyAndRelease(concurrencyDenial);

    // ── Budget cascade ──────────────────────────────────────────────
    // Done BEFORE reserving fan-out so a refused spawn doesn't consume a slot.
    // Sync the parent's live token spend into its node budget first: the node's
    // `tokens.used` is otherwise never updated (it stays 0), so the reserve
    // math and `InsufficientBudgetError` guard in `deriveChildBudget` never
    // reflect real consumption. No-op for legacy call sites without a workerRef.
    let budget: NodeBudget;
    try {
      // Inside the try so a throw here also hits the release-and-rethrow below.
      syncParentTokenUsage(parent);
      budget = deriveChildBudget(parent.budget, childDepth);
      // A runtime role's limits only ever lower what the depth default gave.
      const clamped = clampToRoleLimits(childRole, { tokens: budget.tokens.cap, wallClockMs: budget.wallClockMs.cap });
      budget.tokens.cap = clamped.tokens;
      budget.wallClockMs.cap = clamped.wallClockMs ?? budget.wallClockMs.cap;
    } catch (err) {
      if (err instanceof InsufficientBudgetError) {
        coreLogger.warn(
          { parentNodeId: parent.id, available: err.available, minimum: err.minimum },
          'Swarm spawn refused — parent near token exhaustion',
        );
        return denyAndRelease({
          nodeId: '',
          kind: childKind,
          status: 'budget',
          output: null,
          usedTokens: 0,
          durationMs: 0,
          spawnedChildren: [],
          notes: err.message,
        });
      }
      graph.releaseFingerprint(briefHash);
      throw err;
    }

    // The pool is now synced to real spend, so this is the one point in the run
    // where "how much is left" is both accurate and about to matter. The event
    // was declared in the gateway protocol and subscribed by both the websocket
    // route and the persona narration bridge — which carries a `budget_warning`
    // template — and nothing had ever published it, so that narration had never
    // once fired. Found by the generated event matrix.
    this.emitBudgetWarning(parent);

    // ── Permission intersection ─────────────────────────────────────
    const roleTools = getToolsForRole(childRole);

    const maintenanceSession = await sessionRepository.findById(parentContext.sessionId);
    const maintenanceReview = !!maintenanceSession?.context?.companionMaintenance;
    if (maintenanceReview) {
      if (childRole !== 'review') return denyAndRelease(this.denialResult(parent, 'Maintenance delegation supports an independent review role only.'));
      const { getToolRegistry } = await import('@/tools/registry');
      const allowed = new Set(['companion__maintenance_inspect','companion__maintenance_review']);
      roleTools.splice(0,roleTools.length,...getToolRegistry().getToolHandlersForTools(['companion']).filter(tool=>allowed.has(tool.name)));
    }
    let childTools = resolveChildTools(parent.allowedToolIds, roleTools);

    // Plan mode is inherited by every child, at every depth. This is the OTHER
    // spawn path — `spawn_child` comes through here, `worker-spawner` handles
    // the root agent's own workers — and filtering only one of them is
    // filtering neither: an agent short of a tool delegates, which is exactly
    // how a planning turn ended up editing the file it was asked to plan.
    //
    // After `resolveChildTools`, because this is the first point the child's set is final.
    {
      // The row read above for the maintenance check: one read per spawn.
      const planSession = maintenanceSession;
      if (isPlanMode(planSession?.context as { planMode?: boolean } | undefined)) {
        const before = childTools.length;
        childTools = stripMutatingTools(childTools);
        coreLogger.info(
          { role: childRole, from: before, to: childTools.length },
          'Plan mode: file-mutating tools withheld from swarm child',
        );
      }
    }
    // A space child: personal-only tools are withheld, and for a role that
    // cannot write, the file-changing tools too (§5.6) — the same filters as
    // the root and `worker-spawner`. `resolveChildTools` intersects by
    // toolId, so a handler the root dropped would otherwise come back here.
    if (parentContext.space) {
      childTools = withoutPersonalOnlyTools(childTools);
      if (writesWithheld(parentContext.space, parentContext.trigger)) childTools = stripMutatingTools(childTools);
    }

    // Phase 2: register swarm meta-tools on Agent (depth 1) children so they
    // can in turn spawn Subagents. Subagent (depth 2) receives NEITHER —
    // hard leaf per design §Conceptual Model. The child's own AgentNode is
    // built inside `singleSpawnAndRun` using the child agentId (known
    // post-spawn). The swarm tools close over that node by reference so the
    // placeholder id is mutated to the real one before any tool can fire.

    // A fork (swarm/fork.ts) keeps everything above — validation, budget,
    // role bookkeeping, worktree — and swaps what the model sees for the
    // parent's own: its conversation, handlers, advertisement and model. A
    // parent that cannot be forked (a vendor CLI) gets an ordinary child.
    // Never for a child meant to be independent of its parent (`forkAllowed`).
    // Decided before model resolution: only a real fork skips the lane's
    // availability check — a fork that falls back to an ordinary child runs on
    // the lane model and is checked like one.
    const independent = !forkAllowed({ role: childRole, topic: params.topic, maintenanceReview });
    const fork = params.fork && !independent ? internal.forkSeed ?? this.forkSeedOf(parentContext) : undefined;
    if (params.fork && !fork) {
      coreLogger.info({ parentAgentId: parentContext.id, childRole, independent }, 'spawn_child fork: not forkable here; starting an ordinary child');
    }
    const allowBackup = !maintenanceReview && params.routePolicy?.allowBackup !== false;

    // ── Model resolution: the lane is authoritative ──
    // Includes the pre-spawn availability check (lane-availability.ts): a
    // child whose model's breaker is open or whose CLI is not installed starts
    // on the lane backup, or is refused below with the reason.
    const childInSpace = !!parentContext.space;
    const { model: childModel, modelName: childModelName, lane: childLane, systemPrompt, stablePrompt, skillContext, isSmall, routed, fallbackReason, unavailable } = await releaseOnThrow(() =>
      this.resolveChildModel(
        parent.model,
        childRole,
        brief.taskBrief,
        childTools.length > 0,
        !!brief.plan?.length,
        params.topic,
        parentContext.userId,
        childInSpace,
        parentContext.space?.role,
        parentContext.sponsor,
        { allowBackup, skip: !!fork },
      ));

    if (maintenanceReview && isCLIProvider((await resolveModel({userId:parentContext.userId,name:childModelName}))?.provider ?? '')) return denyAndRelease(this.denialResult(parent, 'Maintenance reviewers require a scoped API or local model.'));
    if (params.routePolicy?.primaryModel && ![routed.modelId, routed.name].includes(params.routePolicy.primaryModel)) {
      // A planned child is checked against the executor it runs on; name the
      // lane's primary beside it so the message cannot pass one off as the other.
      const primary = routed.viaExecutor
        ? await resolveModel({ userId: parentContext.userId, topic: childLane, inSpace: childInSpace, spaceRole: parentContext.space?.role, sponsor: parentContext.sponsor }).catch(() => null)
        : null;
      return denyAndRelease(this.denialResult(parent, routeMismatchMessage({
        requested: params.routePolicy.primaryModel, lane: childLane, resolved: routed,
        ...(routed.viaExecutor ? { executorOf: { primary } } : {}),
      })));
    }
    if (unavailable) {
      coreLogger.warn({ parentNodeId: parent.id, lane: childLane, model: routed.modelId, reason: unavailable }, 'Swarm spawn refused — lane model unavailable');
      return denyAndRelease(this.denialResult(parent, `${unavailable}. No child was started; ask the user to fix or rebind the lane.`));
    }

    // Small-tier child: cap the tool surface, mirroring the worker path. Role
    // tool lists are priority-ordered so the core groups survive. Applied here —
    // after resolution (the tier needs the bound model) but BEFORE the skill
    // loader is appended, so the loader can never be the thing the cap drops.
    if (isSmall) {
      childTools = applyToolCap(childTools, getConfig().agent.smallModelMaxTools, {
        role: childRole,
        modelId: childModel,
      });
    }

    // Skill loader (`get_skill`/`list_skills`): the child's Domain Knowledge is
    // injected as an INDEX (name + 1-line desc), and the body is pulled on
    // demand. Native workers get these globally, but they never appear in the
    // child's advertised tool list — and a CLI worker ignores in-process tools
    // entirely (registerTools is a no-op), so without advertising the loader a
    // CLI child sees the index but no way to load a skill. Append them here so
    // both worker kinds see the loader in "Tools available to you"; the CLI
    // child reaches the equivalent `octipus_get_skill` over MCP. Idempotent —
    // registerTool is keyed by name.
    const { buildSkillLoaderHandlers } = await import('@/tools/skill-loader');
    // After the space filter above, so filtered again: `update_skill` is
    // personal-only (and refused at call time in a space regardless).
    childTools.push(...(parentContext.space ? withoutPersonalOnlyTools(buildSkillLoaderHandlers()) : buildSkillLoaderHandlers()));
    if (['qa', 'review'].includes(childRole)) {
      const { buildTestContainerHandlers } = await import('@/tools/test-container');
      childTools.push(...buildTestContainerHandlers());
    }

    // Lazy tool discovery for a swarm child. The root agent has had it since the
    // gate moved off `provider === 'ollama'`, and the pipeline-stage path has it
    // in worker-spawner — `spawn_child` never did, so a child carried its role's
    // entire JSON schema on every call it made. Measured on the arena's model, a
    // root turn dropped from 20,951 to 5,572 prompt tokens on the same split; a
    // child pays the same bill per call and makes more of them.
    //
    // The core set comes from the BRIEF, the same per-message rule the root uses:
    // shrink-only (never grants what `resolveChildTools` did not already allow)
    // and fail-open (a group with no pattern is kept). What is dropped stays
    // registered and reachable through `list_tools`/`describe_tool`.
    //
    // `supportsTools` is not checked here, unlike the other two call sites: a
    // model that cannot call tools gets nothing from either advertisement, so the
    // check would only decide which useless block it carries.
    let childToolAdvertisement: ToolAdvertisement = { mode: 'full' };
    const childCoreToolIds = getRoleConfig(childRole).coreToolIds;
    if (childCoreToolIds !== undefined && getConfig().agent.lazyToolDiscovery && !isSmall) {
      try {
        const { splitRoleTools } = await import('@/core/agent/tool-split');
        const { selectCoreToolIds } = await import('@/core/agent/tool-intent');
        const { buildToolDiscoveryHandlers } = await import('@/tools/tool-discovery');
        const selected = selectCoreToolIds(brief.taskBrief, childCoreToolIds);
        const { longTail } = splitRoleTools(childTools, selected);
        const discoveryHandlers = buildToolDiscoveryHandlers(childTools);
        if (discoveryHandlers.length > 0) {
          childTools.push(...discoveryHandlers);
          childToolAdvertisement = { mode: 'lazy', coreToolIds: selected };
          coreLogger.info(
            { childRole, model: childModel, coreToolIds: selected, roleCoreToolIds: childCoreToolIds,
              longTailCount: longTail.length },
            'Lazy tool discovery enabled for swarm child',
          );
        }
      } catch (err) {
        // A child that advertises everything is the old behaviour, not a failure.
        coreLogger.error({ err, childRole }, 'Lazy tool discovery skipped for swarm child');
      }
    }

    // Logged here, after the cap and the loader push, so `childToolCount` is
    // the surface the child ACTUALLY gets — a diagnostic that reports a
    // different number than the child sees is worse than none.
    coreLogger.info(
      {
        parentNodeId: parent.id,
        parentRole: parent.role,
        childRole,
        roleToolCount: roleTools.length,
        roleToolIds: [...new Set(roleTools.map((t) => t.toolId ?? t.name))],
        parentAllowedToolIdsCount: parent.allowedToolIds.size,
        parentAllowedToolIds: [...parent.allowedToolIds],
        childToolCount: childTools.length,
        smallModelTier: isSmall,
      },
      'Swarm tool-intersection diagnostic',
    );

    // ── Compose child's initial user message from brief ─────────────
    // Include the list of tools available to this child so the agent can
    // reason "can I solve this with my tools before spawning a subagent?"
    // User spec: "any agent should check tools and see if the task can be
    // done with the given ones."
    const availableToolNames = childTools.map((t) => t.name);

    // Plan tool validation (planner→executor split): a plan step may name a tool
    // the child doesn't actually hold — the parent-intersection dropped it, or
    // the planner guessed a name. Cross-check against the child's real toolset.
    // A partially-bad plan still runs (composeChildMessage marks the missing
    // tool so the mechanical executor doesn't blindly call it), but a plan whose
    // EVERY tool-bearing step is unrunnable is denied so the parent re-plans
    // instead of burning a doomed child.
    if (brief.plan?.length) {
      const { missingTools, unrunnable } = planToolGaps(brief.plan, availableToolNames);
      if (unrunnable) {
        // The plan can't run as specified. Deny so the parent re-plans — and go
        // through denyAndRelease so the reserved briefHash fingerprint is freed;
        // otherwise a same-content re-plan hashes identically and is silently
        // blocked as a duplicate, contradicting the "re-plan" advice below.
        return denyAndRelease(
          this.denialResult(
            parent,
            `spawn_child refused: every tool named in the plan is unavailable to the '${childRole}' ` +
              `child (named: ${missingTools.join(', ')}; available: ${availableToolNames.join(', ') || 'none'}). ` +
              `Re-plan using the child's tools.`,
          ),
        );
      }
      if (missingTools.length > 0) {
        // Partially-bad plan still runs; the missing tools are rendered as
        // unavailable in the checklist (composeChildMessage).
        coreLogger.warn(
          { childRole, missingTools, availableToolNames },
          'Plan names tools the child does not have — steps rendered as tool-unavailable',
        );
      }
    }

    // A planned child is a mechanical executor: it does not delegate, so it gets
    // neither the delegation reminder nor the (system-prompt) delegation guidance
    // — and, in singleSpawnAndRun, no spawn/collect meta-tools. Only plan-less
    // depth-1 agents are delegators.
    const canSpawnChildren = childDepth === 1 && !brief.plan?.length;
    const childMessage = composeChildMessage(brief, {
      availableToolNames,
      canSpawnChildren,
      workspaceRoots: await premiseRootsFor(parentContext),
      // Tell the agent it has a cheap executor to plan for — only when its lane
      // actually binds one (getTopicConfig on the child's resolved lane).
      executorModel: canSpawnChildren ? getTopicConfig(childLane).executorModel ?? undefined : undefined,
    });
    // A resume key only matters for a child on a resumable CLI whose parent
    // gives it a stable scope (`childResumeKey`); any other child runs exactly
    // as an unkeyed one.
    const resumeKey = params.resumeKey && isResumableCliModel(childModel)
      ? childResumeKey(parentContext, parent, childRole, params.resumeKey)
      : undefined;
    // Delegation guidance is static, identical for every depth-1 spawn, so it
    // lives in the (cacheable) system prompt instead of every brief (Phase 4).
    //
    // A keyed child puts its brief-selected skills AFTER VOLATILE_MARKER, as
    // the root does with its per-turn blocks: a resumed CLI run re-sends only
    // that tail, and the fingerprint covers what precedes it. The marker line
    // carries no timestamp (the brief has the date), so the prefix stays stable.
    const childSystemPrompt = resumeKey
      ? `${stablePrompt ?? ''}${canSpawnChildren ? `\n\n${buildDelegationGuidance(childRole)}` : ''}${KEYED_CHILD_VOLATILE_MARKER}${skillContext ? `\n\n${skillContext}` : ''}`.trim()
      : canSpawnChildren
        ? `${systemPrompt ?? ''}\n\n${buildDelegationGuidance(childRole)}`.trim()
        : systemPrompt;

    // Context-window gate (RC7): warn if the child's first-turn input already
    // approaches the model's context window — it will truncate or fail before
    // doing any work. Estimate BOTH the system prompt (role prompt + injected
    // skill/domain-knowledge fragments — the larger, more variable part) and the
    // brief; a short brief on a small-context model with big skill blocks is the
    // real risk. Warn-only (per the gate policy); the binding stays authoritative.
    try {
      const boundModel = await getModelRegistry().getModel(childModelName);
      const ctx = boundModel?.contextWindow ?? 0;
      const estTokens = Math.ceil(((childSystemPrompt?.length ?? 0) + childMessage.length) / 4);
      // Break the input down per section. The warning below says "you are over
      // the window"; this says WHICH block to cut, which is the actionable half.
      logPromptComposition(
        {
          role: childRole,
          model: childModel,
          isSmall,
          contextWindow: ctx || undefined,
          toolCount: childTools.length,
          toolSchemaTokens: estimateToolSchemaTokens(childTools),
        },
        { system: [childSystemPrompt ?? ''], brief: [childMessage] },
      );
      if (ctx > 0 && estTokens > ctx * 0.9) {
        coreLogger.warn(
          { childRole, model: childModel, estTokens, contextWindow: ctx },
          'Swarm child first-turn input is at/over the model context window — expect truncation or failure',
        );
      }
    } catch (err) {
      coreLogger.debug({ err, childRole, model: childModel }, 'Context-window gate skipped');
    }

    const guarded = guardInput(childMessage);
    if (guarded.action === 'block') {
      coreLogger.warn(
        { parentId: parent.id, flags: guarded.flags, reason: guarded.blockReason, topicPath },
        'Swarm child brief blocked by input guard',
      );
      return denyAndRelease({
        nodeId: 'blocked',
        kind: childKind,
        status: 'denied',
        output: `Spawn blocked by input guard: ${guarded.blockReason}`,
        usedTokens: 0,
        durationMs: 0,
        spawnedChildren: [],
        notes: `flags: ${guarded.flags.join(',')}`,
      });
    }
    const securityReminder =
      guarded.action === 'warn' ? buildSecurityReminder(guarded.flags) : '';
    // Phase 2.5 — inject sibling scope: files already changed this session (+
    // overlapping siblings' final reports) so this child doesn't clobber prior
    // work unaware.
    const siblingScope = await releaseOnThrow(() => buildSiblingScopeBrief(parent.rootSessionId, { topicPath }));
    const finalChildMessage = [childMessage, guarded.action === 'warn' ? securityReminder : '', siblingScope]
      .filter(Boolean)
      .join('\n\n');

    // ── Context hooks (docs/CONTEXT-HOOKS.md) ───────────────────────
    // Against the child's own brief, under the turn's audience rule
    // (`contextForAgentStart`), after the refusals above. The spawn can still
    // refuse after them (the concurrency limit, a quota or spend budget, the
    // space recheck), and by then showing the block has raised the session's
    // protection level: it has to be raised before the child's model is
    // chosen, and raising it for a passage no model saw is the safe
    // direction. The passages count as read only once a child starts
    // (`accessOnStart`, counted by `bindTurnToAgent`). The block is per
    // task, so it goes in the child's first message — never in its system
    // prompt, the tier cached and shared by every child of the role. Every
    // retry reruns that message (block included). A fork carries its parent's conversation, which already has
    // the parent's blocks: it gets none of its own, unless an attempt runs as
    // the ordinary child instead (`forkOrOrdinary`). Not for a maintenance
    // review, which reviews a proposal with two tools and no user task.
    const childContext: ChildContextHooks = { turn: null };
    let childMessageWithContext = finalChildMessage;
    if (!maintenanceReview) {
      const runHooks = async () => {
        const { contextForAgentStart } = await import('@/core/context-hooks');
        const hooks = await contextForAgentStart({
          event: 'worker_start', userId: parentContext.userId, workspaceId: parentContext.workspaceId ?? null,
          sessionId: parent.rootSessionId, space: parentContext.space, query: params.taskBrief, role: childRole,
          session: maintenanceSession, accessOnStart: true,
        });
        childContext.turn = hooks.turn;
        return hooks.text.trim();
      };
      if (!fork) {
        const block = await runHooks();
        if (block) childMessageWithContext = `${finalChildMessage}\n\n${block}`;
      } else {
        let once: Promise<string> | undefined;
        childContext.forOrdinary = () => (once ??= runHooks());
      }
    }
    const { bindTurnToAgent, finishContextTurn } = await import('@/core/context-hooks');

    // ── Attempt child spawn + run, with bounded retry per §Failure Modes ──
    // The fan-out slot is held while the child runs and freed when it ends, so
    // the cap bounds children running at once (as the delegation prompt says),
    // not spawns per turn: a long turn could otherwise spawn only `cap` children
    // in total, however many had finished.
    parent.budget.fanOut.used++;

    const dispatchId = internal.dispatchId ?? randomUUID();
    const attempts: DelegationAttempt[] = [];
    // The routed model never ran: record it as not started, so the backup
    // attempt carries the reason as its `fallbackReason` like any other fallback.
    if (fallbackReason) {
      await recordSkippedAttempt(attempts, { dispatchId, requestedModel: routed.modelId, selectedModel: routed.modelId,
        selectedModelName: routed.name, route: 'primary', reason: fallbackReason }, parentContext);
    }

    const result = await releaseOnThrow(() => this.runChildWithRetry({
      parent,
      parentContext,
      childDepth,
      childKind,
      childRole,
      childModel: fork?.model ?? childModel,
      childModelName: fork?.modelName ?? childModelName,
      ...(fallbackReason ? { route: 'backup' as const } : {}),
      childLane,
      childTools: fork?.tools ?? childTools,
      childToolAdvertisement: fork ? fork.toolAdvertisement : childToolAdvertisement,
      systemPrompt: fork ? undefined : childSystemPrompt,
      budget,
      topicPath,
      subtopic: params.subtopic,
      brief,
      briefHash,
      childMessage: fork
        ? [forkTaskMessage(params.taskBrief, params.expectedOutput), guarded.action === 'warn' ? securityReminder : ''].filter(Boolean).join('\n\n')
        : childMessageWithContext,
      // What an attempt on another model runs instead: a fork seed belongs
      // to the parent's model, and a vendor CLI cannot be seeded at all.
      ...(fork ? { fork, ordinary: { childTools, childToolAdvertisement, systemPrompt: childSystemPrompt, childMessage: finalChildMessage } } : {}),
      reason: internal.reason ?? 'normal',
      spawnMode: params.mode ?? 'await',
      scorers: params.scorers,
      childIsSmall: isSmall,
      resumeKey,
      // Every attempt reports its worker: the hooks' record counts the tool
      // calls of the attempt that is running, not its root's or siblings'.
      onWorkerStarted: (agentId: string) => {
        bindTurnToAgent(childContext.turn, agentId);
        internal.onWorkerStarted?.(agentId);
      },
      childContext,
      dispatchId,
      allowBackup,
      requestedModel: routed.modelId,
      attempts,
    })).then(
      (done) => {
        // Closed on every way the child ends: answered, failed, cancelled or never started.
        const response = done.output == null ? '' : typeof done.output === 'string' ? done.output : JSON.stringify(done.output);
        void finishContextTurn(childContext.turn, { ...(done.nodeId ? { agentId: done.nodeId } : {}), response, outcome: done.status === 'ok' ? 'success' : done.status });
        return done;
      },
      (err: unknown) => {
        void finishContextTurn(childContext.turn, { outcome: 'error' });
        throw err;
      },
    ).finally(() => {
      parent.budget.fanOut.used = Math.max(0, parent.budget.fanOut.used - 1);
    });

    // Feed the child's actual spend back into the parent's pool accounting so
    // later spawns (and the budget-cascade guard via `syncParentTokenUsage`)
    // see true consumption, not just the parent's own tokens. Only genuinely
    // executed children reach here — cache hits and pre-run denials return
    // early above (no new tokens spent). Single-threaded async, so the
    // read-modify-write is safe across concurrent detached children.
    // `discardedTokens` covers attempts that ran and were thrown away (crash
    // retry, backup model, contract retry). They came out of the same pool as
    // the attempt that survived, so the cascade has to see them.
    parent.budget.childTokensUsed =
      (parent.budget.childTokensUsed ?? 0) +
      (result.usedTokens ?? 0) +
      (result.discardedTokens ?? 0);

    // Phase 2.5 — record this child's touched paths (from its file_change
    // events) + final report so subsequent siblings in the session are warned.
    if (result.nodeId) {
      try {
        const paths: string[] = [];
        for (const { event } of getAgentManager().getEvents(result.nodeId)) {
          const data = event.data as { type?: string; path?: string } | undefined;
          if (event.type === 'action' && data?.type === 'file_change' && data.path) {
            paths.push(data.path);
          }
        }
        const report = typeof result.output === 'string' ? result.output : JSON.stringify(result.output ?? '');
        if (paths.length > 0 || report) {
          recordChildScope(parent.rootSessionId, {
            nodeId: result.nodeId,
            role: childRole,
            topicPath,
            paths,
            report,
          });
        }
      } catch (err) {
        coreLogger.debug({ err, childId: result.nodeId }, 'sibling-scope recording skipped');
      }
    }

    // A spawn that failed inside singleSpawnAndRun (e.g. manager concurrency cap)
    // returns here without ever registering a node — release its reservation.
    // No-op when register() ran (a node owns the fingerprint), so this is safe
    // on the success path too.
    graph.releaseFingerprint(briefHash);
    return result;
  }

  /** The parent run's fork seed, when it is a native worker of this process. */
  forkSeedOf(parentContext: AgentContext): ForkSeed | undefined {
    // Duck-typed: a vendor CLI worker has no conversation of ours to fork.
    const worker = getAgentManager().get(parentContext.id) as Partial<Pick<AgentWorker, 'forkSnapshot'>> | undefined;
    return typeof worker?.forkSnapshot === 'function' ? worker.forkSnapshot() : undefined;
  }

  // ── Child run + retry orchestration ────────────────────────────────

  private async runChildWithRetry(opts: {
    dispatchId: string;
    allowBackup: boolean;
    requestedModel: string;
    route?: 'primary' | 'backup';
    attempts: DelegationAttempt[];
    parent: AgentNode;
    parentContext: AgentContext;
    childDepth: 1 | 2;
    childKind: 'agent' | 'subagent';
    childRole: AgentRole;
    childModel: string;
    /** Row identity of `childModel` (`model_config.name`) — see `AgentContext.modelName`. */
    childModelName: string;
    /** Resolved model lane (expert topic or role default) — the backup binding is keyed on this, not the raw role. */
    childLane: string;
    childTools: ToolHandler[];
    /** What the child ADVERTISES; `childTools` stays the registered set. */
    childToolAdvertisement?: ToolAdvertisement;
    systemPrompt?: string;
    /** A fork of the parent's run (swarm/fork.ts): seeds the worker with its conversation. */
    fork?: ForkSeed;
    /** The ordinary child a fork falls back to on another model (`singleSpawnAndRun`). */
    ordinary?: { childTools: ToolHandler[]; childToolAdvertisement?: ToolAdvertisement; systemPrompt?: string; childMessage: string };
    /** The child's context hooks, shared by every attempt (`ChildContextHooks`). */
    childContext?: ChildContextHooks;
    expertId?: string;
    budget: NodeBudget;
    topicPath: string;
    subtopic: string;
    brief: TaskBrief;
    briefHash: string;
    childMessage: string;
    reason: 'normal' | 'escalation' | 'retry';
    spawnMode: 'await' | 'detach';
    scorers?: Scorer[];
    /**
     * Whether THIS child's own model is in the small tier — it is the one that
     * will choose its subagent's role, so it decides whether the deterministic
     * role-fit rewrite applies to the grandchildren it spawns.
     */
    childIsSmall?: boolean;
    /**
     * Workspace snapshots keyed by the directory measured, each taken ONCE —
     * before the first attempt that measured that directory. Created by
     * `runChildWithRetry` before any attempt and shared by every retry (they
     * all spread `opts`, and a spread copies the Map reference), so a retry's
     * `minFilesChanged` sees the whole child's work, not just its own. Keyed by
     * root because attempts may measure different trees: a CLI attempt its
     * worktree, a native backup the shared project.
     */
    fsBaselines?: Map<string, WorkspaceSnapshot | null>;
    /**
     * This child's own git worktree (`swarm.worktreeIsolation`), created once
     * before the first attempt and carried by every retry (they all spread
     * `opts`), so a retry continues the same tree and the same branch. `null`
     * = decided: the child shares the tree. `undefined` = not decided yet.
     */
    worktree?: WorktreeHandle | null;
    /** Resolved `childResumeKey` for a keyed child on a resumable CLI; unset otherwise. */
    resumeKey?: string;
    /** See `SpawnChildInternalOpts.onWorkerStarted`; every attempt reports. */
    onWorkerStarted?: (agentId: string) => void;
  }): Promise<ChildResult> {
    opts.dispatchId ??= randomUUID();
    opts.requestedModel ??= opts.childModel;
    opts.attempts ??= [];
    opts.allowBackup ??= true;
    opts.fsBaselines ??= new Map();
    if (opts.worktree === undefined) opts.worktree = await this.prepareWorktree(opts);
    const wt = opts.worktree;
    if (!wt) return this.runChildAttempts(opts);
    let result: ChildResult | undefined;
    try {
      result = await this.runChildAttempts(opts);
    } finally {
      // Also on a throw: the child's edits are committed onto its branch
      // rather than left in a directory nothing will look at again.
      await this.settleWorktree(wt, result);
    }
    return result;
  }

  /**
   * Whether this child gets its own worktree, and the worktree if so. Only a
   * coding-role CLI child in a DEV-MODE project that is a git repository root
   * qualifies (never the per-user sandbox): native file tools write through
   * our own queue to the shared tree and stay there. Any failure falls back to
   * the shared tree — isolation is an improvement, never a reason not to run
   * the child.
   *
   * Also skipped when the project has tracked uncommitted changes: the
   * worktree starts at HEAD and would not see them, and the merge back would
   * be skipped as dirty anyway.
   */
  private async prepareWorktree(
    opts: Parameters<SwarmSpawner['runChildWithRetry']>[0],
  ): Promise<WorktreeHandle | null> {
    let enabled = false;
    try {
      enabled = getConfig().swarm?.worktreeIsolation === true;
    } catch {
      enabled = false;
    }
    if (!enabled || opts.childRole !== 'coding') return null;
    const environment = executionEnvironmentFor(opts.parentContext);
    if (environment && (environment.backend !== 'host' || !environment.roots.some(root => pathInEnvironment(root, worktreesRoot())))) {
      coreLogger.info({ environmentId: environment.id, parentNodeId: opts.parent.id }, 'Swarm worktree skipped — its internal directory is outside this environment; native and registered tools stay in the approved project');
      return null;
    }
    // Nested isolation is off: a descendant of a worktree child works in its
    // ancestor's worktree (see `singleSpawnAndRun`), whose settle captures it.
    if (inheritedWorktreeOf(opts.parentContext)) {
      coreLogger.debug({ parentNodeId: opts.parent.id }, 'Swarm worktree skipped — inherits its parent\'s worktree');
      return null;
    }
    try {
      if (!(await isCliModel(opts.childModel, opts.childModelName))) return null;
      const tree = await sharedTreeRoot(opts.parentContext);
      if (!tree?.devProject) {
        coreLogger.debug({ parentNodeId: opts.parent.id }, 'Swarm worktree skipped — not a dev-mode project session');
        return null;
      }
      const repo = await gitTopLevelOf(tree.root);
      if (!repo) {
        coreLogger.debug({ root: tree.root, parentNodeId: opts.parent.id }, 'Swarm worktree skipped — project is not a git repository root');
        return null;
      }
      if (await hasTrackedChanges(repo)) {
        coreLogger.info(
          { repo, parentNodeId: opts.parent.id },
          'Swarm worktree skipped — the project has uncommitted changes a worktree would not see; the child runs on the shared tree',
        );
        return null;
      }
      // Minted here, not the agent id: the agent does not exist yet, and a
      // crash or contract retry runs on a NEW agent that must reuse this tree.
      const id = `c${randomUUID().replace(/-/g, '').slice(0, 20)}`;
      let linkNodeModules = true;
      try {
        linkNodeModules = getConfig().swarm?.worktreeLinkNodeModules !== false;
      } catch {
        linkNodeModules = true;
      }
      return await createWorktree(repo, id, { linkNodeModules });
    } catch (err) {
      coreLogger.warn(
        { err: (err as Error).message, parentNodeId: opts.parent.id, model: opts.childModel },
        'Swarm worktree could not be created — the child runs on the shared tree',
      );
      return null;
    }
  }

  /**
   * Commit, report and (when safe) merge a finished child's worktree, then
   * clean it up. Never throws: a clean-up failure is reported on the result and
   * the worktree is left in place for a human.
   */
  private async settleWorktree(wt: WorktreeHandle, result: ChildResult | undefined): Promise<void> {
    try {
      // Merged only when the child finished `ok` AND that answer came from an
      // attempt that ran in this worktree. A native backup attempt worked on
      // the shared tree; its `ok` says nothing about what is on the branch. A
      // failed or cancelled child's work is still committed on its branch, for
      // a human to judge.
      const ok = result?.status === 'ok';
      const fromThisTree = attemptTreeOf(result) === wt.path;
      const report = await finishWorktree(wt, {
        merge: ok && fromThisTree,
        skipReason: ok ? 'skipped_other_attempt' : 'skipped_status',
        label: result?.nodeId ? `swarm node ${result.nodeId}` : undefined,
      });
      const merged = report.merge === 'merged' || report.merge === 'no_changes';
      const cleaned = await removeWorktree(wt, { merged });
      if (!cleaned.removed) releaseWorktree(wt.id);
      report.branchKept = !cleaned.branchDeleted;
      if (cleaned.keptRef) report.keptRef = cleaned.keptRef;
      coreLogger.info(
        { branch: wt.branch, merge: report.merge, diffStat: report.diffStat, removed: cleaned.removed },
        'Swarm worktree settled',
      );
      if (!result) return;
      result.worktree = report;
      if (result.receipt) result.receipt = { ...result.receipt, worktree: report };
      if (!merged) {
        const where = report.keptRef && report.keptRef !== wt.branch ? `${wt.branch} / ${report.keptRef}` : wt.branch;
        const kept = cleaned.removed ? '' : ` Worktree left at ${wt.path}${cleaned.reason ? ` (${cleaned.reason})` : ''}.`;
        const line = `Work is on branch ${where} (${report.diffStat || 'no diff'}), NOT merged: ${report.merge}${report.mergeDetail ? ` — ${report.mergeDetail}` : ''}.${kept}`;
        result.notes = result.notes ? `${result.notes}\n${line}` : line;
      }
    } catch (err) {
      releaseWorktree(wt.id);
      const line = `Worktree ${wt.path} (branch ${wt.branch}) could not be finalised and was left in place: ${(err as Error).message}`;
      coreLogger.error({ err, path: wt.path, branch: wt.branch }, 'Swarm worktree could not be finalised');
      if (result) result.notes = result.notes ? `${result.notes}\n${line}` : line;
    }
  }

  /** The snapshot of `root` taken before the first attempt that measured it. */
  private async baselineFor(
    opts: Parameters<SwarmSpawner['runChildWithRetry']>[0],
    root: string,
  ): Promise<WorkspaceSnapshot | null> {
    const baselines = (opts.fsBaselines ??= new Map());
    if (!baselines.has(root)) baselines.set(root, await snapshotWorkspace(root, { context: opts.parentContext }));
    return baselines.get(root) ?? null;
  }

  private async runChildAttempts(
    opts: Parameters<SwarmSpawner['runChildWithRetry']>[0],
  ): Promise<ChildResult> {
    // Retry policy (design §Failure Modes):
    //   provider_error → retry once on the SAME spawn attempt (same node).
    //     Cheap: we call `worker.run(childMessage)` again.
    //   tool_error (crash/throw not mapped to provider) → retry once on a
    //     NEW node (fresh agentId, same brief).
    //   Everything else → surface.
    let attemptNewNode = 0;
    const MAX_NEW_NODE_RETRIES = 1;
    let lastResult: ChildResult | null = null;
    /** The model the surviving attempt ran on — not always `opts.childModel`. */
    let survivingModel = opts.childModel;
    let survivingModelName = opts.childModelName;
    let survivingRoute = opts.route ?? 'primary';
    // Every attempt that failed before the one we ultimately return. Without
    // this the retry's clean `ok` is all the parent ever sees, and a run where
    // the first attempt lost every tool it had is indistinguishable from one
    // that worked first time — measured, see docs/plans/quality-loop-status.md.
    const priorFailures: string[] = [];
    // Tokens spent by attempts that are thrown away. Only the RETURNED result's
    // `usedTokens` reaches the parent's pool accounting, so without this a child
    // that took four attempts is charged for one, and the budget cascade grants
    // later siblings a share of tokens that are already gone.
    let discardedTokens = 0;
    const noteFailure = (r: ChildResult): void => {
      const errs = (r.receipt as { sideEffects?: { toolErrors?: number } } | undefined)?.sideEffects
        ?.toolErrors;
      priorFailures.push(
        `${r.status}${errs ? ` after ${errs} failed tool call(s)` : ''}` +
          `${r.notes ? `: ${r.notes.slice(0, 200)}` : ''}`,
      );
    };

    while (attemptNewNode <= MAX_NEW_NODE_RETRIES) {
      const result = await this.singleSpawnAndRun(opts, attemptNewNode > 0);
      lastResult = result;
      if (result.status !== 'tool_error' || attemptNewNode >= MAX_NEW_NODE_RETRIES) {
        break;
      }
      noteFailure(result);
      discardedTokens += result.usedTokens ?? 0;
      // A fresh fan-out allowance for the new node. `handleSpawn` increments
      // `parent.budget.fanOut.used` on the object this budget shares, so a
      // child that spawned its subagents and then crashed was retried with the
      // counter already at cap and every `spawn_child` denied.
      opts.budget.fanOut = { cap: opts.budget.fanOut.cap, used: 0 };
      // Crash retry on new node.
      coreLogger.warn(
        { parentNodeId: opts.parent.id, status: result.status, attempt: attemptNewNode + 1 },
        'Swarm child tool_error — retrying on new node',
      );
      attemptNewNode++;
    }

    // Topic backup model — the Topics page "Backup" binding. When the child
    // still failed on a model/provider error after the retries above, make ONE
    // more attempt on a fresh node bound to the topic's configured backup.
    // Skipped when no backup is bound or it would rerun the same model.
    if (opts.allowBackup && lastResult && (lastResult.status === 'provider_error' || lastResult.status === 'tool_error')) {
      try {
        // The install lane's backup — personal bindings have none (spec §8.2).
        const backup = await resolveModel({ userId: opts.parentContext.userId, topic: opts.childLane, backup: true,
          inSpace: !!opts.parentContext.space, spaceRole: opts.parentContext.space?.role, sponsor: opts.parentContext.sponsor });
        if (backup && (backup.modelId !== opts.childModel || (backup.name && backup.name !== opts.childModelName))) {
          coreLogger.warn(
            { parentNodeId: opts.parent.id, failedModel: opts.childModel, backupModel: backup.modelId, topic: opts.childLane },
            'Swarm child failed on primary model — retrying once on topic backup model',
          );
          // Both the note and the token charge land only once the replacement
          // actually returns. Doing either before the await counts the same
          // attempt twice when the spawn throws, because the catch below hands
          // that same result back as `lastResult`.
          const superseded = lastResult;
          // Same reset as the crash retry: a new node, a new allowance.
          opts.budget.fanOut = { cap: opts.budget.fanOut.cap, used: 0 };
          lastResult = await this.singleSpawnAndRun(
            { ...opts, childModel: backup.modelId, childModelName: backup.name, route: 'backup', reason: 'retry' },
            true,
          );
          survivingModel = backup.modelId;
          survivingModelName = backup.name;
          survivingRoute = 'backup';
          noteFailure(superseded);
          discardedTokens += superseded.usedTokens ?? 0;
        }
      } catch (backupErr) {
        coreLogger.warn(
          { err: backupErr, parentNodeId: opts.parent.id, topic: opts.childRole },
          'Topic backup-model retry failed — surfacing original child result',
        );
      }
    }
    // ── Contract retry ──────────────────────────────────────────────
    // A failed SCORER GATE is the one failure class that is worth re-running
    // with feedback: the child finished, produced something, and missed a
    // check that names exactly what was wrong. Every other retry above is a
    // crash or a provider fault, where there is nothing to tell the next
    // attempt.
    //
    // Deliberately NOT keyed on `status === 'contract_failed'`. A drift abort
    // maps to that same status (`errors.ts:133`) precisely so the crash-retry
    // path would not respawn a wandering child, and blanket-retrying the
    // status would reintroduce that bug from the other side. The gate is the
    // presence of scorer failures, which a drift abort never carries.
    const contractRetry = await this.retryOnContractFailure(
      // On the model that actually produced this result. When the primary died
      // and the topic BACKUP produced the `contract_failed`, re-dispatching on
      // `opts.childModel` runs the corrective attempt on the model that already
      // failed — which then gets discarded as an unrelated failure, a whole
      // child run charged to the parent for nothing.
      { ...opts, childModel: survivingModel, childModelName: survivingModelName, route: survivingRoute },
      lastResult,
      noteFailure,
      // Everything the crash retry and the backup-model attempt already burned.
      // Seeding from the surviving attempt alone would let a contract retry
      // start against a pool three attempts have emptied.
      discardedTokens,
    );
    lastResult = contractRetry.result;
    discardedTokens += contractRetry.discardedTokens;

    // Carry the discarded attempts into the result the parent actually reads.
    // The answer may well be fine, so this does not change the status — but a
    // parent synthesizing against it, and a human reading the node row, must be
    // able to see that an earlier attempt failed rather than infer a clean run.
    if (lastResult && priorFailures.length > 0) {
      // "Recovered" only if it actually did. When the last attempt missed the
      // gate too, this note is read by the parent LLM verbatim beside a
      // `contract_failed` status — and telling it the child recovered when it
      // did not is precisely the self-report the gates exist to stop trusting.
      const recovered = lastResult.status === 'ok';
      const trail = recovered
        ? `Recovered after ${priorFailures.length} failed attempt(s): ${priorFailures.join(' | ')}`
        : `Still failing after ${priorFailures.length + 1} attempt(s): ${priorFailures.join(' | ')}`;
      lastResult.notes = lastResult.notes ? `${lastResult.notes}\n${trail}` : trail;
      coreLogger.warn(
        { parentNodeId: opts.parent.id, attempts: priorFailures.length, status: lastResult.status },
        'Swarm child needed more than one attempt — annotating result',
      );
    }
    if (lastResult && discardedTokens > 0) lastResult.discardedTokens = discardedTokens;
    if (lastResult) {
      lastResult.dispatchId = opts.dispatchId;
      lastResult.appliedRoutePolicy = { primaryModel: opts.requestedModel, backup: opts.allowBackup ? 'configured_topic_backup' : 'disabled', proseConstraintsControlRouting: false };
      lastResult.attempts = [...opts.attempts];
    }
    return lastResult!;
  }

  /**
   * Re-dispatch a child whose scorer gate failed, with the failures quoted back
   * to it, until it passes or the bound is spent.
   *
   * The bound is `config.swarm.contractRetries` (default 1). This is the swarm's
   * counterpart to the pipeline's `qa_fail` backward edge, and it is bounded for
   * the same reason `validateGraph` refuses an unbounded cycle: without a
   * counter a child that cannot satisfy its contract runs until the token pool
   * is gone.
   *
   * Three guards decide whether a retry happens at all, and each one exists
   * because retrying without it is worse than surfacing the failure:
   *
   * 1. **Scorer failures must be present.** `contract_failed` is also the status
   *    of a drift abort, which must not be respawned (see the call site).
   * 2. **The feedback must be renderable.** A retry prompt that names no defect
   *    asks the child to guess; `renderContractFeedback` returns null and we
   *    stop instead.
   * 3. **Enough wall clock must remain to finish.** Each attempt is handed a
   *    fresh full wall cap because wall clock does not cascade, so without this
   *    a bounded token budget still permits an unbounded wait.
   * 4. **The attempts so far must leave room for another.** Counted from what
   *    the attempts actually reported, NOT from `budget.tokens.used`: a child's
   *    budget is derived fresh per spawn and its `used` stays 0 for the node's
   *    whole life (`deriveChildBudget`; only a PARENT's is reconciled, by
   *    `syncParentTokenUsage`). Reading it here would have been a guard that
   *    could never fire.
   *
   * A retry only ever replaces the result when it reached a verdict on the
   * contract — `ok`, or another `contract_failed`. An attempt that dies for an
   * unrelated reason (concurrency cap, a spawn that could not be recorded, a
   * provider fault) is discarded and the ORIGINAL diagnosis is returned:
   * `contract_failed` with the failed scorers on it tells the parent strictly
   * more than a null output does.
   */
  private async retryOnContractFailure(
    opts: Parameters<SwarmSpawner['runChildWithRetry']>[0],
    initial: ChildResult | null,
    noteFailure: (r: ChildResult) => void,
    alreadySpent = 0,
  ): Promise<{ result: ChildResult | null; discardedTokens: number }> {
    let result = initial;
    let discardedTokens = 0;
    let maxRetries = 1;
    try {
      maxRetries = getConfig().swarm?.contractRetries ?? 1;
    } catch {
      // Config not loaded (unit tests, early boot) — fall back to the schema
      // default rather than disabling the loop silently.
      maxRetries = 1;
    }
    if (maxRetries <= 0) return { result, discardedTokens };

    // What every attempt so far actually consumed. The child's own budget
    // object is not a running total (see the doc comment), so the loop keeps
    // its own.
    let spent = alreadySpent + (result?.usedTokens ?? 0);

    for (let attempt = 1; attempt <= maxRetries; attempt++) {
      if (!result || result.status !== 'contract_failed') break;
      const failures = result.scorerOutcome?.failures ?? [];
      // Nothing is worth re-dispatching onto a cancelled run: the session is
      // gone, and a retry would create a fresh node, agent and model call for
      // work nobody is waiting for.
      if (opts.parent.signal?.aborted) {
        coreLogger.info(
          { parentNodeId: opts.parent.id },
          'Swarm child contract retry skipped — run was cancelled',
        );
        break;
      }

      // A failure the child has no power over — no shell tool, a denied
      // permission, a denylisted command, a missing workspace — is not
      // something a second run changes. Re-dispatching on one buys an
      // identical failure at the price of a full child run. All gates must pass,
      // so one unfixable gate blocks retries even alongside fixable failures.
      if (failures.some((f) => f.retryable === false)) {
        coreLogger.info(
          { parentNodeId: opts.parent.id, failures: failures.map((f) => f.scorer) },
          'Swarm child contract failure is not retryable — surfacing it as-is',
        );
        break;
      }
      const feedback = renderContractFeedback(failures, attempt, maxRetries);
      if (!feedback) break;

      const remaining = opts.budget.tokens.cap - spent;
      if (remaining < MIN_CHILD_TOKENS) {
        coreLogger.warn(
          { parentNodeId: opts.parent.id, remaining, spent, attempt },
          'Swarm child contract retry skipped — token pool exhausted',
        );
        break;
      }

      // Wall clock does NOT cascade — each attempt is handed a fresh full cap
      // (`deriveChildBudget`), so nothing else stops a sequence of retries from
      // running several times the child's wall budget. The parent is awaiting
      // this, and a caller that asked for one child should not wait an hour.
      const elapsed = Date.now() - opts.budget.wallClockMs.startedAt;
      // A floor, like `MIN_CHILD_TOKENS` on the token side. Without one, a
      // remainder of a few milliseconds still counts as "time left": the retry
      // registers a node, boots an agent and is then guaranteed to time out.
      if (opts.budget.wallClockMs.cap - elapsed < MIN_RETRY_WALL_MS) {
        coreLogger.warn(
          { parentNodeId: opts.parent.id, elapsed, cap: opts.budget.wallClockMs.cap, attempt },
          'Swarm child contract retry skipped — wall-clock budget spent',
        );
        break;
      }

      coreLogger.info(
        {
          parentNodeId: opts.parent.id,
          attempt,
          maxRetries,
          failures: failures.map((f) => f.scorer),
        },
        'Swarm child failed its contract — re-dispatching with the failures quoted back',
      );

      // A fresh node, like the crash retry: the previous child's transcript is
      // the one that produced the rejected answer, and reusing it invites the
      // model to defend that answer rather than redo the work. The feedback
      // leads so it is read before the task it modifies.
      //
      // The token budget is what is LEFT, not another full grant. Handing each
      // attempt the original cap lets one `spawn_child` spend a multiple of it —
      // and since `discardedTokens` now charges the parent honestly, the
      // overspend surfaces as an `InsufficientBudgetError` on a later sibling
      // that should have fit. The wall cap is likewise the remainder, restamped
      // so the pair still reads as one absolute deadline rather than two.
      let retried: ChildResult;
      try {
        retried = await this.singleSpawnAndRun(
        {
          ...opts,
          budget: {
            ...opts.budget,
            tokens: { cap: Math.max(MIN_CHILD_TOKENS, remaining), used: 0 },
            // A fresh allowance, not the superseded attempt's. The spread
            // shares the `fanOut` OBJECT, so a child that spawned its four
            // subagents in attempt 1 met `concurrency_limit` on every
            // `spawn_child` of the corrective attempt — unable to do the work
            // it was being asked to redo.
            fanOut: { cap: opts.budget.fanOut.cap, used: 0 },
            // The wall cap is what is LEFT of the original deadline, not the
            // full grant again. `singleSpawnAndRun` passes this cap straight to
            // `agentManager.spawn` as the worker's timeout, so keeping the
            // original `startedAt` alone bounds nothing — one `spawn_child`
            // could still block for a multiple of the child's wall budget.
            // The remainder AND a fresh start, so the pair still describes one
            // absolute deadline. Shrinking the cap while keeping the original
            // `startedAt` makes every `cap - (now - startedAt)` consumer
            // subtract the elapsed time twice — `collect-tool.ts` reads
            // `remaining === 0` from the retry's first moment.
            wallClockMs: {
              cap: Math.max(1, opts.budget.wallClockMs.cap - elapsed),
              startedAt: Date.now(),
            },
          },
          childMessage: `${feedback}\n\n${opts.childMessage}`,
          // A fork's attempt on another model runs the ordinary child's
          // message instead (`forkOrOrdinary`): it needs the feedback too.
          ...(opts.ordinary ? { ordinary: { ...opts.ordinary, childMessage: `${feedback}\n\n${opts.ordinary.childMessage}` } } : {}),
          reason: 'retry',
        },
        true,
        );
      } catch (err) {
        // Same shape as the backup-model retry beside it. A throw here says
        // nothing about the contract, and letting it propagate would discard
        // the `contract_failed` result and the scorer failures on it — the
        // diagnosis this loop exists to act on.
        coreLogger.warn(
          { parentNodeId: opts.parent.id, attempt, err: (err as Error).message },
          'Swarm child contract retry threw — keeping the original contract failure',
        );
        break;
      }
      spent += retried.usedTokens ?? 0;

      if (retried.status !== 'ok' && retried.status !== 'contract_failed') {
        // Infrastructure failure, not a verdict. Keep the diagnosis we already
        // have and stop — another attempt would hit the same wall.
        coreLogger.warn(
          { parentNodeId: opts.parent.id, attempt, retryStatus: retried.status },
          'Swarm child contract retry failed for an unrelated reason — keeping the original contract failure',
        );
        discardedTokens += retried.usedTokens ?? 0;
        break;
      }

      // A retry that fails MORE of its contract than the attempt it replaces
      // is not an improvement, and when it touched nothing on disk the earlier
      // answer is still the true description of the workspace — keep it and
      // stop retrying.
      if (preferEarlierAttempt(result, retried)) {
        coreLogger.info(
          {
            parentNodeId: opts.parent.id,
            attempt,
            keptFailures: result.scorerOutcome?.failures.length ?? 0,
            retryFailures: retried.scorerOutcome?.failures.length ?? 0,
          },
          'Swarm child contract retry did worse and changed nothing — keeping the earlier attempt',
        );
        noteFailure(retried);
        discardedTokens += retried.usedTokens ?? 0;
        // Stop here: the next attempt would get the same feedback that just
        // produced a worse answer, at the price of another full child run.
        break;
      }

      // The superseded attempt is the one being thrown away now.
      noteFailure(result);
      discardedTokens += result.usedTokens ?? 0;
      result = retried;
    }
    return { result, discardedTokens };
  }

  /**
   * One spawn + run cycle. Includes an inner `provider_error` retry (single
   * attempt, same worker) per design §Failure Modes.
   */
  private async singleSpawnAndRun(
    opts: Parameters<SwarmSpawner['runChildWithRetry']>[0],
    isCrashRetry: boolean,
  ): Promise<ChildResult> {
    const attempt = forkOrOrdinary(opts);
    // Run as the ordinary child, a fork gets the block an ordinary child has.
    const block = attempt !== opts && opts.childContext?.forOrdinary ? await opts.childContext.forOrdinary() : '';
    opts = block ? { ...attempt, childMessage: `${attempt.childMessage}\n\n${block}` } : attempt;
    opts.dispatchId ??= randomUUID();
    opts.requestedModel ??= opts.childModel;
    opts.attempts ??= [];
    opts.allowBackup ??= true;
    const agentManager = getAgentManager();
    const startTime = Date.now();
    let worker: AnyAgentWorker;
    // The tree THIS attempt works in, and the metadata that puts it there.
    //  - A descendant of a worktree child inherits that worktree, CLI or
    //    native alike (see `inheritedTreeMetadata`): the session still names
    //    the shared project, and resolving from it would leak the descendant's
    //    writes into the user's tree.
    //  - A child with its own worktree uses it only on a CLI attempt: only a
    //    CLI worker honours `worktreePath`, so a native backup attempt runs
    //    and is judged on the shared tree, like any other native child.
    const attemptIsCli = await isCliModel(opts.childModel, opts.childModelName);
    const inheritedTree = inheritedWorktreeOf(opts.parentContext);
    const attemptWorktree =
      inheritedTree ?? (opts.worktree && attemptIsCli ? opts.worktree.path : undefined);
    // CLI cwd and registered tools must see the same tree. Tools resolve
    // relative paths using projectPath even when invoked by a CLI worker.
    // Only the persisted dev-mode session may grant access to a shared project.
    const projectPath = attemptWorktree ?? (executionEnvironmentFor(opts.parentContext) ? opts.parentContext.metadata?.projectPath as string | undefined : await devProjectPathForSession(opts.parent.rootSessionId));
    const scorerEnvironment = opts.scorers?.length && !executionEnvironmentFor(opts.parentContext) ? await scorerEnvironmentError(
      opts.scorers ?? [], projectPath ?? WorkspaceFS.forAgent(opts.parentContext).root,
      { beforeSpawn: true, signal: opts.parent.signal },
    ) : null;
    if (scorerEnvironment) return this.denialResult(opts.parent, `spawn_child refused: ${scorerEnvironment}`);
    const treeMetadata = attemptWorktree
      ? inheritedTreeMetadata(attemptWorktree, inheritedTree ? opts.parentContext.metadata?.laneId : undefined)
      : projectPath ? { projectPath } : {};


    // Phase 2: for Agents (depth 1), build the child's AgentNode up front
    // so we can register `spawn_child` + `escalate_to_other_lane`
    // alongside the role tools on the *first* spawn call. `id` is a
    // placeholder overwritten after spawn returns; the swarm tools close
    // over `childNode` by reference so the mutation is observed.
    const tools: ToolHandler[] = [...opts.childTools];
    let childNode: AgentNode | null = null;
    // A planned child is a mechanical executor — withhold the spawn/escalate/
    // collect meta-tools entirely so the "do not spawn" prompt line is backed by
    // tool-level enforcement, not just instruction-following (weak executor
    // models under-weight instructions). Tracking/persistence below key off
    // `childId`, not `childNode`, so a null childNode is safe here.
    // A fork keeps the parent's handlers, these included, refused at call time
    // (swarm/fork.ts): new ones would change the tool bytes it shares.
    if (opts.childDepth === 1 && !opts.brief.plan?.length && !opts.fork) {
      childNode = {
        id: '__pending__',
        rootSessionId: opts.parent.rootSessionId,
        userId: opts.parent.userId,
        parentNodeId: opts.parent.id,
        kind: 'agent',
        depth: 1,
        role: opts.childRole,
        expertId: opts.expertId,
        topicPath: opts.topicPath,
        subtopic: opts.subtopic,
        model: opts.childModel,
        budget: opts.budget,
        allowedToolIds: new Set(opts.childTools.map((t) => t.toolId ?? t.name)),
        signal: opts.parent.signal, // chained through AgentManager → worker
      };
      // Mutable: childNode.allowedToolIds will include the meta-tool names.
      childNode.allowedToolIds.add('spawn_child');
      childNode.allowedToolIds.add('escalate_to_other_lane');

      // Late-bound worker reference — the AgentWorker is created by
      // `agentManager.spawn(...)` below, but spawn_child / collect_children
      // need a handle to the worker's pending-child map before their
      // `execute` runs. We hand a `{ current: null }` ref to both tool
      // factories and fill it in after spawn returns. All tool executes
      // happen inside `worker.run(...)` which is called after the ref is
      // populated, so the race is theoretical.
      // Late-bind worker handles. The child's AgentWorker doesn't exist
      // yet (agentManager.spawn below creates it) but `spawn_child` and
      // `collect_children` need to read the worker's pending-child map.
      // We stash two refs on childNode itself; both are populated post-spawn.
      const detachHookRef: {
        current: {
          registerPendingChild: (pc: PendingChild) => void;
          pendingDetachedCount: () => number;
        } | null;
      } = { current: null };
      const workerRef: { current: AgentWorker | null } = { current: null };
      (childNode as unknown as { detachHookRef: typeof detachHookRef }).detachHookRef = detachHookRef;
      (childNode as unknown as { workerRef: typeof workerRef }).workerRef = workerRef;

      try {
        const { createLateBoundSpawnChildHooks, createSpawnChildTool } = await import('./swarm-tool');
        const { createEscalateTool } = await import('./escalate-tool');
        const { createCollectChildrenTool } = await import('./collect-tool');
        const { createSteerChildTool } = await import('./steer-tool');
        tools.push(
          createSpawnChildTool(
            childNode,
            this,
            createLateBoundSpawnChildHooks(
              detachHookRef,
              () => getLevelDefault(1).maxPendingDetached,
            ),
            // This agent's own tier — it is the one choosing its subagent's role.
            { weakModel: opts.childIsSmall === true },
          ),
        );
        tools.push(createEscalateTool(childNode, this));
        tools.push(createCollectChildrenTool(childNode, workerRef), createSteerChildTool(workerRef));
        childNode.allowedToolIds.add('steer_child');
        childNode.allowedToolIds.add('collect_children');
      } catch (err) {
        coreLogger.error({ err }, 'Failed to load swarm meta-tools — Agent will run without them');
      }
    }

    try {
      worker = await agentManager.spawn({
        sessionId: opts.parent.rootSessionId,
        userId: opts.parentContext.userId,
        attended: opts.parentContext.attended ?? false,
        // Memory-redesign Phase B — inherit the parent's workspace so
        // task_state and memories rows written by the child carry the
        // same scope as the root agent that spawned them; and its space,
        // trigger and funding (coworking §5.6).
        ...inheritScope(opts.parentContext),
        topic: getRoleConfig(opts.childRole).defaultTopic,
        model: opts.childModel,
        modelName: opts.childModelName,
        role: opts.childRole,
        systemPrompt: opts.systemPrompt,
        tools,
        toolAdvertisement: opts.childToolAdvertisement,
        ...(opts.fork ? { fork: opts.fork } : {}),
        maxTokenBudget: opts.budget.tokens.cap,
        timeout: opts.budget.wallClockMs.cap,
        parentAgentId: opts.parent.id,
        parentSignal: opts.parent.signal,
        // Forward the original user request so grandchildren (depth 2) still
        // see it verbatim when they compose their own briefs.
        // Forwarded by name, never as the parent's whole metadata object — the
        // same rule `pipelineMetadata` applies one level up, for the same
        // reason: that object also carries `isSystemUser` and `isAdmin`.
        //
        // `pipelineId`/`nodeKey` ride along so a stage that DELEGATES its
        // planning still reaches the pipeline. Without them `plan__add_items`
        // answered "Not running inside a pipeline" from inside a child, so a
        // `producesPlan` stage that spawned a planner produced no plan items and
        // the loop that reads them ran zero times — reading as success.
        contextMetadata: {
          delegationDispatchId: opts.dispatchId,
          originalRequest:
            ((opts.parentContext.metadata as Record<string, unknown>)?.originalRequest as string) ??
            opts.brief.originalUserRequest,
          // The child's own ancestry, so its children can say why they exist:
          // what its parent was asked to do, then what the child itself was.
          taskAncestry: [...(opts.brief.ancestry ?? []), opts.brief.taskBrief].map(clipAncestryEntry),
          ...stageChildMetadata(opts.parentContext.metadata as Record<string, unknown> | undefined),
          ...treeMetadata,
          ...(opts.resumeKey ? { resumeKey: opts.resumeKey } : {}),
          // The parent's refusal (plan mode, a space role that may not
          // write) holds at every depth: the strip above covers the file
          // writers, this covers the rest of the executor's rule (repo writes).
          ...inheritedRefusal(opts.parentContext),
          // The egress policy judges a child under its own role AND every
          // ancestor's, so a restricted parent cannot fetch through a child
          // of a looser role (docs/EGRESS-POLICY.md#roles).
          [EGRESS_ROLE_CHAIN_KEY]: withEgressRoleChain(undefined, opts.parentContext)[EGRESS_ROLE_CHAIN_KEY],
          ...(opts.fork ? forkMetadata(opts.fork, opts.parentContext) : {}),
        },
      });
    } catch (err) {
      const isCap = isConcurrencyLimitError(err);
      coreLogger.error({ err, parentNodeId: opts.parent.id }, 'AgentManager.spawn failed in SwarmSpawner');
      return {
        nodeId: '',
        kind: opts.childKind,
        status: isCap ? 'concurrency_limit' : classifyChildError(err),
        output: null,
        usedTokens: 0,
        durationMs: Date.now() - startTime,
        spawnedChildren: [],
        notes: (err as Error).message || '',
      };
    }

    const childId = worker.getContext().id;
    opts.onWorkerStarted?.(childId);
    if (childNode) {
      childNode.signal = worker.getAbortSignal();
      childNode.ownTokenUsage = () => worker.getBillableTokens();
    }

    // Late-bind the worker ref onto the childNode. Native and CLI workers
    // both expose the detach-mode methods; anything else is skipped silently.
    const maybeWorker = worker as unknown as {
      registerPendingChild?: (pc: PendingChild) => void;
      pendingDetachedCount?: () => number;
    };
    if (
      typeof maybeWorker.registerPendingChild === 'function' &&
      typeof maybeWorker.pendingDetachedCount === 'function' &&
      childNode
    ) {
      const holder = (childNode as unknown as {
        workerRef?: { current: AgentWorker | null };
      })?.workerRef;
      // CLI workers implement only the detach subset; feature-detect other methods.
      if (holder) holder.current = worker as unknown as AgentWorker;
      // Also populate the detach-hook ref used by spawn_child.
      const hookHolder = (childNode as unknown as {
        detachHookRef?: {
          current: {
            registerPendingChild: (pc: PendingChild) => void;
            pendingDetachedCount: () => number;
          } | null;
        };
      }).detachHookRef;
      if (hookHolder) {
        hookHolder.current = {
          registerPendingChild: maybeWorker.registerPendingChild.bind(worker),
          pendingDetachedCount: maybeWorker.pendingDetachedCount.bind(worker),
        };
      }
    }

    // Promote the pending childNode.id so spawn_child/escalate resolve to
    // the real child for its descendants.
    if (childNode) childNode.id = childId;

    // ── Register in graph + persist swarm_node row + agent link ────
    const graph = getCallGraph(opts.parent.rootSessionId);
    graph.register({
      id: childId,
      parentNodeId: opts.parent.id,
      topicPath: opts.topicPath,
      role: opts.childRole,
      briefHash: opts.briefHash,
      expertId: opts.expertId,
      escalationUsed: false,
    });

    // ── The child's durable START bracket ────────────────────────────
    // Both writes below are recovery-bearing and neither is best-effort. The
    // node row is what cascade-cancel, the orphan reaper and the budget walk
    // resolve a running child through; the ledger `spawn` event is what replay
    // and the boot reconcile key off. Missing either one leaves a child that is
    // running and that nothing can account for or stop — so if the start cannot
    // be recorded, the child does not run.
    try {
      await swarmNodeRepository.create({
        id: childId,
        rootSessionId: opts.parent.rootSessionId,
        parentNodeId: opts.parent.id,
        depth: opts.childDepth,
        kind: opts.childKind,
        role: opts.childRole,
        expertId: opts.expertId ?? null,
        topicPath: opts.topicPath,
        subtopic: opts.subtopic,
        model: opts.childModel,
        status: 'running',
        tokenCap: opts.budget.tokens.cap,
        wallClockCapMs: opts.budget.wallClockMs.cap,
        fanOutCap: opts.budget.fanOut.cap,
        briefHash: opts.briefHash,
        taskBriefPreview: opts.brief.taskBrief.slice(0, TASK_BRIEF_PREVIEW_MAX),
        spawnMode: opts.spawnMode,
        // Same predicate the model-routing block above uses (`hasPlan`), so the
        // recorded flag and the routing decision can never disagree.
        planned: !!opts.brief.plan?.length,
      });
      await getSwarmLedger().recordSpawn({
        rootSessionId: opts.parent.rootSessionId,
        nodeId: childId,
        parentNodeId: opts.parent.id,
        topicPath: opts.topicPath,
        role: opts.childRole,
        depth: opts.childDepth,
      });
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      coreLogger.error(
        { err, childId, parentNodeId: opts.parent.id },
        'Could not record the child spawn — aborting it rather than running it unrecorded',
      );
      agentManager.stop(childId, { cascade: true });
      // Undo every reservation the aborted child took, so a start we refused to
      // record costs the parent nothing:
      //  - the node row, if the first write landed and the second did not — it
      //    would otherwise sit `running` with no ledger event, visible only to
      //    the age-based reaper, which is the state this whole block prevents;
      //  - the call-graph fingerprint it owns, or the un-run brief stays
      //    deduped for the rest of the session and the retry is swallowed.
      // (The fan-out slot is freed by spawnChildInner when this returns.)
      await swarmNodeRepository
        .cancelIfRunning(childId, 'spawn_not_recorded')
        .catch((cancelErr: unknown) =>
          coreLogger.error({ err: cancelErr, childId }, 'Failed to cancel the unrecorded child node row'),
        );
      graph.unregisterFingerprint(childId);
      return {
        // Empty, like every other pre-run failure: a child that never ran must
        // not reach the `if (result.nodeId)` sibling-scope block with an empty
        // report attributed to it.
        nodeId: '',
        kind: opts.childKind,
        // NOT `tool_error`: that status runs the crash + backup-model ladder,
        // which would spawn two more workers against the same broken write.
        status: 'denied',
        output: null,
        usedTokens: 0,
        durationMs: Date.now() - startTime,
        spawnedChildren: [],
        notes: `Spawn could not be recorded: ${msg}`,
      };
    }

    void backfillAgentLink(childId, opts.parent.id);

    this.emitNodeSpawned(opts.parent, {
      nodeId: childId,
      parentNodeId: opts.parent.id,
      kind: opts.childKind,
      depth: opts.childDepth,
      topicPath: opts.topicPath,
      role: opts.childRole,
      expertId: opts.expertId,
      model: opts.childModel,
      budget: opts.budget,
      taskBriefPreview: opts.brief.taskBrief.slice(0, TASK_BRIEF_PREVIEW_MAX),
      retryAttempt: isCrashRetry ? 1 : 0,
    });

    // Filesystem evidence, for the same reason the pipeline gate takes it: a
    // `minFilesChanged` scorer reads `SideEffectCounters.filesChanged`, which
    // counts only FILE_CHANGE_TOOLS and is blind to anything written through
    // `shell__run`. Only walked when a scorer actually asks about files —
    // otherwise this is pure cost on every spawn.
    const wantsFileEvidence =
      opts.brief.expectedOutput?.shape === 'code-diff' ||
      (opts.scorers ?? []).some((s) => s.kind === 'side_effect' && s.minFilesChanged !== undefined);
    // The tree the child actually works in: the dev-mode project when the
    // session has one, else the per-user sandbox — the `file_exists` scorer
    // resolves the same way, so both file-aware scorers judge one directory.
    // A child with its own worktree works THERE, so that is what is measured.
    const scorerWorkspaceRoot = wantsFileEvidence
      ? attemptWorktree ?? (await sharedTreeRoot(opts.parentContext)).root
      : null;
    // Snapshotted once per child and directory, before the first attempt that
    // measures it. A retry re-snapshotting AFTER the first attempt committed its
    // work measures zero changes and fails `minFilesChanged` on every retry
    // until the pool runs dry. See `fsBaselines`.
    const fsBefore = scorerWorkspaceRoot ? await this.baselineFor(opts, scorerWorkspaceRoot) : null;

    // ── Run child (with provider_error single retry on same node) ──
    let status: ChildResultStatus = 'ok';
    let output: unknown = '';
    let notes: string | undefined;
    let providerRetryUsed = false;

    while (true) {
      try {
        output = await runDelegationAttempt({
          dispatchId: opts.dispatchId, agentId: childId, uiAgentId: childId,
          appliedRoutePolicy: { primaryModel: opts.requestedModel, backupAllowed: opts.allowBackup },
          requestedModel: opts.requestedModel, selectedModel: opts.childModel, selectedModelName: opts.childModelName,
          route: opts.route ?? 'primary',
          ...(opts.attempts.length ? { fallbackReason: opts.attempts.at(-1)?.error ?? 'Retry after an unsuccessful attempt' } : {}),
        }, opts.attempts, () => worker.run(opts.childMessage), opts.parentContext,
          () => 'getExecutionDiagnostics' in worker ? worker.getExecutionDiagnostics() : null);
        status = 'ok';
        break;
      } catch (err) {
        const s = classifyChildError(err);
        const msg = (err as Error).message || '';
        if (s === 'provider_error' && !isProviderQuotaError(err) && !providerRetryUsed) {
          providerRetryUsed = true;
          coreLogger.warn(
            { parentNodeId: opts.parent.id, childId, error: msg },
            'Swarm child provider_error — retrying on same node',
          );
          continue;
        }
        status = s;
        notes = msg;
        if (s === 'cancelled' || isCancellationError(err)) {
          // Admin cancel / cascaded abort — expected outcome, not a failure.
          coreLogger.info(
            { parentNodeId: opts.parent.id, childId, status, reason: msg },
            'Swarm child cancelled',
          );
        } else {
          coreLogger.warn(
            { parentNodeId: opts.parent.id, childId, status, error: msg },
            'Swarm child failed',
          );
        }
        break;
      }
    }

    const durationMs = Date.now() - startTime;
    // The swarm pool is a SPEND pool, not a context meter. This value flows
    // straight into `parent.budget.childTokensUsed`, which `syncParentTokenUsage`
    // sums with the parent's own billable term — so it goes through the pool's
    // one unit definition rather than reading a worker accessor directly.
    const usedTokens = poolSpend(worker);

    // ── Deterministic receipt ───────────────────────────────────────
    // Built from the worker's tool-execution counters, NOT from `output`
    // (the child's prose). Lets the parent audit what the child actually
    // did. CLI workers expose no counters → `null` → receipt marks the
    // side-effect evidence unavailable rather than implying zero.
    const counters = worker.getSideEffectCounters();
    const receipt = buildReceipt({
      nodeId: childId,
      kind: opts.childKind,
      status,
      counters,
      usedTokens,
      tokenCap: opts.budget.tokens.cap,
      durationMs,
    });

    const result: ChildResult = {
      nodeId: childId,
      kind: opts.childKind,
      status,
      output,
      usedTokens,
      durationMs,
      spawnedChildren: [],
      notes,
      receipt,
    };
    // Which tree produced this answer: only a result from an attempt that ran
    // in the worktree may merge it (see `settleWorktree`).
    if (attemptWorktree && !inheritedTree) recordAttemptTree(result, attemptWorktree);

    // ── Scorer gates ────────────────────────────────────────────────
    // Deterministic verification of the deliverable, run only on an otherwise
    // successful child (a failed run already surfaced its own status). A
    // failed gate flips the result to `contract_failed` and appends the
    // reason — fail loud so the parent can retry/correct instead of
    // synthesizing against output that missed the brief.
    // Enforce a declared expectedOutput.schema as an implicit output gate
    // (Phase B1), in addition to any scorers the parent attached explicitly.
    // Only for shape=json — a schema on a markdown/summary deliverable is not a
    // JSON contract and must not flip a correct non-JSON result to failed.
    // A declared `code-diff` deliverable additionally gates on the RECEIPT: the
    // parent said the deliverable is a change to the tree, so an `ok` child whose
    // execution record shows zero files changed missed the contract regardless of
    // how the prose reads. Evidence over narration.
    const eo = opts.brief.expectedOutput;
    const schemaScorer = eo?.shape === 'json' ? deriveSchemaScorer(eo.schema) : null;
    const codeDiffScorer = deriveCodeDiffScorer(eo?.shape);
    const effectiveScorers: Scorer[] = [
      ...(schemaScorer ? [schemaScorer] : []),
      ...(codeDiffScorer ? [codeDiffScorer] : []),
      // Always on: a child whose every tool call failed answered from memory,
      // and `ok` would hide a total tool outage behind confident prose.
      deriveToolOutageScorer(),
      ...(opts.scorers ?? []),
    ];
    if (status === 'ok' && effectiveScorers.length > 0) {
      const filesTouched = scorerWorkspaceRoot
        // `countPackages` because this diff IS the file evidence: a child asked
        // for a `code-diff`, or scored on `minFilesChanged`, may well have a
        // built wheel or sdist as its deliverable, and skipping it measures
        // zero files and fails the child for producing nothing.
        ? countChangedFiles(fsBefore, await snapshotWorkspace(scorerWorkspaceRoot, { context: opts.parentContext }), { countPackages: true })
        : null;
      const outcome = await runScorers(
        effectiveScorers,
        { output: result.output, notes: result.notes, receipt: result.receipt },
        buildScorerContext({
          executionEnvironmentId: opts.parentContext.metadata?.executionEnvironmentId as string | undefined,
          userId: opts.parentContext.userId,
          sessionId: opts.parentContext.sessionId,
          workspaceId: opts.parentContext.workspaceId ?? null,
          space: opts.parentContext.space,
          trigger: opts.parentContext.trigger,
          audienceFederated: opts.parentContext.audienceFederated,
          workspaceRoot: WorkspaceFS.forAgent(opts.parentContext).root,
          filesTouched,
          childTools: opts.childTools,
          childRole: opts.childRole,
          signal: opts.parent.signal,
          // The child's worktree when it has one: evidence gates must check the
          // tree the child changed, which is not the shared project until merged.
          projectPath,
        }),
      );
      result.scorerOutcome = outcome;
      const verdict = applyScorerVerdict(outcome, notes);
      notes = verdict.notes;
      result.notes = notes;
      if (verdict.contractFailed) {
        status = 'contract_failed';
        result.status = 'contract_failed';
        // Keep the receipt's own status in step — it is snapshotted before the
        // gates run, and a receipt that still says `ok` next to a
        // `contract_failed` envelope is exactly the kind of contradiction the
        // receipt exists to prevent.
        if (result.receipt) result.receipt = { ...result.receipt, status: 'contract_failed' };
      }
      if (verdict.contractFailed || outcome.notEvaluated) {
        coreLogger.info(
          {
            parentNodeId: opts.parent.id,
            childId,
            failures: outcome.failures.length,
            notEvaluated: outcome.notEvaluated,
          },
          verdict.contractFailed
            ? 'Swarm child failed scorer gate — marking contract_failed'
            : 'Swarm scorer gate not evaluated — recording the interruption',
        );
      }

      // Record the verdict in the evidence ledger. Until now only
      // `pipeline-manager.ts` wrote to `verification_evidence`, so every swarm
      // gate — including the always-on tool-outage one — passed or failed
      // without leaving a queryable trace, and `deliveredPct` in
      // `scripts/quality-score.ts` could only ever see pipeline runs. One table
      // now means one thing: every gated deliverable, whoever gated it.
      //
      // Best-effort, exactly like the pipeline's own write: a ledger failure
      // must never turn a good child into a failed one.
      // A gate that never judged anything is not a verification, and writing
      // `passed: outcome.passed` — true on that path — would put a green row in
      // the ledger `scripts/quality-score.ts` reads for `deliveredPct`: a
      // measurement of nothing, counted as a success.
      //
      // But a gate cut short after finding a real failure DID verify something,
      // and that verdict belongs in the ledger like any other. The skip is
      // therefore "nothing was judged", not "the gate was interrupted".
      // NOT `ran === 0`: the always-on tool-outage scorer is prepended to every
      // spawn and completes first, so `ran` is at least 1 whenever a later
      // command check is cancelled — which made this guard unreachable and let
      // the green row through anyway. What matters is whether the gate reached
      // a NEGATIVE verdict: an interrupted gate that found nothing has not
      // cleared the deliverable, it merely did not finish looking.
      const judgedNothing = !!outcome.notEvaluated && outcome.failures.length === 0;
      try {
        if (judgedNothing) {
          coreLogger.info(
            { parentNodeId: opts.parent.id, childId, reason: outcome.notEvaluated },
            'Skipping verification evidence — the gate judged nothing',
          );
        } else {
        await verificationEvidenceRepository.record({
          sessionId: opts.parent.rootSessionId,
          nodeId: childId,
          stage: opts.childRole,
          kind: 'side_effect',
          passed: outcome.passed,
          detail: {
            scorers: effectiveScorers.length,
            failures: outcome.failures.map((f) => ({ scorer: f.scorer, reason: f.reason })),
          },
        });
        }
      } catch (err) {
        coreLogger.warn(
          { err: (err as Error).message, childId },
          'Failed to record swarm scorer verification evidence',
        );
      }
    }

    // Persist completion + emit event.
    const dbStatus = mapChildResultToNodeStatus(status);
    try {
      await swarmNodeRepository.updateStatus(childId, {
        status: dbStatus,
        tokensUsed: usedTokens,
        result,
        error: status === 'ok' ? undefined : notes,
      });
    } catch (err) {
      coreLogger.error({ err, childId }, 'Failed to update swarm_node status');
    }

    // The node is done, so it can never warn again — drop its bookkeeping.
    this.budgetWarned.delete(childId);

    // Ledger: record the terminal transition, closing this node's history.
    // Fire-and-forget for the same reason as recordSpawn above.
    void getSwarmLedger().recordTerminal({
      rootSessionId: opts.parent.rootSessionId,
      nodeId: childId,
      parentNodeId: opts.parent.id,
      status: dbStatus,
    });

    this.emitNodeCompleted(opts.parent, {
      nodeId: childId,
      parentNodeId: opts.parent.id,
      kind: opts.childKind,
      depth: opts.childDepth,
      topicPath: opts.topicPath,
      role: opts.childRole,
      status: dbStatus,
      usedTokens,
      durationMs,
      output: typeof output === 'string' ? output.slice(0, 400) : undefined,
      error: status === 'ok' ? undefined : (notes || undefined),
    });

    // Cycle-graph cleanup: on failure, drop the fingerprint so a future
    // spawn (possibly with corrected brief) isn't wedged as a dup.
    if (status !== 'ok' && status !== 'cache_hit') {
      graph.unregisterFingerprint(childId);
    }

    return result;
  }

  // ── Root-node construction helper ──────────────────────────────────

  static makeSwarmRoot(opts: {
    id: string;
    rootSessionId: string;
    userId: string;
    role: AgentRole;
    model: string;
    topicPath?: string;
    allowedToolIds: Iterable<string>;
    signal: AbortSignal;
  }): AgentNode {
    return {
      id: opts.id,
      rootSessionId: opts.rootSessionId,
      userId: opts.userId,
      parentNodeId: null,
      kind: 'root',
      depth: 0,
      role: opts.role,
      topicPath: opts.topicPath || 'root',
      model: opts.model,
      budget: (() => {
        const d = getLevelDefault(0);
        return {
          tokens: { cap: d.tokens, used: 0 },
          wallClockMs: { cap: d.wallMs, startedAt: Date.now() },
          fanOut: { cap: d.fanOut, used: 0 },
          depth: 0 as const,
        };
      })(),
      allowedToolIds: new Set(opts.allowedToolIds),
      signal: opts.signal,
    };
  }

  // ── Internals ──────────────────────────────────────────────────────

  private resolveChildRole(params: SpawnChildParams, rootIsLite = false): AgentRole {
    // Validator in swarm-tool.ts guarantees role is set — it rejects
    // spawns missing a resolvable role. Silent defaulting to 'general'
    // was the source of wrong-model routing.
    if (!params.role) {
      throw new Error(
        'SpawnChildParams.role is required — validator must have populated it before reaching the spawner',
      );
    }
    // Phase 2.6 — deterministic role-fit: an advisory role picked for a task
    // the classifier reads as coding is a misroute (an "architect" doing code
    // changes). Rewrite to `coding` and log.
    //
    // LITE rootAgents only, which is what it was written for: prompt hints
    // don't hold for them. A capable (full) model read the whole request before
    // choosing, so overriding it with a keyword table's read of the task brief
    // alone replaces judgement with a guess.
    //
    // Lite, specifically, and not "small": the two used to be different tiers
    // and the rewrite was gated on the wrong one — a router-tier root never
    // reached this method at all. Router mode is gone (Phase 9); every small
    // model now resolves to lite, so this reads as the tier it always meant.
    const fit = applyRoleFit(params.role, params.taskBrief, rootIsLite);
    if (fit.rewrittenFrom) {
      coreLogger.info(
        { from: fit.rewrittenFrom, to: fit.role, taskBrief: params.taskBrief.slice(0, 120) },
        'Role-fit rewrite: advisory role chosen for a coding task',
      );
    }
    return fit.role;
  }

  private buildTopicPath(parentPath: string, topic: string, subtopic: string): string {
    const parts = [parentPath, topic, subtopic].filter(Boolean).map((p) => p.trim());
    return parts.join(' / ');
  }

  /**
   * Pick a model + expert for the child, respecting the parent-tier clamp
   * and the `excludeExpertId` filter (for escalation).
   */
  private async resolveChildModel(
    parentModel: string,
    childRole: AgentRole,
    childMessage: string,
    /** Whether this child is equipped with tools — gates the tool-support reroute. */
    childUsesTools = false,
    /**
     * Whether the parent supplied an explicit execution plan. Only a planned
     * child binds to the lane's `executorModel` (the cheap mechanical
     * executor); a plan-less child uses its own judgment on the primary model.
     */
    hasPlan = false,
    /**
     * The lane the PARENT asked for, when it wants the child on a different
     * model than its own — `verify` for a second opinion, `everyday` for bulk
     * work. Honoured only when it names a real text lane: `topic` is free text
     * on the spawn schema and has always also carried things like
     * "oauth/pkce", and handing one of those to the registry as a lane resolves
     * to nothing and fails the spawn.
     */
    requestedLane?: string,
    userId?: string,
    /** The parent runs in a shared space — D14 applies to install CLI rows. */
    inSpace = false,
    /** The requester's role in that space (commenters: API models only). */
    spaceRole?: SpaceRole,
    /** The parent is sponsored: the sponsor's models replace the requester's (§9.1). */
    sponsor: import('@/core/types').AgentSponsor | null = null,
    /**
     * Pre-spawn availability (lane-availability.ts). Run here, before the
     * tier, prompt and capability decisions below, so a child moved to the
     * lane's backup gets all of them for the backup. `skip` for a fork, which
     * runs on the parent's model.
     */
    preSpawn: { allowBackup: boolean; skip: boolean } = { allowBackup: true, skip: true },
  ): Promise<{
    model: string; modelName: string; lane: string; systemPrompt?: string; stablePrompt?: string; skillContext: string; isSmall: boolean;
    /** What the lane resolved to before any backup substitution — the route a `primaryModel` is checked against. */
    routed: { modelId: string; name: string; viaExecutor: boolean };
    /** Set when the routed model was unavailable and the child moved to the lane backup. */
    fallbackReason?: string;
    /** Set when the routed model is unavailable and no backup may be used: refuse the spawn. */
    unavailable?: string;
  }> {
    const registry = getModelRegistry();

    // No expert lookup: the row it read carried a model, a lane, a prompt and a
    // skill list, and every one of those now has a better home. The model and
    // the lane come from the request or the role (see below). The prompt is the
    // role's. Skills are assigned per role-topic and loaded by the block under
    // this one. What the expert added was a database round trip between an
    // agent and its own configuration.
    let systemPrompt: string | undefined;
    const expertSkillIds: string[] = [];

    // ── Skill injection (fail-loud on missing expected skills) ──────
    const skillFragments: string[] = [];
    try {
      const { getSkillRegistry } = await import('@/skills/registry');
      const skillReg = getSkillRegistry();

      // Expert-declared skills: the expert named N skill IDs — all must exist.
      if (expertSkillIds.length > 0) {
        const found = await skillReg.getByIds(expertSkillIds, userId);
        if (found.length < expertSkillIds.length) {
          const foundIds = new Set(found.map((s) => s.id));
          const missing = expertSkillIds.filter((id) => !foundIds.has(id));
          coreLogger.error(
            { childRole, expectedSkillIds: expertSkillIds, missing },
            'Expert lists skillIds that are missing from skill registry — child will run with partial domain knowledge',
          );
        }
        // Index-only injection (matches the root agent's spawnWorker path):
        // one line per skill, not the full body. A multi-skill expert otherwise
        // dumps tens of k tokens into every child prompt — bloat a fan-out child
        // can't use, and which actively skews small models (see the 743d4b66
        // post-mortem). The child loads full content on demand via the global
        // `get_skill` tool registered on every worker.
        const fragment = await skillReg.buildPromptSummary(expertSkillIds, userId);
        if (fragment) skillFragments.push(`# Domain Knowledge (expert index)\n${fragment}`);
      }

      // Topic-assigned skills: skills assigned to the child's role/topic
      // via skill_topic_assignments. No assertion — the user may or may not
      // have assigned any; it's not a bug if none are configured.
      const { discoverSkillIds } = await import('@/skills/discovery');
      const discoveredRaw = await discoverSkillIds({
        topic: childRole,
        message: childMessage,
        userId,
        inSpace,
      });
      // Dedup against the expert's own skills — otherwise the same skill's
      // domain-knowledge block is injected twice (once as "expert", once as
      // "topic"), doubling its weight in a small model's attention. For a 9B
      // model this is how "technical-writing" ended up dominating a football
      // question badly enough to produce ai-docs/ spam.
      const expertSkillSet = new Set(expertSkillIds);
      const discoveredIds = discoveredRaw.filter((id) => !expertSkillSet.has(id));
      const topicFragment = discoveredIds.length > 0
        ? await skillReg.buildPromptSummary(discoveredIds, userId)
        : '';
      if (topicFragment) skillFragments.push(`# Domain Knowledge (topic index)\n${topicFragment}`);
      coreLogger.debug(
        { childRole, discoveredSkillCount: discoveredIds.length },
        'Swarm child topic-skill discovery complete',
      );
    } catch (err) {
      coreLogger.error(
        { err, childRole },
        'Skill injection failed — child will run WITHOUT domain knowledge',
      );
    }

    // NOTE: the system prompt is assembled AFTER model resolution (below), because
    // the role-template choice depends on the resolved model's tier — a small model
    // gets the lite template. Everything gathered above (expert prompt, critical
    // rules, skill fragments) is held until then.

    // Where a child's model comes from, in order:
    //   1. the lane's `executorModel`, but ONLY when the parent supplied a plan.
    //      A plan is the parent saying "I have done the thinking; run these
    //      steps mechanically", and mechanical steps are what a cheap executor
    //      is for. A plan-less child skips this and uses the lane's primary.
    //   2. the lane's primary binding.
    //   3. fail loud — do NOT inherit the parent's model. The parent's model is
    //      whatever its own routing picked; it has no claim to being right for
    //      the child's lane, and inheriting hides routing bugs.
    //
    // There used to be a step between 1 and 2: the expert row's
    // `modelPreference`, and a block deciding which of it and the plan won.
    // With the expert layer retired there is no preference to weigh, so the
    // precedence question it answered no longer exists.
    //
    // The lane is what the PARENT asked for when it named a real one, else the
    // child role — which canonicalizes via RETIRED_TOPIC_ALIASES (`coding` →
    // build, `review`/`qa` → verify, the conversational roles → everyday). The
    // parent's request comes first because it is the only way to say "not on my
    // model": a review child that runs on the model that wrote the code is not
    // a second opinion.
    const laneRequested = asLane(requestedLane);
    if (requestedLane && !laneRequested) {
      coreLogger.info(
        { childRole, requestedLane },
        'Spawn topic is not a model lane — using it for the topic path only',
      );
    }
    const lane = laneRequested || childRole;
    let candidate: string | undefined;
    let candidateName = '';
    let candidateProvider: string | null | undefined;
    let viaExecutor = false;
    // One lookup for the whole routing block — getTopicConfig is an in-memory
    // cache, but the branches below reference the executor binding repeatedly
    // and must all agree on the same value.
    const laneExecutor = getTopicConfig(lane).executorModel;
    if (!candidate && hasPlan) {
      // No plan ⇒ this whole block is skipped and the child resolves to the
      // lane's primary (recon/judgment). Empty executorModel ⇒ also skipped
      // (planner == executor). A misconfigured executorModel only fails loud
      // when a plan actually needs the executor.
      const executorName = laneExecutor;
      if (executorName) {
        // An explicit name: only a row the requester may see (spec §8.2).
        const execModel = userId
          ? await resolveModel({ userId, name: executorName, inSpace, spaceRole, sponsor })
          : (await registry.getModel(executorName).then((m) => (m && !m.ownerUserId ? m : null)))
            || (await registry.getModelByModelId(executorName));
        if (!execModel) {
          throw new Error(
            `Topic '${lane}' has executorModel '${executorName}' but no such model is registered. ` +
              `Fix it on the Topics page or clear the executor binding.`,
          );
        }
        candidate = execModel.modelId;
        candidateName = execModel.name;
        candidateProvider = execModel.provider;
        viaExecutor = true;
        coreLogger.info(
          { lane, childRole, executorModel: candidate },
          'Planned child routed to the lane executorModel (cheap executor path)',
        );
      }
    } else if (!candidate && !hasPlan && laneExecutor) {
      // Breadcrumb: this lane HAS an executorModel but the child arrived without
      // a plan, so we deliberately skip it and use the primary (recon path). Log
      // it at info so a configured-but-never-exercised executor — or a typo that
      // only a planned spawn would surface — is visible to operators without
      // debug logging. Paired with the `planned` label on
      // octipus_swarm_spawns_total, this makes "executor never used" measurable.
      coreLogger.info(
        { lane, childRole, executorModel: laneExecutor },
        'Plan-less child: skipping configured executorModel, resolving topic primary (recon path)',
      );
    }
    if (!candidate) {
      // The requester's personal binding for the lane first, then the install's.
      const topicModel = await resolveModel({ userId, topic: lane, inSpace, spaceRole, sponsor });
      candidate = topicModel?.modelId;
      candidateName = topicModel?.name ?? '';
      candidateProvider = topicModel?.provider;
    }
    if (!candidate) {
      throw new Error(
        `No model bound to the '${lane}' lane, which is where a '${childRole}' child runs. ` +
          'Bind one on the Topics page.',
      );
    }

    const routed = { modelId: candidate, name: candidateName, viaExecutor };
    let fallbackReason: string | undefined;
    let unavailable: string | undefined;
    if (!preSpawn.skip) {
      const decision = await routeAroundUnavailable({
        lane,
        primary: { modelId: candidate, name: candidateName, provider: candidateProvider },
        allowBackup: preSpawn.allowBackup,
        // The install lane's backup — personal bindings have none (spec §8.2).
        resolveBackup: () => resolveModel({ userId, topic: lane, backup: true, inSpace, spaceRole, sponsor }),
      });
      if (decision.route === 'deny') {
        unavailable = decision.reason;
      } else if (decision.route === 'backup') {
        coreLogger.warn({ lane, childRole, from: candidate, to: decision.modelId, reason: decision.reason },
          'Lane model unavailable before spawn — the child starts on the lane backup');
        candidate = decision.modelId;
        candidateName = decision.modelName;
        fallbackReason = decision.reason;
      }
    }

    // NO tier clamp. Topic bindings (and the user's explicit expert
    // modelPreference) are authoritative. Previously we'd downgrade a child
    // whose bound model cost more than the parent's — that silently
    // overrode the user's "this topic uses this model" configuration and
    // sent every child to the root agent's model. If cost is a concern,
    // configure it via the Models page.

    // Capability gate (RC7): the worker path checks a bound model can actually
    // do the work; the swarm path never did. Warn on a weak model, and reroute
    // ONLY when the child is equipped with tools but its model can't call them —
    // a genuine mismatch, not a preference override. A tool-less child (pure
    // synthesis) keeps its bound model even if that model reports no tool
    // support. Never blocks the spawn.
    //
    // The small-model tier is derived in the same block: it needs the same
    // lookup, and it must reflect the model we ACTUALLY bound — i.e. after any
    // reroute above, not the original candidate.
    let isSmall = false;
    try {
      const routerMax = getConfig().agent.smallModelMaxParams;
      let bound = await registry.getModel(candidateName);
      if (bound) {
        const { staticCapabilityWarnings } = await import('@/models/capability-gate');
        const warnings = staticCapabilityWarnings(bound, routerMax);
        if (warnings.length > 0) {
          coreLogger.warn({ childRole, model: candidate, warnings }, 'Swarm child bound to a weak model');
        }
        if (childUsesTools && !bound.supportsTools && bound.provider !== 'cli') {
          const { findToolCapableFallback } = await import('@/core/agent/model-selector');
          const alt = await findToolCapableFallback(candidate, { modelName: candidateName }, { userId, inSpace, spaceRole, sponsor });
          if (alt) {
            coreLogger.warn(
              { childRole, from: candidate, to: alt.model, reason: alt.reason },
              'Swarm child has tools but its model lacks tool support — rerouting to a tool-capable local model',
            );
            candidate = alt.model;
            candidateName = alt.name;
            // Re-fetch: the tier below must describe the rerouted model.
            bound = await registry.getModel(candidateName);
          } else {
            coreLogger.warn(
              { childRole, model: candidate },
              'Swarm child has tools but its model lacks tool support, and no tool-capable fallback exists — proceeding anyway',
            );
          }
        }
      }
      // The worker path has adapted to weak models since Phase C (lite role
      // prompts, tool cap); the swarm path never did — so a swarm child on a 9B
      // model got the FULL role prompt, which is the population the 743d4b66
      // post-mortem is about. Mirrors `worker-spawner.ts:146`.
      isSmall = isSmallModel({ modelId: candidate, metadata: bound?.metadata }, routerMax);
    } catch (err) {
      // Best-effort gate — a lookup failure must not block a spawn. Unknown
      // tier ⇒ full surface: we only ever *reduce* capability when we're
      // confident the model is small (same policy as isSmallModel).
      coreLogger.debug({ err, childRole, model: candidate }, 'Swarm capability gate skipped');
    }

    // ── System prompt assembly (needs the tier, hence its position) ──
    // Role-prompt fallback: seeded experts have `systemPrompt = null`, so without
    // this the child's ENTIRE system prompt was just the injected skill blocks —
    // no role identity, no security preamble, no honesty/stopping rules. That is
    // the direct cause of a research child that forgot it was doing research. Use
    // the same base the worker-spawner path uses: expert prompt if present, else
    // the role's template (which carries SECURITY_PREAMBLE + the good research
    // prompt.md with its HONESTY section), lite variant for a small model.
    if (!systemPrompt) {
      const roleConfig = getRoleConfig(childRole);
      systemPrompt = (isSmall && roleConfig.liteSystemPromptTemplate) || roleConfig.systemPromptTemplate;
    }
    // An expert's own prompt has no role template, so no guardrail for the untrusted envelope.
    systemPrompt = withUntrustedGuidance(systemPrompt);

    // Expert critical rules — injected on the worker path but previously dropped
    // on the swarm path (the Researcher expert's "always cite / distinguish fact
    // from speculation" rules never reached the child).
    // From the ROLE. The expert row carried the same text — same seed literals
    // — but the role is the copy that cannot be missing.
    systemPrompt += formatCriticalRules(getRoleConfig(childRole).criticalRules ?? []);

    const stablePrompt = systemPrompt;
    if (skillFragments.length > 0) {
      systemPrompt = `${systemPrompt}\n\n${skillFragments.join('\n\n')}`.trim();
    }

    return { model: candidate, modelName: candidateName, lane, systemPrompt, stablePrompt, skillContext: skillFragments.join('\n\n'), isSmall,
      routed, ...(fallbackReason ? { fallbackReason } : {}), ...(unavailable ? { unavailable } : {}) };
  }

  private emitNodeSpawned(parent: AgentNode, payload: Record<string, unknown>): void {
    this.hub.publishEvent({
      type: 'swarm.node_spawned',
      source: `swarm:${parent.id}`,
      userId: parent.userId,
      sessionId: parent.rootSessionId,
      payload: { rootSessionId: parent.rootSessionId, ...payload },
    });
  }

  private emitNodeCompleted(parent: AgentNode, payload: Record<string, unknown>): void {
    this.hub.publishEvent({
      type: 'swarm.node_completed',
      source: `swarm:${parent.id}`,
      userId: parent.userId,
      sessionId: parent.rootSessionId,
      payload: { rootSessionId: parent.rootSessionId, ...payload },
    });
  }

  private denialResult(parent: AgentNode, reason: string): ChildResult {
    return denialResultFn(parent, reason);
  }
}

// ── Pure helpers (exported for unit tests) ────────────────────────────

// Budget derivation + token-pool accounting moved to `spawn-budget.ts`.
// Re-exported here so `./spawner` importers (tests, swarm/index) are unchanged.
export {
  deriveChildBudget,
  InsufficientBudgetError,
  MIN_CHILD_TOKENS,
  syncParentTokenUsage,
} from './spawn-budget';

/**
 * `child.allowedToolIds = parent.allowedToolIds ∩ requiredToolIds`.
 * Filters the role's tool handlers down to what the parent actually has.
 */
export function resolveChildTools(
  parentAllowed: Set<string>,
  roleTools: ToolHandler[],
): ToolHandler[] {
  return roleTools.filter((t) => {
    const id = t.toolId ?? t.name;
    return parentAllowed.has(id);
  });
}

/** Map a `ChildResult.status` to the DB status enum. */
function mapChildResultToNodeStatus(status: ChildResultStatus): import('./types').SwarmNodeStatus {
  switch (status) {
    case 'ok':
      return 'completed';
    case 'budget':
      return 'budget';
    case 'timeout':
      return 'timeout';
    case 'tool_error':
      return 'tool_error';
    // First-class status — kept distinct from tool_error in the column so a
    // missed contract is queryable/visible as its own failure class.
    case 'contract_failed':
      return 'contract_failed';
    case 'provider_error':
      return 'provider_error';
    case 'cancelled':
      return 'cancelled';
    case 'denied':
      return 'denied';
    case 'concurrency_limit':
      return 'concurrency_limit';
    case 'cache_hit':
      return 'cache_hit';
    default:
      return 'completed';
  }
}

/** Build the child's initial user message from the structured brief. */
/**
 * Cross-check a plan's named tools against the child's actual toolset.
 *   - `missingTools`: distinct named tools the child does not hold.
 *   - `unrunnable`: the plan names ≥1 tool AND every tool-bearing step names a
 *     missing one — nothing the plan wants to do is possible, so the parent
 *     should re-plan rather than spawn a doomed child.
 * A plan-step with no `tool` never counts as missing (the executor picks).
 */
export function planToolGaps(
  plan: PlanStep[],
  availableToolNames: string[],
): { missingTools: string[]; unrunnable: boolean } {
  const availSet = new Set(availableToolNames);
  const stepsWithTool = plan.filter((s) => s.tool);
  const missing = stepsWithTool.filter((s) => !availSet.has(s.tool as string));
  const missingTools = [...new Set(missing.map((s) => s.tool as string))];
  const unrunnable = stepsWithTool.length > 0 && missing.length === stepsWithTool.length;
  return { missingTools, unrunnable };
}

/**
 * What a scorer outcome does to the child's status and notes.
 *
 * Extracted and exported because the two cases are independent and a call site
 * that treats them as alternatives is wrong in a way no unit test of
 * `runScorers` can see: a gate cut short still reports what it managed to
 * judge, so an `else if` on `notEvaluated` silently discards a `file_exists`
 * miss that `runScorers` deliberately preserved. That is the "correct guard,
 * never reached" shape, one level down.
 */
export function applyScorerVerdict(
  outcome: ScorerOutcome,
  existingNotes?: string,
): { contractFailed: boolean; notes: string | undefined } {
  let notes = existingNotes;
  const append = (line: string) => {
    notes = notes ? `${notes}\n${line}` : line;
  };

  // The interruption is recorded whether or not anything failed — a reader must
  // not mistake an absent verdict for a clean one.
  if (outcome.notEvaluated) append(`Scorer gate not evaluated: ${outcome.notEvaluated}`);

  // And any failure it DID reach still fails the contract.
  const contractFailed = !outcome.passed;
  if (contractFailed) {
    append(`Scorer gate failed: ${outcome.failures.map((f) => `${f.scorer}: ${f.reason}`).join('; ')}`);
  }

  return { contractFailed, notes };
}

/**
 * The `ScorerContext` a spawned child's gates run under.
 *
 * Extracted and exported because every field here is one a hand-written test
 * gets right and production got wrong. `role` was absent on the real path while
 * every scorer test supplied it, and `canPromptHuman` reads an ABSENT role as
 * "can ask a human" — which routed the default ASK level on `shell.execute` to
 * `ask_human` and made every `command_exit_zero` gate refuse, non-retryably, on
 * a stock install. The same shape as the unreachable gates the rebuild plan
 * lists: the guard was correct, the shipping path never met it.
 */
/**
 * The dev-mode project directory for a session, or undefined.
 *
 * Read from the session rather than from a context object because the ROOT does
 * not carry it in metadata (only `worker-spawner` sets that, on children) — so
 * a gate on a child spawned directly by the root would otherwise see nothing.
 * Same condition `worker-spawner` and `root-runner` apply, so all three
 * readings of "is this a dev-mode session and where is it" agree.
 */
async function devProjectPathForSession(sessionId?: string): Promise<string | undefined> {
  if (!sessionId) return undefined;
  try {
    const session = await sessionRepository.findById(sessionId);
    const ctx = session?.context as { devMode?: boolean; projectPath?: string } | undefined;
    return ctx?.devMode === true && ctx.projectPath ? ctx.projectPath : undefined;
  } catch {
    // A gate that cannot read the session falls back to the workspace root,
    // which is the behaviour that shipped.
    return undefined;
  }
}

/**
 * The shared tree a child works in when it has no worktree: the dev-mode
 * project when the session has one, else the per-user sandbox. ONE resolver
 * for the scorer workspace root, the scorer `projectPath` and the worktree
 * decision, so they can never judge different directories. `devProject` says
 * which it is: worktree isolation applies to dev-mode projects only.
 */
async function sharedTreeRoot(ctx: AgentContext): Promise<{ root: string; devProject: boolean }> {
  const environment = executionEnvironmentFor(ctx);
  if (environment) return { root: (ctx.metadata?.projectPath as string | undefined) ?? environment.roots[0], devProject: environment.backend !== 'ssh' };
  const project = await devProjectPathForSession(ctx.sessionId);
  if (project) return { root: project, devProject: true };
  return { root: WorkspaceFS.forAgent(ctx).root, devProject: false };
}

/**
 * The worktree a spawning agent works in, when it is itself a worktree child
 * or one of its descendants — read from its context the same validated way
 * the CLI worker reads its cwd, so a stray metadata value cannot redirect.
 */
function inheritedWorktreeOf(ctx: AgentContext): string | undefined {
  return worktreeCwdOverride(ctx?.metadata as Record<string, unknown> | undefined);
}

/**
 * Whether `model` runs as a CLI agent — the same test `AgentManager.spawn` uses
 * to pick `CLIAgentWorker`, so the worktree decision and the worker agree.
 */
async function isCliModel(model: string, modelName?: string): Promise<boolean> {
  const entry = await resolveCliModelEntry(model, { modelName: modelName || undefined }).catch(() => null);
  return entry ? isCLIProvider(entry.provider) : !!getCLIToolConfig(model);
}

export function buildScorerContext(args: {
  userId?: string;
  executionEnvironmentId?: string;
  sessionId?: string;
  workspaceId?: string | null;
  space?: import('@/core/types').AgentSpace | null;
  trigger?: import('@/core/types').AgentTrigger;
  audienceFederated?: boolean;
  /** The child's workspace root (`WorkspaceFS.forAgent` of the spawning context). */
  workspaceRoot?: string;
  filesTouched: number | null;
  childTools: ToolHandler[];
  childRole: AgentRole;
  signal?: AbortSignal;
  /** The dev-mode project dir the child's tools used, when the session has one. */
  projectPath?: string;
}): ScorerContext {
  return {
    userId: args.userId,
    executionEnvironmentId: args.executionEnvironmentId,
    workspaceRoot: args.workspaceRoot,
    filesTouched: args.filesTouched,
    // A gate must check the tree the child changed. See `ScorerContext.projectPath`.
    projectPath: args.projectPath,
    // Read from the RESOLVED toolset, not the role name: that is what the child
    // actually got after the parent-intersection and the small-model cap.
    canRunCommands: args.childTools.some((t) => t.toolId === 'shell' || t.name.startsWith('shell__')),
    role: args.childRole,
    sessionId: args.sessionId,
    workspaceId: args.workspaceId ?? null,
    space: args.space ?? null,
    trigger: args.trigger,
    audienceFederated: args.audienceFederated,
    // So a command check dies with a cancelled run rather than outliving it
    // with the awaited spawn still pending.
    signal: args.signal,
  };
}

export function composeChildMessage(
  brief: TaskBrief,
  opts: {
    availableToolNames: string[];
    canSpawnChildren: boolean;
    executorModel?: string;
    /** Directories the child can see, for the premise check. */
    workspaceRoots?: string[];
  },
): string {
  const parts: string[] = [];

  // Ground every child in "today" — without this, time-relative requests
  // ("who played yesterday", "latest news") make the model fall back to its
  // training cutoff and reason about a stale date (e.g. assuming an event
  // hasn't happened yet). The root agent grounds its own system prompt
  // (worker-spawner.ts / direct-response.ts), but swarm children spawned here
  // were not — this closes that gap using the shared single-clock format.
  //
  // Format note: This date block carries a leading `\n\n` for consistency with
  // the system-prompt assemblers (direct-response.ts, worker-spawner.ts).
  // HOWEVER: this string becomes a USER-role child brief (see line 1472),
  // never a role:'system' message. Prompt caching only applies to system messages
  // (prompt-cache.ts:98-101 skips non-system). This block is NOT a split site,
  // and would not split even at position 0 (below all minCacheableChars floors).
  // The leading `\n\n` is format discipline only. This would change only if the
  // string transitioned to role:'system'.
  parts.push(
    `\n\nCURRENT DATE/TIME: ${formatDateTimeContext(new Date())}. Treat any ` +
      `time-relative phrasing ("today", "yesterday", "this week", "latest", ` +
      `"current") as relative to this — do not assume events are in the future ` +
      `based on your training data.`,
  );

  // Always surface the user's actual request — prevents the child from
  // drifting into what it *thinks* the user wanted based on root agent
  // paraphrasing alone.
  if (brief.originalUserRequest) {
    parts.push(`ORIGINAL USER REQUEST (verbatim):\n${brief.originalUserRequest}`);
  }

  parts.push(`Topic path: ${brief.topicPath}`);

  // Paperclip-style goal ancestry: the briefs of the tasks above this one, so
  // a grandchild knows what its parent's task was for, not just its own slice.
  // Entries repeating the request or the parent summary add nothing: dropped.
  const seen = new Set([brief.originalUserRequest, brief.parentSummary].map(clipAncestryEntry));
  const ancestry = (brief.ancestry ?? [])
    .map(clipAncestryEntry)
    .filter((e) => e && !seen.has(e) && seen.add(e));
  if (ancestry.length > 0) {
    parts.push(`Why this task exists (the tasks above yours, top down):\n- ${ancestry.join('\n- ')}`);
  }

  if (brief.parentSummary) {
    parts.push(`Context from parent:\n${brief.parentSummary}`);
  }

  parts.push(`YOUR TASK:\n${brief.taskBrief}`);

  // Does the brief's subject actually exist? A child handed prose about a file
  // that is not there has, in practice, created the file and worked on that —
  // see `core/premise.ts`. Stating the answer costs one line and removes the
  // ambiguity the invention grew out of.
  if (opts.workspaceRoots?.length) {
    const premise = premiseNoteFor(
      `${brief.taskBrief}\n${brief.originalUserRequest ?? ''}`,
      opts.workspaceRoots,
    );
    if (premise) parts.push(premise);
  }

  // Explicit execution plan (planner→executor split): the parent already did
  // the thinking and handed down ordered steps. Render them as a mechanical
  // checklist so a cheap executor model runs them instead of re-deriving its
  // own strategy. Steps are 1-indexed so "STOP at step N" is unambiguous.
  if (brief.plan?.length) {
    const availSet = new Set(opts.availableToolNames);
    const steps = brief.plan
      .map((s, i) => {
        // A tool the child doesn't actually hold is marked so the mechanical
        // executor does the step with the tools it has instead of calling a
        // missing tool and tripping the STOP-on-failure rule. (Spawn-time
        // validation already denied a plan whose every tool is unavailable.)
        const tool = s.tool
          ? availSet.has(s.tool)
            ? ` [tool: ${s.tool}]`
            : ` [tool: ${s.tool} — NOT available to you; use the tools you have for this step]`
          : '';
        const expect = s.expect ? ` → expect: ${s.expect}` : '';
        return `${i + 1}. ${s.action}${tool}${expect}`;
      })
      .join('\n');
    parts.push(
      'EXECUTION PLAN — run these steps IN ORDER. Do not deviate, reorder, or ' +
        'add steps. Use the named tool at each step where one is given.\n' +
        `${steps}\n` +
        'If a step fails, STOP and report which step number failed and why — do ' +
        'not improvise a workaround.',
    );
  }

  if (brief.constraints.length > 0) {
    parts.push(`Constraints:\n- ${brief.constraints.join('\n- ')}`);
  }

  if (brief.forbidden.length > 0) {
    parts.push(`Forbidden:\n- ${brief.forbidden.join('\n- ')}`);
  }

  // Tool-awareness block: the LLM already receives tools via the
  // function-calling spec, but explicitly listing them in the prompt makes
  // the "can I do this myself with these tools?" check much more reliable.
  const toolList = opts.availableToolNames.length > 0
    ? opts.availableToolNames.join(', ')
    : '(none)';
  parts.push(`Tools available to you: ${toolList}`);

  // Delegation guidance for depth-1 Agents is STATIC and now lives in the
  // child's (cacheable) system prompt (see buildDelegationGuidance / the spawn
  // path), not re-sent in full per brief. A compact reminder stays in the
  // trailing (high-salience) user message so weak models — which under-weight
  // system instructions — still act on the fan-out/collect rules at decision
  // time. Leaf subagents get the no-delegation line instead.
  if (brief.plan?.length) {
    // A planned child is a mechanical executor — following the plan IS the job,
    // so don't invite it to delegate (spawning would be "deviating"). Overrides
    // the delegation reminder even at depth 1.
    parts.push(
      'Follow the EXECUTION PLAN above exactly and return the deliverable. Do ' +
        'not spawn children or add steps of your own.',
    );
  } else if (opts.canSpawnChildren) {
    parts.push(
      'REMINDER: you can `spawn_child` to run 2+ INDEPENDENT units of work in ' +
        'parallel (the full delegation policy + mechanics are in your ' +
        'instructions above). First check if your own tools suffice — if so, ' +
        'do it yourself. If you spawn, call `collect_children` BEFORE your ' +
        'final answer.',
    );
    // Executor-awareness: this topic has a cheap executor model bound. For
    // mechanical, fully-specified sub-work, the agent should do the thinking
    // itself and hand a step-by-step `plan` to spawn_child — that routes the
    // child to the cheap executor instead of a full-price specialist. Only
    // injected when the lane actually has an executor (else it's noise).
    if (opts.executorModel) {
      parts.push(
        'EXECUTOR AVAILABLE: this topic has a cheap executor model for mechanical ' +
          'work. When a sub-task is well-defined and does NOT need judgment (e.g. ' +
          'run these searches, fetch these pages, apply these edits), do the ' +
          'thinking yourself and pass a `plan` to `spawn_child` — an ordered list ' +
          'of {"action","tool"(optional),"expect"(optional)} steps. A child spawned ' +
          'WITH a plan runs mechanically on the cheap executor; a child spawned ' +
          'WITHOUT a plan uses a full specialist that re-derives its own strategy. ' +
          'Reserve plan-less delegation for sub-tasks that genuinely need judgment.',
      );
    }
  } else {
    parts.push(
      'You are a leaf subagent: no further delegation. Solve the task with ' +
        'your own tools and return the deliverable.',
    );
  }

  const eo = brief.expectedOutput;
  if (eo.shape === 'json' && eo.schema) {
    // shape=json + schema (Phase B1): the child's ENTIRE reply must be one JSON
    // object matching it — a shape gate validates this on return and fails loud
    // (contract_failed) otherwise. Only for shape=json: a schema attached to a
    // markdown/summary deliverable does NOT override the declared shape.
    parts.push(
      `Expected output: return ONLY a single JSON object that conforms to this JSON Schema ` +
        `(every "required" key MUST be present):\n` +
        `${JSON.stringify(eo.schema)}\n` +
        `(max ${eo.maxTokens} tokens). Your entire reply must be that JSON object.`,
    );
  } else {
    parts.push(
      `Expected output: ${eo.shape} ` +
        `(max ${eo.maxTokens} tokens). ` +
        `Return only the deliverable — no preamble.`,
    );
  }

  return parts.join('\n\n');
}

async function backfillAgentLink(childId: string, parentAgentId: string): Promise<void> {
  await new Promise((r) => setTimeout(r, 25));
  try {
    const existing = await agentRepository.findById(childId);
    if (!existing) return;
    const { getDb } = await import('@/db/postgres');
    const { agents } = await import('@/db/schema/agents');
    const { eq } = await import('drizzle-orm');
    await getDb()
      .update(agents)
      .set({ parentAgentId, swarmNodeId: childId })
      .where(eq(agents.id, childId));
  } catch (err) {
    coreLogger.debug({ err, childId }, 'backfillAgentLink skipped');
  }
}

// Re-export for unused-suppression (these errors may surface to callers; kept here to
// document the public surface of the spawner module).
export {
  BudgetExceededError,
  CascadedCancellationError,
  ChildTimeoutError,
  DuplicateSpawnError,
};

let instance: SwarmSpawner | null = null;
/**
 * What one attempt of a child runs. A retry on a backup model is not a fork
 * any more: the seed is bound to the parent's model (and a vendor CLI cannot
 * be seeded). It runs the ordinary child that the fork replaced, with its own
 * role prompt, tools and message.
 */
export function forkOrOrdinary<T extends { fork?: ForkSeed; childModel: string; ordinary?: object }>(opts: T): T {
  if (opts.fork && opts.childModel !== opts.fork.model && opts.ordinary) {
    return { ...opts, ...opts.ordinary, fork: undefined, ordinary: undefined };
  }
  return opts;
}

export function getSwarmSpawner(): SwarmSpawner {
  if (!instance) instance = new SwarmSpawner();
  return instance;
}

/**
 * Should a contract retry be discarded in favour of the attempt it retried?
 *
 * Only when BOTH hold:
 *  - the retry failed its contract on strictly more scorers than the earlier
 *    attempt — "keep the best", not "keep the first": an equal or better retry
 *    wins, because it saw the feedback;
 *  - the retry's receipt shows it changed no files and ran no commands. A
 *    retry that edited the shared workspace has already replaced the earlier
 *    attempt's work on disk, and reporting the earlier answer over it would
 *    describe files that no longer exist. Unknown side effects count as "it
 *    may have", so no receipt means no swap.
 */
export function preferEarlierAttempt(current: ChildResult, retried: ChildResult): boolean {
  if (current.status !== 'contract_failed' || retried.status !== 'contract_failed') return false;
  const before = current.scorerOutcome?.failures.length ?? 0;
  const after = retried.scorerOutcome?.failures.length ?? 0;
  if (after <= before) return false;
  const effects = retried.receipt?.sideEffects;
  if (!effects || (retried.receipt?.unavailable.length ?? 0) > 0) return false;
  return effects.filesChanged === 0 && effects.commandsRun === 0;
}

/** The parent's file-change refusal, for a child's context metadata. */
function inheritedRefusal(parentContext: AgentContext): Record<string, unknown> {
  const reason = (parentContext.metadata as Record<string, unknown> | undefined)?.[FILE_CHANGES_REFUSED_KEY];
  return reason ? { [FILE_CHANGES_REFUSED_KEY]: reason } : {};
}

/**
 * A fork's context metadata: route its requests as the parent's, refuse the
 * parent-bound handlers it inherits, and keep a refusal of file changes the
 * parent's turn is under (plan mode, a space role that may not write).
 */
function forkMetadata(fork: ForkSeed, parentContext: AgentContext): Record<string, unknown> {
  const fileChanges = (parentContext.metadata as Record<string, unknown> | undefined)?.[FILE_CHANGES_REFUSED_KEY];
  return {
    [FORK_KEY]: { cacheScope: fork.cacheScope, cachePacing: fork.cachePacing },
    [FORK_REFUSED_TOOLS_KEY]: forkRefusedTools(fork.tools, new Set(getAgentManager().globalToolNames())),
    ...(fileChanges ? { [FILE_CHANGES_REFUSED_KEY]: fileChanges } : {}),
  };
}
