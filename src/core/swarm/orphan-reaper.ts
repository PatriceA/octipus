/**
 * Swarm Phase 3 — orphan reaper.
 *
 * Marks any `swarm_nodes` row with `status='running'` older than the
 * configured threshold (`config.swarm.orphanReaperIntervalMs`, default 10
 * minutes) as `cancelled` with `error='orphaned_at_restart'`. Runs once at
 * boot AND on the same interval thereafter via `startPeriodicOrphanReaper`
 * (wired in `src/core/gateway.ts`), so a worker orphaned mid-process (not
 * just one left over from a crashed prior process) is also cleaned up.
 *
 * Safe to run multiple times — idempotent (only flips `running` rows). No
 * effect on completed / cancelled / errored rows.
 */
import { getConfig } from '@/config';
import { reapLaneLeftovers, type TeardownResult } from '@/core/agent/lane-teardown';
import { coreLogger } from '@/utils/logger';
import { type SwarmNodeRepository, swarmNodeRepository } from './node-repository';
import { hasLaneWorktrees, isLaneWorktreeId, reapStaleWorktrees, type StaleWorktreeResult } from './worktree';

export interface ReapResult {
  /** Number of `running` rows flipped to `cancelled`. */
  reaped: number;
  /** Age threshold used (ms). */
  olderThanMs: number;
  /**
   * Detached-and-uncollected subagents whose parent was already terminal
   * when the reaper ran. These are the canonical "forgot-to-collect"
   * case — worth surfacing in metrics because they indicate an agent
   * prompt / behaviour drift, not a crash.
   */
  uncollectedDetached: number;
  /**
   * Swarm worktrees (`swarm.worktreeIsolation`) whose child is no longer
   * running here: merged ones removed, the rest reported and left alone.
   */
  staleWorktrees?: StaleWorktreeResult;
  /** Processes, containers and networks of finished pipeline lanes (`lane-teardown.ts`). */
  laneLeftovers?: TeardownResult;
}

/**
 * How long a candidate worker may go WITHOUT bumping its heartbeat (while not
 * `blocked`) before it's judged wedged. Generous and independent of the
 * createdAt cutoff — tools and LLM calls mark the worker blocked, so a real gap
 * this long means it's stuck in the loop's own glue code. 30 min.
 */
const WEDGE_INACTIVITY_MS = 30 * 60_000;

/**
 * Execute a single reaper pass. Returns the count of reaped rows so the
 * caller can log + surface in metrics.
 *
 * Errors are caught + logged: a boot-time reaper must never crash the
 * server. The server will still come up with orphans; they'll be garbage-
 * collected on the next successful pass.
 */
/** Default liveness reader — an in-memory worker's activity, or null if it's
 *  not in this process (a cross-process zombie). */
async function defaultGetActivity(): Promise<
  (id: string) => { lastActivityAt: number; blockedSince: number | null } | null
> {
  const { getAgentManager } = await import('@/core/agent-manager');
  const mgr = getAgentManager();
  return (id: string) => {
    const w = mgr.get(id) as
      | { getActivity?: () => { lastActivityAt: number; blockedSince: number | null } }
      | undefined;
    if (!w) return null; // truly absent from this process → cross-process zombie
    // In memory but doesn't report activity (e.g. a CLI-backed worker) → it IS
    // alive; report it as freshly active so it's never mistaken for wedged.
    if (typeof w.getActivity !== 'function') return { lastActivityAt: Date.now(), blockedSince: null };
    return w.getActivity();
  };
}

export async function reapOrphanedSwarmNodes(
  opts: {
    /** Override age threshold (ms). Defaults to `config.swarm.orphanReaperIntervalMs`. */
    olderThanMs?: number;
    /** Override repository (tests). */
    repo?: Pick<SwarmNodeRepository, 'findRunningOlderThan' | 'cancelNodes' | 'reapUncollectedDetached'>;
    /**
     * Stop a reaped worker by id (node id == agent id). Injected for tests;
     * defaults to `AgentManager.stop(id, { cascade: true })`.
     */
    stopWorker?: (id: string) => void;
    /**
     * Liveness of an in-memory worker by id, or null if not in this process's
     * memory (a cross-process zombie). Injected for tests; defaults to
     * `AgentManager.getAgent(id).getActivity()`.
     */
    getActivity?: (id: string) => { lastActivityAt: number; blockedSince: number | null } | null;
    /** Worktree sweep options (tests); `false` skips the sweep. */
    worktrees?: false | Parameters<typeof reapStaleWorktrees>[0];
    /** Lane leftover sweep (tests); `false` skips it. */
    laneLeftovers?: false | { isActive: (ids: string[]) => Promise<Set<string>>; deps?: Parameters<typeof reapLaneLeftovers>[1] };
  } = {},
): Promise<ReapResult> {
  const cfg = getConfig();
  const olderThanMs = opts.olderThanMs ?? cfg.swarm?.orphanReaperIntervalMs ?? 600_000;
  const repo = opts.repo ?? swarmNodeRepository;

  let reaped = 0;
  let uncollectedDetached = 0;
  // Node id == agent id (1:1). Ids collected here get their worker actively
  // stopped (below): genuinely-stuck age-based orphans + detached-uncollected.
  const orphanIds = new Set<string>();

  // Age-based pass — liveness-gated. A stale `createdAt` alone can't tell a
  // wedged worker from one legitimately alive past the threshold, so we consult
  // each candidate's heartbeat: an in-memory worker that is BLOCKED (awaiting
  // approval/children) or still bumping activity is left alone; only a wedged
  // worker (in memory, not blocked, no recent activity) or a cross-process
  // zombie (not in memory) is cancelled + stopped.
  try {
    const getActivity = opts.getActivity ?? (await defaultGetActivity());
    const candidates = await repo.findRunningOlderThan(olderThanMs);
    const now = Date.now();
    // Inactivity window for the "wedged" verdict — deliberately INDEPENDENT of
    // (and larger than) the createdAt cutoff. A worker executing a tool or an
    // LLM call marks itself `blocked`, so a non-blocked worker that hasn't
    // bumped its heartbeat for this long is stuck in the loop's own glue code
    // (never legitimately minutes). Generous so short un-instrumented gaps
    // (a slow model call, compaction) can never false-positive.
    const inactivityMs = Math.max(olderThanMs, WEDGE_INACTIVITY_MS);
    const stale: string[] = [];
    for (const id of candidates) {
      const activity = getActivity(id);
      if (!activity) {
        stale.push(id); // cross-process zombie (crash leftover)
      } else if (activity.blockedSince !== null) {
        continue; // legitimately blocked (tool / LLM / approval / collect) — alive
      } else if (now - activity.lastActivityAt > inactivityMs) {
        stale.push(id); // in memory, not blocked, not progressing → wedged
      }
      // else: recently active → healthy → leave the row 'running'
    }
    if (stale.length > 0) {
      await repo.cancelNodes(stale, 'orphaned_stale');
      reaped = stale.length;
      for (const id of stale) orphanIds.add(id);
      coreLogger.warn(
        { reaped, candidates: candidates.length, olderThanMs },
        'Swarm orphan reaper — cancelled wedged/zombie nodes (healthy ones left running)',
      );
    } else {
      coreLogger.debug(
        { candidates: candidates.length, olderThanMs },
        'Swarm orphan reaper — no wedged nodes (all candidates alive or blocked)',
      );
    }
  } catch (err) {
    coreLogger.error(
      { err, olderThanMs },
      'Swarm orphan reaper age-based pass failed — continuing',
    );
  }

  // Second pass: detached subagents whose parent went terminal without
  // calling collect_children. These are budget + memory orphans, not
  // necessarily age-related, so the age threshold above would miss them.
  try {
    if (repo.reapUncollectedDetached) {
      const rows = await repo.reapUncollectedDetached();
      uncollectedDetached = rows.length;
      for (const r of rows) orphanIds.add(r.id);
      if (uncollectedDetached > 0) {
        coreLogger.warn(
          { uncollectedDetached, sample: rows.slice(0, 5) },
          'Swarm orphan reaper — cancelled detached subagents whose parent forgot to collect',
        );
      }
    }
  } catch (err) {
    coreLogger.error(
      { err },
      'Swarm orphan reaper uncollected-detached pass failed',
    );
  }

  // Actually stop the workers. Relabeling the row alone leaves a live orphan
  // running and burning budget until killed (RC5 D4 — the run-743d4b66 child ran
  // 30 min past its parent). Safe: `orphanIds` only holds detached children
  // whose parent is already terminal, plus age-based candidates that are wedged
  // or cross-process zombies (healthy/blocked workers were filtered out above).
  // `stop(cascade)` handles both an in-memory worker and a zombie (no-op if
  // neither).
  if (orphanIds.size > 0) {
    try {
      let stop = opts.stopWorker;
      if (!stop) {
        const { getAgentManager } = await import('@/core/agent-manager');
        const mgr = getAgentManager();
        stop = (id: string) => mgr.stop(id, { cascade: true });
      }
      for (const id of orphanIds) {
        try {
          stop(id);
        } catch (err) {
          coreLogger.error({ err, id }, 'Orphan reaper — failed to stop worker');
        }
      }
      coreLogger.warn({ stopped: orphanIds.size }, 'Orphan reaper — stopped orphaned workers');
    } catch (err) {
      coreLogger.error({ err }, 'Orphan reaper — could not load AgentManager to stop workers');
    }
  }

  // Worktrees left behind by children that are gone (a crash mid-run, or a
  // clean-up that git refused). Only while `swarm.worktreeIsolation` is on: an
  // install that never opted in must not have git run against its projects by
  // a background timer. Never deletes unmerged or uncommitted work.
  // Pipeline lanes (`lane-*`, parallel plan items) are created whatever that
  // flag says, so their leftovers are always swept — and only theirs.
  let staleWorktrees: StaleWorktreeResult | undefined;
  if (opts.worktrees !== false) {
    try {
      const isolation = cfg.swarm?.worktreeIsolation === true;
      const lanes = !isolation && hasLaneWorktrees(opts.worktrees?.root);
      if (isolation || lanes) staleWorktrees = await reapStaleWorktrees({ ...(opts.worktrees ?? {}), ...(lanes ? { only: isLaneWorktreeId } : {}) });
    } catch (err) {
      coreLogger.error({ err }, 'Swarm orphan reaper worktree pass failed');
    }
  }

  // Processes and labelled containers of lanes whose worktree is gone or whose
  // item is no longer pending/running: what a crash or a failed teardown left.
  let laneLeftovers: TeardownResult | undefined;
  if (opts.laneLeftovers !== false) {
    try {
      const isActive = opts.laneLeftovers?.isActive
        ?? (async (ids: string[]) => (await import('@/db/repositories/pipeline-repository')).pipelineRepository.activePlanItemIds(ids));
      laneLeftovers = await reapLaneLeftovers(isActive, { ...(opts.worktrees ? { root: opts.worktrees.root } : {}), ...opts.laneLeftovers?.deps });
    } catch (err) {
      coreLogger.error({ err }, 'Swarm orphan reaper lane leftover pass failed');
    }
  }

  return { reaped, olderThanMs, uncollectedDetached, staleWorktrees, laneLeftovers };
}

/**
 * How often the periodic loop checks for orphans. Deliberately NOT the same
 * config value as the row-staleness age threshold (`orphanReaperIntervalMs`,
 * user-facing as "Orphan reaper cadence (ms)") — that field is read fresh by
 * `reapOrphanedSwarmNodes()` on every tick to decide which rows are stale.
 * Coupling the two would mean lowering the cadence for faster sweeps also
 * lowers the staleness cutoff, cancelling nodes that are still legitimately
 * running.
 */
const DEFAULT_CHECK_INTERVAL_MS = 120_000;

/**
 * Run the reaper immediately (awaited, so boot-sequence steps that assume
 * the initial pass has completed — e.g. ledger reconcile — are ordered
 * correctly), then on a recurring interval. Returns a stop function (call on
 * shutdown), mirroring `AgentManager.startPeriodicCleanup`.
 *
 * Without the recurring part, orphans created after boot (a worker orphaned
 * mid-process, not just one left over from a crashed prior run) are only
 * ever cleaned up on the next restart.
 */
export async function startPeriodicOrphanReaper(
  checkIntervalMs: number = DEFAULT_CHECK_INTERVAL_MS,
): Promise<() => void> {
  const tick = () => {
    reapOrphanedSwarmNodes().catch(err =>
      coreLogger.error({ err }, 'Periodic swarm orphan reaper tick failed'),
    );
  };

  await reapOrphanedSwarmNodes().catch(err =>
    coreLogger.error({ err }, 'Initial swarm orphan reaper pass failed'),
  );
  const timer = setInterval(tick, checkIntervalMs);
  return () => clearInterval(timer);
}
