/**
 * Parallel plan-item lanes (docs/plans/parallel-pipeline-requirements.md).
 *
 * The unit of parallelism is one plan item running its WHOLE loop body in its
 * own git worktree. This module holds the two parts that do not need the
 * walker:
 *
 * - `scheduleLanes`: which pending items may start now, and why the others
 *   wait (R1, R2, R6). Pure.
 * - `runLanes`: the loop that starts lanes, runs each body through a port,
 *   merges one lane at a time into the run branch, runs the post-merge gates
 *   under the heavy-gate semaphore and rolls back a red merge (R3, R4, R5).
 *
 * The walker (`pipeline-manager.ts`) supplies the ports; the tests supply
 * fakes, so every rule here is checked without a model or a database.
 */
import type { LaneState, LaneWorktree } from '@/shared/pipeline-lanes';
import { touchesAlwaysSerial, touchesOverlap } from '@/shared/pipeline-lanes';
import { coreLogger } from '@/utils/logger';

export interface LaneItem {
  id: string;
  ordinal: number;
  title: string;
  status: string;
  dependsOn: string[];
  touches: string[] | null;
  parallel: 'auto' | 'serial';
  lane: LaneState | null;
}

export interface LaneLimits {
  /** The run's `maxParallelItems`, re-read every round (R6: no pause to change it). */
  maxParallelItems: number;
  /** Agent slots a NEW lane may take: the global cap minus running and reserved agents, minus one kept for chat. */
  freeAgentSlots: number;
  /** Token pool, spend so far and the per-item forecast; `perItem` null = no evidence yet. */
  budget: { pool: number; spent: number; perItem: number | null; spentByItem: Record<string, number> };
}

/** Failed merges after which an item stops being requeued and waits for the user. */
export const MAX_LANE_REQUEUES = 3;

const ACTIVE: ReadonlyArray<LaneState['state']> = ['running', 'merging', 'gating'];

export function laneActive(item: Pick<LaneItem, 'lane'>): boolean {
  return !!item.lane && ACTIVE.includes(item.lane.state);
}

/** Runs alone: the user pinned it, a conflict requeued it, or its footprint is unknown or always-serial. */
export function laneExclusive(item: Pick<LaneItem, 'parallel' | 'lane' | 'touches'>): boolean {
  return item.parallel === 'serial' || item.lane?.serial === true || touchesAlwaysSerial(item.touches);
}

function footprintsOverlap(a: LaneItem, b: LaneItem): boolean {
  if (a.touches === null || b.touches === null) return true;
  return a.touches.some(x => b.touches!.some(y => touchesOverlap(x, y)));
}

/** A dependency is met once merged (`done`) or deliberately dropped (`skipped`). */
function dependencyMet(items: LaneItem[], id: string): boolean {
  const dep = items.find(item => item.id === id);
  return !!dep && (dep.status === 'done' || dep.status === 'skipped');
}

export interface ScheduleResult {
  start: string[];
  /** Item id → why it is not starting (`queued (waiting for …)`). */
  waiting: Map<string, string>;
  /** Some waiting reason will clear by itself (a slot frees up); nothing needs the user. */
  transient: boolean;
}

/** Waiting reasons that hold back every later item too, so starts keep ordinal order. */
const HEAD_OF_LINE = /^(lane limit|agent slot|token pool|runs alone)/;

/**
 * Which pending items start now (R2): in ordinal order, an item starts when
 * its dependencies are merged, its footprint overlaps no running or held lane,
 * a lane, an agent slot and the budget forecast are free. An item held back by
 * a shared limit holds back everything after it; one held back only by its
 * own dependency or footprint lets a later independent item pass.
 */
export function scheduleLanes(items: LaneItem[], limits: LaneLimits): ScheduleResult {
  const sorted = [...items].sort((a, b) => a.ordinal - b.ordinal);
  const running = sorted.filter(item => item.status !== 'skipped' && laneActive(item));
  // A blocked lane holds its worktree: its footprint stays reserved. A skipped
  // item reserves nothing; one the user resumed competes for admission below.
  const held = sorted.filter(item => item.status !== 'skipped' && item.lane?.state === 'blocked' && !item.lane.resumeRequested);
  const occupied = [...running, ...held];
  const started: LaneItem[] = [];
  const waiting = new Map<string, string>();
  let transient = false;
  let blockedLine: string | null = null;

  const { pool, spent, perItem, spentByItem } = limits.budget;
  const reserveFor = (item: LaneItem) => perItem === null ? 0 : Math.max(0, perItem - (spentByItem[item.id] ?? 0));
  let reserved = running.reduce((sum, item) => sum + reserveFor(item), 0);

  for (const item of sorted) {
    // A resumed blocked lane is admitted like a new one (lane count, slots, budget).
    if (item.status !== 'pending' || laneActive(item) || (item.lane?.state === 'blocked' && !item.lane.resumeRequested)) continue;
    if (blockedLine) { waiting.set(item.id, blockedLine); continue; }
    const missing = item.dependsOn.filter(id => !dependencyMet(sorted, id));
    if (missing.length) {
      const names = missing.map(id => sorted.find(other => other.id === id)?.title ?? `unknown item ${id}`);
      waiting.set(item.id, `dependency not merged: ${names.join(', ')}`);
      continue;
    }
    const busy = [...occupied, ...started];
    const exclusive = laneExclusive(item);
    const loner = busy.find(other => laneExclusive(other));
    let reason: string | null = null;
    if (exclusive && busy.length) reason = `runs alone; waiting for ${busy.length} lane${busy.length === 1 ? '' : 's'} to finish`;
    else if (loner) reason = `serial item running: ${loner.title}`;
    else {
      const clash = busy.find(other => footprintsOverlap(item, other));
      if (clash) reason = `touches overlap with ${clash.title}`;
    }
    if (!reason && running.length + started.length >= Math.max(1, limits.maxParallelItems)) reason = `lane limit (${limits.maxParallelItems}) reached`;
    if (!reason && started.length >= limits.freeAgentSlots) { reason = 'agent slot (global agent cap reached)'; transient = true; }
    if (!reason && pool > 0 && perItem !== null && spent + reserved + perItem > pool) {
      reason = `token pool: ${spent} spent + ${reserved} reserved + ${perItem} forecast exceeds ${pool}`;
    }
    if (reason) {
      waiting.set(item.id, reason);
      // A serial item waiting for the lanes to drain must not be overtaken,
      // or it would wait forever behind a stream of later items.
      if (HEAD_OF_LINE.test(reason)) blockedLine = `queued behind ${item.title} (${reason})`;
      continue;
    }
    started.push(item);
    reserved += reserveFor(item);
  }
  return { start: started.map(item => item.id), waiting, transient };
}

/** A counting semaphore (the heavy-gate limit, default 1). The limit can change while held. */
export class Semaphore {
  private held = 0;
  private readonly waiters: Array<() => void> = [];
  constructor(private limit: number) {}

  setLimit(limit: number): void {
    this.limit = Math.max(1, limit);
    this.drain();
  }

  get inUse(): number { return this.held; }

  async run<T>(fn: () => Promise<T>): Promise<T> {
    if (this.held >= this.limit) await new Promise<void>(resolve => this.waiters.push(resolve));
    else this.held++;
    try {
      return await fn();
    } finally {
      this.held--;
      this.drain();
    }
  }

  private drain(): void {
    while (this.held < this.limit && this.waiters.length) {
      this.held++;
      this.waiters.shift()!();
    }
  }
}

const heavyGates = new Map<string, Semaphore>();

/**
 * The run's heavy-gate semaphore: post-merge gates AND the gate commands a
 * lane stage runs share it, so N lanes never start N full suites at once.
 */
export function heavyGateFor(pipelineId: string, limit = 1): Semaphore {
  let gate = heavyGates.get(pipelineId);
  if (!gate) heavyGates.set(pipelineId, gate = new Semaphore(limit));
  return gate;
}

export function releaseHeavyGate(pipelineId: string): void {
  heavyGates.delete(pipelineId);
}

/** What one pass through an item's loop body ended with. */
export type BodyOutcome =
  | { kind: 'passed'; output: string }
  /** A decision, an unanswered approval, a refusal or an error: only this lane stops (R5). */
  | { kind: 'blocked'; reason: string }
  /** The run itself was paused or stopped: the lane keeps its state and resume continues it. */
  | { kind: 'stopped' };

export interface LanePorts {
  loadItems(): Promise<LaneItem[]>;
  limits(): Promise<LaneLimits>;
  /** Whether the user paused or stopped the run. */
  runHalted(): Promise<boolean>;
  /** The project's current run-branch commit (the base when the run starts). */
  projectHead(): Promise<string>;
  /** The branch the project has checked out (the run branch); throws when HEAD is detached. */
  projectBranch(): Promise<string>;
  createWorktree(item: LaneItem, baseSha: string): Promise<LaneWorktree>;
  /** Take a saved worktree back after a restart; false when it is gone. */
  adoptWorktree(worktree: LaneWorktree): Promise<boolean>;
  /**
   * Run the item's loop body in its worktree, from `lane.walk` when set.
   * `progress` records the stage and the walker state at each stage boundary.
   */
  runBody(item: LaneItem, lane: LaneState, progress: (patch: Partial<Pick<LaneState, 'stage' | 'walk' | 'queueReason'>>) => Promise<void>): Promise<BodyOutcome>;
  /** Merge the lane's branch into the run branch. `head` is the merge commit. */
  merge(item: LaneItem, worktree: LaneWorktree): Promise<{ ok: true; head: string } | { ok: false; conflict: boolean; detail: string }>;
  /** Bring the green tip into a requeued lane's worktree; returns conflicted paths. */
  syncWorktree(worktree: LaneWorktree, greenSha: string): Promise<string[]>;
  /** The required gates on the merged tree. Called under the heavy-gate semaphore. */
  postMergeGates(item: LaneItem): Promise<{ ok: boolean; detail: string }>;
  /** Reset the run branch to `toSha`; refuses unless the checkout is on `branch` at `mergeHead`. */
  rollback(mergeHead: string, toSha: string, branch: string): Promise<void>;
  removeWorktree(worktree: LaneWorktree, merged: boolean): Promise<void>;
  /**
   * Stop what the lane left running: its processes, its labelled containers
   * (`lane-teardown.ts`). Called every time a lane stops running here — merged,
   * skipped, failed, requeued, blocked or halted. Must not throw.
   */
  teardown?(item: LaneItem, worktree: LaneWorktree | undefined): Promise<void>;
  saveLane(itemId: string, lane: LaneState | null, status?: 'pending' | 'running' | 'done' | 'failed'): Promise<void>;
  finishItem(item: LaneItem, output: string): Promise<void>;
  /** Run history: one entry per scheduling decision (R7). */
  record(event: string, payload: Record<string, unknown>): void;
  /** Resolves when something may have changed (an edit, a setting, a slot); the loop then reschedules. */
  wake(): Promise<void>;
  heavyGate: Semaphore;
}

export type LanesResult =
  | { kind: 'done' }
  | { kind: 'halted' }
  /** No lane can make progress: every remaining item waits on a blocked lane or the budget (R5). */
  | { kind: 'stalled'; reasons: Record<string, string> };

/**
 * Run the plan's pending items in lanes until none is left, the run is
 * halted, or nothing can move. One lane's exception never drops its siblings:
 * every lane promise settles into its own item's state.
 */
export async function runLanes(ports: LanePorts): Promise<LanesResult> {
  const inFlight = new Map<string, Promise<void>>();
  const lastReason = new Map<string, string>();
  let green = await ports.projectHead();
  // Reconcile before scheduling. `preMerge` is the merge intent and the last
  // green commit, saved before `git merge` runs and cleared, before the merge
  // lane is released, once the gates confirm green: a lane that still carries
  // it never had its merge confirmed. The run branch goes back to it, but only
  // from that merge's recorded commit on the recorded branch; anything else
  // (the user switched or moved the checkout, or the crash came before the
  // merge commit was recorded) halts the run instead of resetting.
  // Skipped items too: a skip does not undo a merge.
  for (const item of await ports.loadItems()) {
    const lane = item.lane;
    if (!lane?.preMerge || lane.state === 'done') continue;
    if (green !== lane.preMerge) {
      if (!lane.mergeHead || !lane.runBranch || green !== lane.mergeHead) {
        const branch = lane.runBranch ?? '(not recorded)';
        throw new Error(`"${item.title}" has a merge that was never confirmed green, but the run branch ${branch} is at ${green.slice(0, 12)}, `
          + `not at its recorded merge ${lane.mergeHead?.slice(0, 12) ?? '(not recorded)'}; last green commit ${lane.preMerge.slice(0, 12)}. `
          + `Nothing was reset, and resuming alone will not clear this: preserve any work on the checkout, then restore ${branch} `
          + `to the last green commit ${lane.preMerge.slice(0, 12)}${lane.mergeHead ? ` (or to the recorded merge ${lane.mergeHead.slice(0, 12)})` : ''} before resuming.`);
      }
      await ports.rollback(lane.mergeHead, lane.preMerge, lane.runBranch);
      ports.record('lane_merge_rolled_back', { itemId: item.id, title: item.title, from: green, to: lane.preMerge,
        reason: 'restart before the merge was confirmed green' });
      green = lane.preMerge;
    }
    const reconciled: LaneState = { ...lane, state: lane.state === 'merging' || lane.state === 'gating' ? 'running' : lane.state,
      mergeState: 'none', mergeHead: undefined, preMerge: undefined, runBranch: undefined };
    await ports.saveLane(item.id, reconciled);
    item.lane = reconciled;
  }
  let mergeLane: Promise<unknown> = Promise.resolve();
  /** One merge (and its post-merge gates) at a time, so `green` only moves past a green tree. */
  const merging = <T>(fn: () => Promise<T>): Promise<T> => {
    const next = mergeLane.then(fn, fn);
    mergeLane = next.catch(() => undefined);
    return next;
  };
  /** Set when a merge could not be rolled back: no further merge or start until a restart reconciles the run branch. */
  let mergeHalt: string | null = null;

  // Persist first: local state (e.g. mergeState 'merged') only moves once it is durable, so a failed save
  // cannot leave a merge looking confirmed after its rollback.
  const save = async (item: LaneItem, lane: LaneState | null, status?: 'pending' | 'running' | 'done' | 'failed') => {
    await ports.saveLane(item.id, lane ? { ...lane, updatedAt: new Date().toISOString() } : null, status);
    item.lane = lane;
    if (status) item.status = status;
  };
  const fresh = async (id: string) => (await ports.loadItems()).find(item => item.id === id);
  const skipped = async (id: string) => (await fresh(id))?.status === 'skipped';

  async function lane(item: LaneItem): Promise<void> {
    let worktree = item.lane?.worktree;
    /** The merge intent not yet reconciled: set while the run branch may hold an unconfirmed merge. */
    let unreconciled: string | null = null;
    try {
      // Merged and confirmed green before a restart: only the bookkeeping is left.
      if (item.lane?.mergeState === 'merged' && item.lane.passedOutput !== undefined) return await complete(item, worktree, item.lane.passedOutput);
      if (worktree && !(await ports.adoptWorktree(worktree))) worktree = undefined;
      if (!worktree) {
        // Always the last GREEN commit, never a merge still waiting for its gate.
        worktree = await ports.createWorktree(item, green);
        ports.record('lane_started', { itemId: item.id, title: item.title, base: green, worktree: worktree.path });
      } else {
        ports.record('lane_resumed', { itemId: item.id, title: item.title, stage: item.lane?.stage ?? null, worktree: worktree.path });
      }
      if (item.lane?.serial && item.lane.evidence && !item.lane.walk) {
        const conflicted = await ports.syncWorktree(worktree, green);
        if (conflicted.length) item.lane.evidence += `\nConflicted paths left in your worktree to resolve: ${conflicted.join(', ')}`;
      }
      await save(item, { ...item.lane, state: 'running', worktree, queueReason: undefined, block: undefined, resumeRequested: undefined,
        mergeState: item.lane?.mergeState === 'conflict' || item.lane?.mergeState === 'gate_failed' ? item.lane.mergeState : 'none' }, 'running');

      for (;;) {
        const progress = async (patch: Partial<Pick<LaneState, 'stage' | 'walk' | 'queueReason'>>) => { await save(item, { ...item.lane!, ...patch }); };
        const body: BodyOutcome = item.lane!.passedOutput !== undefined
          ? { kind: 'passed', output: item.lane!.passedOutput }
          : await ports.runBody(item, item.lane!, progress);
        if (await skipped(item.id)) return await dropSkipped(item, worktree);
        if (body.kind === 'stopped') return; // state stays `running`: resume continues the lane
        if (body.kind === 'blocked') {
          // Keeps its worktree and its saved cursor; only this lane waits.
          await save(item, { ...item.lane!, state: 'blocked',
            block: { kind: 'paused', reason: body.reason, at: new Date().toISOString() } }, 'pending');
          ports.record('lane_blocked', { itemId: item.id, title: item.title, reason: body.reason });
          return;
        }

        // The whole transaction — merge, gates, rollback, and the rollback after
        // an exception — runs inside the merge lane, so no sibling merges onto
        // a tree that is about to be rolled back.
        const outcome = await merging(async () => {
          if (mergeHalt) return { halt: mergeHalt };
          if (await skipped(item.id)) return 'skipped' as const;
          // Stopped, paused (by the user or the budget) or a pause still pending while this lane queued:
          // no merge intent, no git. Resume merges the saved output without running the body again.
          if (await ports.runHalted()) return 'halted' as const;
          const preMerge = green;
          let mergedHead: string | null = null;
          let runBranch = '';
          // Intent first: a crash from here on is reconciled at restart (above).
          unreconciled = preMerge;
          try {
            runBranch = await ports.projectBranch();
            await save(item, { ...item.lane!, state: 'merging', mergeState: 'merging', passedOutput: body.output, preMerge, runBranch });
            const merged = await ports.merge(item, worktree!);
            if (!merged.ok) {
              unreconciled = null;
              return { requeue: merged.detail, conflict: merged.conflict };
            }
            mergedHead = merged.head;
            await save(item, { ...item.lane!, state: 'gating', mergeState: 'gating', mergeHead: mergedHead });
            const gates = await ports.heavyGate.run(() => ports.postMergeGates(item));
            if (!gates.ok) {
              await ports.rollback(mergedHead, preMerge, runBranch);
              unreconciled = null;
              return { requeue: `post-merge gate failed: ${gates.detail}`, conflict: false };
            }
            // Re-read before done: a skip that landed during the gate rolls the merge back.
            if (await skipped(item.id)) {
              await ports.rollback(mergedHead, preMerge, runBranch);
              unreconciled = null;
              return 'skipped' as const;
            }
            // Confirmed green, durably, before the merge lane is released: a restart
            // must never roll back a merge a sibling has since built on.
            await save(item, { ...item.lane!, mergeState: 'merged', preMerge: undefined, runBranch: undefined });
            green = mergedHead;
            unreconciled = null;
            return 'merged' as const;
          } catch (err) {
            try {
              const head = mergedHead ?? await ports.projectHead();
              if (head !== preMerge) {
                // Only a merge this lane recorded is undone; an unexplained HEAD halts the merges.
                if (!mergedHead) throw new Error(`the run branch moved to ${head.slice(0, 12)} without a recorded merge`);
                await ports.rollback(mergedHead, preMerge, runBranch);
              }
              unreconciled = null;
            } catch (rollbackErr) {
              mergeHalt = `rolling back "${item.title}" failed: ${(rollbackErr as Error)?.message ?? String(rollbackErr)}`;
              coreLogger.error({ err: rollbackErr, itemId: item.id }, 'Pipeline lane rollback failed; merges halted');
              ports.record('lane_merges_halted', { itemId: item.id, title: item.title, reason: mergeHalt });
            }
            throw err;
          }
        });

        if (outcome === 'skipped') return await dropSkipped(item, worktree);
        if (outcome === 'merged') return await complete(item, worktree, body.output);
        if (outcome === 'halted') {
          // State stays `running` with the worktree: the resumed lane goes straight to the merge and its gates.
          await save(item, { ...item.lane!, passedOutput: body.output, queueReason: undefined });
          ports.record('lane_merge_halted', { itemId: item.id, title: item.title });
          return;
        }
        if ('halt' in outcome) {
          // Its body passed; it merges without running again once the run branch is reconciled.
          await save(item, { ...item.lane!, state: 'blocked', passedOutput: body.output,
            block: { kind: 'failed', reason: `merges halted: ${outcome.halt}`, at: new Date().toISOString() } }, 'pending');
          ports.record('lane_blocked', { itemId: item.id, title: item.title, reason: outcome.halt });
          return;
        }
        const requeues = (item.lane!.requeues ?? 0) + 1;
        if (requeues > MAX_LANE_REQUEUES) {
          // A merge that keeps failing needs a person, not another paid pass.
          await save(item, { ...item.lane!, state: 'blocked', passedOutput: undefined, preMerge: undefined, mergeHead: undefined, runBranch: undefined, requeues,
            mergeState: outcome.conflict ? 'conflict' : 'gate_failed', evidence: outcome.requeue,
            block: { kind: 'failed', reason: `merge failed ${requeues} times: ${outcome.requeue}`, at: new Date().toISOString() } }, 'pending');
          ports.record('lane_blocked', { itemId: item.id, title: item.title, reason: outcome.requeue, requeues });
          return;
        }
        // R4: back into its loop, alone, on top of the new tip, with the evidence.
        await save(item, { ...item.lane!, state: 'queued', serial: true, walk: undefined, passedOutput: undefined, preMerge: undefined, mergeHead: undefined, runBranch: undefined, requeues,
          mergeState: outcome.conflict ? 'conflict' : 'gate_failed', evidence: outcome.requeue,
          queueReason: 'requeued to run alone after a failed merge' }, 'pending');
        ports.record('lane_requeued_serial', { itemId: item.id, title: item.title, reason: outcome.requeue,
          touchesDeclarationWrong: outcome.conflict });
        return;
      }
    } catch (err) {
      const reason = (err as Error)?.message ?? String(err);
      coreLogger.error({ err, itemId: item.id }, 'Pipeline lane failed');
      // A merge the lane could not roll back keeps its intent (`preMerge`): the restart reconciles it.
      await save(item, { ...item.lane, state: 'blocked', worktree,
        // A merge confirmed green stays merged: resuming only finishes the bookkeeping.
        ...(unreconciled ? {} : { preMerge: undefined, mergeHead: undefined, runBranch: undefined,
          mergeState: item.lane?.mergeState === 'merged' ? 'merged' as const : 'none' as const }),
        block: { kind: 'failed', reason, at: new Date().toISOString() } }, 'pending')
        .catch(saveErr => coreLogger.error({ err: saveErr, itemId: item.id }, 'Could not record the failed lane'));
      ports.record('lane_failed', { itemId: item.id, title: item.title, reason });
    } finally {
      // Nothing a lane started for testing outlives it, whatever ended it.
      await stopLeftovers(item, worktree);
    }
  }

  /** Before a worktree goes, and whenever a lane stops running here. */
  async function stopLeftovers(item: LaneItem, worktree: LaneWorktree | undefined): Promise<void> {
    await ports.teardown?.(item, worktree).catch(err => coreLogger.error({ err, itemId: item.id }, 'Lane teardown failed; the orphan reaper retries'));
  }

  /** After the merge was confirmed green: mark the item done and release its worktree. */
  async function complete(item: LaneItem, worktree: LaneWorktree | undefined, output: string): Promise<void> {
    const head = item.lane?.mergeHead ?? green;
    await ports.finishItem(item, output);
    await save(item, { ...item.lane!, state: 'done', mergeState: 'merged', walk: undefined, passedOutput: undefined, preMerge: undefined, mergeHead: undefined }, 'done');
    ports.record('lane_merged', { itemId: item.id, title: item.title, head });
    await stopLeftovers(item, worktree);
    if (worktree) await ports.removeWorktree(worktree, true);
  }

  /** A skipped item gives up its lane: its work is kept on its branch, its worktree and footprint are released. */
  async function dropSkipped(item: LaneItem, worktree: LaneWorktree | undefined): Promise<void> {
    await stopLeftovers(item, worktree);
    if (worktree) {
      await ports.removeWorktree(worktree, false).catch(err =>
        coreLogger.error({ err, itemId: item.id }, 'Could not remove a skipped lane worktree; the orphan reaper takes it'));
    }
    item.lane = { ...item.lane!, state: 'done', worktree: undefined, walk: undefined, passedOutput: undefined, preMerge: undefined, mergeHead: undefined, runBranch: undefined };
    await ports.saveLane(item.id, item.lane);
    ports.record('lane_skipped', { itemId: item.id, title: item.title });
  }

  for (;;) {
    if (await ports.runHalted()) {
      await Promise.allSettled(inFlight.values());
      return { kind: 'halted' };
    }
    const items = await ports.loadItems();
    for (const item of items) {
      if (inFlight.has(item.id)) continue;
      // Skipped while blocked or before a restart: no callback runs for it any more, so release it here.
      if (item.status === 'skipped') {
        if (item.lane && item.lane.state !== 'done') await dropSkipped(item, item.lane.worktree);
        continue;
      }
      // In-flight lanes from before a restart or a pause continue from their saved stage.
      // A blocked lane the user resumed goes through admission below, like a new one.
      if (!laneActive(item)) continue;
      ports.record('lane_scheduled', { itemId: item.id, title: item.title, decision: 'resumed', stage: item.lane?.stage ?? null });
      inFlight.set(item.id, lane(item).finally(() => inFlight.delete(item.id)));
    }
    const limits = await ports.limits();
    const plan = scheduleLanes(items.map(item => inFlight.has(item.id) && !laneActive(item) ? { ...item, lane: { ...item.lane!, state: 'running' } } : item), limits);
    for (const id of mergeHalt ? [] : plan.start) {
      const item = items.find(candidate => candidate.id === id)!;
      lastReason.delete(id);
      ports.record('lane_scheduled', { itemId: id, title: item.title, decision: item.lane?.state === 'blocked' ? 'resumed' : 'started', ordinal: item.ordinal });
      // Claimed before the next round reads the plan, so it cannot start twice.
      item.lane = { ...item.lane, state: 'running', queueReason: undefined };
      inFlight.set(id, lane(item).finally(() => inFlight.delete(id)));
    }
    for (const [id, reason] of plan.waiting) {
      if (lastReason.get(id) === reason) continue;
      lastReason.set(id, reason);
      const item = items.find(candidate => candidate.id === id)!;
      ports.record('lane_scheduled', { itemId: id, title: item.title, decision: 'queued', reason });
      await ports.saveLane(id, { ...item.lane, state: item.lane?.state === 'blocked' ? 'blocked' : 'queued', queueReason: reason, updatedAt: new Date().toISOString() });
    }
    if (!inFlight.size && (mergeHalt || !plan.start.length)) {
      const remaining = items.filter(item => item.status === 'pending' || item.status === 'running');
      if (!remaining.length) return { kind: 'done' };
      if (!plan.transient || mergeHalt) {
        const reasons: Record<string, string> = {};
        for (const item of remaining) {
          reasons[item.id] = item.lane?.block?.reason ?? (mergeHalt ? `merges halted: ${mergeHalt}` : plan.waiting.get(item.id) ?? 'waiting');
        }
        return { kind: 'stalled', reasons };
      }
    }
    await Promise.race([...inFlight.values(), ports.wake()]);
  }
}

/**
 * The repository a run works in, when it names one: set explicitly
 * (`update_pipeline_items` repoPath) or by its approved permission profile.
 * Wins over the session's project folder, which may not be the repo (#32).
 */
export function runRepoPath(metadata: Record<string, unknown> | null | undefined): string | null {
  const explicit = metadata?.repoPath;
  if (typeof explicit === 'string' && explicit) return explicit;
  const profile = (metadata?.permissionProfile as { repoPath?: unknown } | undefined)?.repoPath;
  return typeof profile === 'string' && profile ? profile : null;
}
