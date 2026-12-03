/**
 * Parallel plan-item lanes, driven through fake ports: no model, no database,
 * no git (the git-backed ports have their own suite, pipeline-lanes-git.test.ts).
 * Every scenario is deterministic: a lane's body runs until the test releases
 * it, and concurrency is read from what the fakes saw, not from timing.
 */
import { describe, expect, test } from 'vitest';
import type { LaneState, LaneWorktree } from '@/shared/pipeline-lanes';
import { normalizeTouch, normalizeTouches, touchesAlwaysSerial, touchesOverlap } from '@/shared/pipeline-lanes';
import { type BodyOutcome, type LaneItem, type LaneLimits, type LanePorts, runLanes, Semaphore, scheduleLanes } from './pipeline-lanes';

function item(id: string, ordinal: number, extra: Partial<LaneItem> = {}): LaneItem {
  return { id, ordinal, title: id, status: 'pending', dependsOn: [], touches: [`src/${id}.ts`], parallel: 'auto', lane: null, ...extra };
}

const limits = (extra: Partial<LaneLimits> = {}): LaneLimits => ({
  maxParallelItems: 3, freeAgentSlots: 8, budget: { pool: 0, spent: 0, perItem: null, spentByItem: {} }, ...extra,
});

function deferred<T = void>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>(r => { resolve = r; });
  return { promise, resolve };
}

/** In-memory run: items, a linear "run branch" of commit ids, and a log. */
class FakeRun implements LanePorts {
  items: LaneItem[];
  head = 'c0';
  commits = 0;
  log: Array<{ event: string; payload: Record<string, unknown> }> = [];
  running = new Set<string>();
  maxRunning = 0;
  startOrder: string[] = [];
  bases: Record<string, string> = {};
  /** Item id → body script; default passes at once. */
  bodies: Record<string, (item: LaneItem, lane: LaneState, progress: (p: Pick<LaneState, 'stage' | 'walk'>) => Promise<void>) => Promise<BodyOutcome>> = {};
  mergeResult: Record<string, { ok: false; conflict: boolean; detail: string }[]> = {};
  gateResult: Record<string, Array<{ ok: boolean; detail: string } | Error>> = {};
  gateHold: Record<string, Promise<void>> = {};
  rollbacks: Array<[string, string]> = [];
  removed: Array<[string, boolean]> = [];
  synced: string[] = [];
  halted = false;
  limitsNow: LaneLimits = limits();
  heavyGate = new Semaphore(1);
  heavyMax = 0;
  bodyCalls: Record<string, LaneState[]> = {};
  private wakers: Array<() => void> = [];

  constructor(items: LaneItem[]) { this.items = items; }

  get(id: string) { return this.items.find(i => i.id === id)!; }
  poke() { const w = this.wakers.splice(0); for (const f of w) f(); }
  events(name: string) { return this.log.filter(e => e.event === name); }

  async loadItems() { return this.items.map(i => ({ ...i, lane: i.lane ? { ...i.lane } : null })); }
  async limits() { return this.limitsNow; }
  async runHalted() { return this.halted; }
  async projectHead() { return this.head; }
  /** The branch the project checkout is on. */
  branch = 'main';
  async projectBranch() { return this.branch; }
  async createWorktree(i: LaneItem, base: string): Promise<LaneWorktree> {
    this.bases[i.id] = base;
    return { id: `lane-${i.id}`, path: `/wt/${i.id}`, branch: `octipus/lane-${i.id}`, baseSha: base, repoRoot: '/repo' };
  }
  async adoptWorktree() { return true; }
  async runBody(i: LaneItem, lane: LaneState, progress: (p: Pick<LaneState, 'stage' | 'walk'>) => Promise<void>): Promise<BodyOutcome> {
    (this.bodyCalls[i.id] ??= []).push({ ...lane });
    this.running.add(i.id);
    this.startOrder.push(i.id);
    this.maxRunning = Math.max(this.maxRunning, this.running.size);
    try {
      return await (this.bodies[i.id]?.(i, lane, progress) ?? Promise.resolve({ kind: 'passed', output: `${i.id} ok` } as BodyOutcome));
    } finally {
      this.running.delete(i.id);
    }
  }
  async merge(i: LaneItem) {
    const scripted = this.mergeResult[i.id]?.shift();
    if (scripted) return scripted;
    this.mergedOnto[i.id] = this.head;
    this.head = `m${++this.commits}-${i.id}`;
    return { ok: true as const, head: this.head };
  }
  async syncWorktree(w: LaneWorktree, sha: string) { this.synced.push(`${w.id}@${sha}`); return []; }
  async postMergeGates(i: LaneItem) {
    this.heavyMax = Math.max(this.heavyMax, this.heavyGate.inUse);
    await this.gateHold[i.id];
    const r = this.gateResult[i.id]?.shift();
    if (r instanceof Error) throw r;
    return r ?? { ok: true, detail: 'green' };
  }
  rollbackHold: Promise<void> | null = null;
  rollbackFails = false;
  /** Where each merge landed: the run-branch head it was made on. */
  mergedOnto: Record<string, string> = {};
  /** Like `rollbackProject`: refuses when HEAD is not the merge it is asked to undo. */
  async rollback(mergeHead: string, to: string, branch: string) {
    this.rollbacks.push([mergeHead, to]);
    if (this.rollbackHold) await this.rollbackHold;
    if (this.rollbackFails) throw new Error('rollback refused: reset --keep failed');
    if (this.branch !== branch) throw new Error(`rollback refused: checkout is on ${this.branch}, not ${branch}`);
    if (this.head !== mergeHead) throw new Error(`rollback refused: HEAD moved to ${this.head}`);
    this.head = to;
  }
  async removeWorktree(w: LaneWorktree, merged: boolean) { this.removed.push([w.id, merged]); }
  async saveLane(id: string, lane: LaneState | null, status?: 'pending' | 'running' | 'done' | 'failed') {
    const it = this.get(id);
    it.lane = lane ? { ...lane } : null;
    if (status) it.status = status;
    this.poke();
  }
  finishHold: Record<string, Promise<void>> = {};
  async finishItem(i: LaneItem) { await this.finishHold[i.id]; this.get(i.id).status = 'done'; }
  record(event: string, payload: Record<string, unknown>) { this.log.push({ event, payload }); }
  wake() { return new Promise<void>(resolve => { this.wakers.push(resolve); setTimeout(resolve, 5); }); }
}

describe('touches: normalization and overlap', () => {
  test('normalizes ., .., // and trailing /; rejects absolute and escaping paths', () => {
    expect(normalizeTouch('./src//a/../b/')).toBe('src/b');
    expect(normalizeTouch('src\\win\\x.ts')).toBe('src/win/x.ts');
    expect(normalizeTouch('.')).toBe('**');
    for (const bad of ['/etc/passwd', '~/x', 'C:\\x', '../outside', 'a/../../b', '']) expect(() => normalizeTouch(bad)).toThrow();
    expect(normalizeTouches(['a/', './a', 'a//'])).toEqual(['a']);
    expect(normalizeTouches(undefined)).toBeNull();
  });

  test('glob semantics are explicit: * within a segment, ** across segments, directories cover their contents', () => {
    expect(touchesOverlap('src/a.ts', 'src/b.ts')).toBe(false);
    expect(touchesOverlap('src', 'src/b.ts')).toBe(true);
    expect(touchesOverlap('src/*.ts', 'src/a.ts')).toBe(true);
    expect(touchesOverlap('src/*.ts', 'src/a/b.ts')).toBe(false);
    expect(touchesOverlap('src/**/*.ts', 'src/a/b.ts')).toBe(true);
    expect(touchesOverlap('src/*', 'src/a/b.ts')).toBe(true); // src/a is a directory the glob matches
    expect(touchesOverlap('src/foo', 'src/*/x.ts')).toBe(true); // the literal may be a directory holding matches
    expect(touchesOverlap('docs/*.md', 'src/*.ts')).toBe(false);
    expect(touchesOverlap('src/*.ts', 'src/*.md')).toBe(true); // glob vs glob is conservative
  });

  test('migrations, baselines and the plan document are always serial; no declaration means everything', () => {
    expect(touchesAlwaysSerial(['src/db/migrations/0300_x.sql'])).toBe(true);
    expect(touchesAlwaysSerial(['db-schema'])).toBe(true);
    expect(touchesAlwaysSerial(['eval/results/decisions/x.baseline.json'])).toBe(true);
    expect(touchesAlwaysSerial(['docs/plans/parallel-pipeline-requirements.md'])).toBe(true);
    expect(touchesAlwaysSerial(['src'])).toBe(true); // a directory holding the schema
    expect(touchesAlwaysSerial(['src/core/agent/x.ts'])).toBe(false);
    expect(touchesAlwaysSerial(null)).toBe(true);
  });
});

describe('R1: dependsOn and touches order the lanes', () => {
  test('B (depends on A) never starts before A merged; C (touches what A touches) never runs beside A', async () => {
    const run = new FakeRun([
      item('A', 0, { touches: ['src/shared.ts'] }),
      item('B', 1, { dependsOn: ['A'] }),
      item('C', 2, { touches: ['src/shared.ts'] }),
    ]);
    const releaseA = deferred();
    run.bodies.A = async () => { await releaseA.promise; return { kind: 'passed', output: 'A' }; };
    run.bodies.B = async () => { expect(run.get('A').status).toBe('done'); return { kind: 'passed', output: 'B' }; };
    run.bodies.C = async () => { expect(run.running.has('A')).toBe(false); return { kind: 'passed', output: 'C' }; };
    const done = runLanes(run);
    await new Promise(r => setTimeout(r, 20));
    expect([...run.running]).toEqual(['A']);
    const queued = Object.fromEntries(run.events('lane_scheduled').filter(e => e.payload.decision === 'queued').map(e => [e.payload.itemId, e.payload.reason]));
    expect(queued.B).toMatch(/dependency not merged: A/);
    expect(queued.C).toMatch(/touches overlap with A/);
    releaseA.resolve();
    expect(await done).toEqual({ kind: 'done' });
    expect(run.items.map(i => i.status)).toEqual(['done', 'done', 'done']);
  });

  test('an unknown dependency id waits instead of starting', () => {
    const plan = scheduleLanes([item('A', 0, { dependsOn: ['ghost'] })], limits());
    expect(plan.start).toEqual([]);
    expect(plan.waiting.get('A')).toMatch(/unknown item ghost/);
  });
});

describe('R2: the scheduler', () => {
  test('maxParallelItems=3 and five independent items: at most three at once, starts in ordinal order', async () => {
    const run = new FakeRun(['e', 'd', 'c', 'b', 'a'].map((id, n) => item(id, 4 - n)));
    const gates: Record<string, ReturnType<typeof deferred<void>>> = {};
    for (const i of run.items) {
      gates[i.id] = deferred();
      run.bodies[i.id] = async () => { await gates[i.id].promise; return { kind: 'passed', output: i.id }; };
    }
    const done = runLanes(run);
    await new Promise(r => setTimeout(r, 20));
    expect(run.startOrder).toEqual(['a', 'b', 'c']);
    expect(run.events('lane_scheduled').find(e => e.payload.itemId === 'd')?.payload.reason).toMatch(/lane limit \(3\)/);
    gates.b.resolve();
    await new Promise(r => setTimeout(r, 20));
    expect(run.startOrder).toEqual(['a', 'b', 'c', 'd']);
    for (const g of Object.values(gates)) g.resolve();
    expect(await done).toEqual({ kind: 'done' });
    expect(run.maxRunning).toBe(3);
    expect(run.startOrder).toEqual(['a', 'b', 'c', 'd', 'e']);
  });

  test('an item waiting for a shared limit is not overtaken by a later one', () => {
    const plan = scheduleLanes([item('A', 0), item('S', 1, { parallel: 'serial' }), item('B', 2)],
      limits({ maxParallelItems: 3 }));
    expect(plan.start).toEqual(['A']);
    expect(plan.waiting.get('S')).toMatch(/runs alone/);
    expect(plan.waiting.get('B')).toMatch(/queued behind S/);
  });
});

describe('R5: a decision blocks only its own lane', () => {
  test('A waits on a user decision while B and C finish and merge; resuming A resumes only A', async () => {
    const run = new FakeRun([item('A', 0), item('B', 1), item('C', 2)]);
    let aCalls = 0;
    run.bodies.A = async (_i, lane, progress) => {
      aCalls++;
      if (aCalls === 1) {
        await progress({ stage: 'Implement', walk: { cursor: 'implement', note: 'saved' } });
        return { kind: 'blocked', reason: 'decision: pick the storage format' };
      }
      expect(lane.walk).toEqual({ cursor: 'implement', note: 'saved' });
      return { kind: 'passed', output: 'A' };
    };
    const first = await runLanes(run);
    // Nothing left that can move without the user: the run as a whole pauses.
    expect(first.kind).toBe('stalled');
    expect(run.items.map(i => i.status)).toEqual(['pending', 'done', 'done']);
    expect(run.get('A').lane).toMatchObject({ state: 'blocked', worktree: { id: 'lane-A' }, walk: { cursor: 'implement' } });
    expect(run.removed.map(([id]) => id)).not.toContain('lane-A'); // the blocked lane keeps its worktree
    const bodiesBefore = { B: run.bodyCalls.B.length, C: run.bodyCalls.C.length };

    run.get('A').lane = { ...run.get('A').lane!, resumeRequested: true };
    expect(await runLanes(run)).toEqual({ kind: 'done' });
    expect(run.get('A').status).toBe('done');
    expect({ B: run.bodyCalls.B.length, C: run.bodyCalls.C.length }).toEqual(bodiesBefore);
    expect(run.events('lane_resumed').map(e => e.payload.itemId)).toEqual(['A']);
  });

  test('one lane throwing does not drop its siblings, and never fails the run', async () => {
    const run = new FakeRun([item('A', 0), item('B', 1), item('C', 2)]);
    run.bodies.A = async () => { throw new Error('provider refused'); };
    const result = await runLanes(run);
    expect(result.kind).toBe('stalled');
    expect(run.items.map(i => i.status)).toEqual(['pending', 'done', 'done']);
    expect(run.get('A').lane?.block).toMatchObject({ kind: 'failed', reason: 'provider refused' });
  });
});

describe('R6: budget and settings while running', () => {
  test('a pool that fits two more items, with three lanes free, starts exactly two', () => {
    const plan = scheduleLanes([item('A', 0), item('B', 1), item('C', 2)],
      limits({ maxParallelItems: 3, budget: { pool: 1_000, spent: 700, perItem: 150, spentByItem: {} } }));
    expect(plan.start).toEqual(['A', 'B']);
    expect(plan.waiting.get('C')).toMatch(/token pool/);
  });

  test('running lanes reserve their forecast minus what they already spent', () => {
    const running = item('R', 0, { status: 'running', lane: { state: 'running' } });
    const plan = scheduleLanes([running, item('A', 1), item('B', 2)],
      limits({ budget: { pool: 1_000, spent: 600, perItem: 200, spentByItem: { R: 150 } } }));
    // 600 + 50 (R) + 200 (A) = 850 fits; + 200 (B) = 1050 does not.
    expect(plan.start).toEqual(['A']);
  });

  test('raising maxParallelItems mid-run starts more lanes without a pause', async () => {
    const run = new FakeRun([item('A', 0), item('B', 1), item('C', 2)]);
    run.limitsNow = limits({ maxParallelItems: 1 });
    const hold = deferred();
    for (const id of ['A', 'B', 'C']) run.bodies[id] = async () => { await hold.promise; return { kind: 'passed', output: id }; };
    const done = runLanes(run);
    await new Promise(r => setTimeout(r, 20));
    expect([...run.running]).toEqual(['A']);
    run.limitsNow = limits({ maxParallelItems: 3 });
    await new Promise(r => setTimeout(r, 30));
    expect(run.running.size).toBe(3);
    hold.resolve();
    expect(await done).toEqual({ kind: 'done' });
    expect(run.events('lane_blocked')).toEqual([]);
  });

  test('no free agent slot is a wait, not a failure: nothing is blocked and the lane starts once a slot frees', async () => {
    const run = new FakeRun([item('A', 0)]);
    run.limitsNow = limits({ freeAgentSlots: 0 });
    const done = runLanes(run);
    await new Promise(r => setTimeout(r, 20));
    expect(run.startOrder).toEqual([]);
    expect(run.get('A').lane).toMatchObject({ state: 'queued', queueReason: expect.stringMatching(/agent slot/) });
    run.limitsNow = limits({ freeAgentSlots: 1 });
    expect(await done).toEqual({ kind: 'done' });
    expect(run.get('A').lane?.block).toBeUndefined();
  });
});

describe('R4: merge lane and post-merge gates', () => {
  test('a conflict requeues the item to run alone with the conflict as evidence, and it then finishes green', async () => {
    const run = new FakeRun([item('A', 0), item('B', 1)]);
    run.mergeResult.B = [{ ok: false, conflict: true, detail: 'merge conflict in src/log.ts' }];
    expect(await runLanes(run)).toEqual({ kind: 'done' });
    expect(run.items.map(i => i.status)).toEqual(['done', 'done']);
    const requeue = run.events('lane_requeued_serial');
    expect(requeue).toHaveLength(1);
    expect(requeue[0].payload).toMatchObject({ itemId: 'B', touchesDeclarationWrong: true });
    expect(run.bodyCalls.B).toHaveLength(2);
    expect(run.bodyCalls.B[1]).toMatchObject({ serial: true, evidence: expect.stringContaining('merge conflict') });
    expect(run.synced).toEqual([expect.stringMatching(/^lane-B@m\d-A$/)]);
  });

  test('a red post-merge gate rolls the run branch back and requeues the item', async () => {
    const run = new FakeRun([item('A', 0)]);
    run.gateResult.A = [{ ok: false, detail: 'npm test exit 1' }];
    expect(await runLanes(run)).toEqual({ kind: 'done' });
    expect(run.rollbacks).toEqual([['m1-A', 'c0']]);
    expect(run.get('A').status).toBe('done');
    expect(run.head).toBe('m2-A');
  });

  test('a lane worktree is based on the last green commit, never on a merge still waiting for its gate', async () => {
    const run = new FakeRun([item('A', 0), item('B', 1)]);
    run.limitsNow = limits({ maxParallelItems: 2 });
    const holdGate = deferred();
    const holdB = deferred();
    run.gateHold.A = holdGate.promise;
    // B frees its lane by blocking while A's merge is still gating: C starts then.
    run.bodies.B = async () => { await holdB.promise; return { kind: 'blocked', reason: 'decision' }; };
    run.items.push(item('C', 2));
    const done = runLanes(run);
    await new Promise(r => setTimeout(r, 20));
    expect(run.get('A').lane?.state).toBe('gating');
    expect(run.head).toBe('m1-A');
    holdB.resolve();
    await new Promise(r => setTimeout(r, 20));
    expect(run.bases.C).toBe('c0');
    expect(run.get('C').status).not.toBe('pending');
    holdGate.resolve();
    expect((await done).kind).toBe('stalled'); // only B, blocked on its decision, is left
    expect(run.get('C').status).toBe('done');
  });

  test('an exception in the post-merge gate rolls back the merge and leaves the siblings running', async () => {
    const run = new FakeRun([item('A', 0), item('B', 1)]);
    run.gateResult.A = [new Error('gate runner crashed')];
    const result = await runLanes(run);
    expect(result.kind).toBe('stalled');
    expect(run.rollbacks).toEqual([['m1-A', 'c0']]);
    expect(run.get('B').status).toBe('done');
    expect(run.get('A').lane?.block).toMatchObject({ kind: 'failed', reason: 'gate runner crashed' });
  });

  test('the heavy-gate semaphore covers gate commands inside lane stages as well as post-merge gates', async () => {
    const run = new FakeRun([item('A', 0), item('B', 1)]);
    let concurrent = 0;
    let peak = 0;
    const heavy = async () => run.heavyGate.run(async () => {
      concurrent++; peak = Math.max(peak, concurrent);
      await new Promise(r => setTimeout(r, 10));
      concurrent--;
    });
    run.bodies.A = async () => ({ kind: 'passed', output: 'A' });
    run.bodies.B = async () => { await heavy(); await heavy(); return { kind: 'passed', output: 'B' }; };
    const original = run.postMergeGates.bind(run);
    run.postMergeGates = async (i: LaneItem) => { concurrent++; peak = Math.max(peak, concurrent); await new Promise(r => setTimeout(r, 10)); concurrent--; return original(i); };
    expect(await runLanes(run)).toEqual({ kind: 'done' });
    expect(peak).toBe(1);
  });

  test('a restart while a merge waited for its gate rolls it back and merges again without re-running the body', async () => {
    const run = new FakeRun([item('A', 0, { status: 'running', lane: { state: 'gating', mergeState: 'gating', passedOutput: 'A done',
      preMerge: 'c0', mergeHead: 'm9-A', runBranch: 'main', worktree: { id: 'lane-A', path: '/wt/A', branch: 'octipus/lane-A', baseSha: 'c0', repoRoot: '/repo' } } })]);
    run.head = 'm9-A';
    expect(await runLanes(run)).toEqual({ kind: 'done' });
    expect(run.rollbacks[0]).toEqual(['m9-A', 'c0']);
    expect(run.bodyCalls.A).toBeUndefined();
    expect(run.get('A').status).toBe('done');
  });
});

describe('a halt reaches the lanes queued on the merge lane', () => {
  test('B queued behind A\'s gate does not merge once the run halts; resume merges it once without its body', async () => {
    const run = new FakeRun([item('A', 0), item('B', 1)]);
    run.limitsNow = limits({ maxParallelItems: 2 });
    const holdGate = deferred();
    const bodyB = deferred();
    run.gateHold.A = holdGate.promise;
    run.bodies.A = async () => ({ kind: 'passed', output: 'A ok' });
    run.bodies.B = async () => { await bodyB.promise; return { kind: 'passed', output: 'B ok' }; };
    const first = runLanes(run);
    await new Promise(r => setTimeout(r, 20));
    expect(run.get('A').lane?.state).toBe('gating');
    bodyB.resolve();
    await new Promise(r => setTimeout(r, 20)); // B's body passed: it waits for the merge lane
    run.halted = true;
    holdGate.resolve();
    expect(await first).toEqual({ kind: 'halted' });
    expect(run.head).toBe('m1-A');
    expect(Object.keys(run.mergedOnto)).toEqual(['A']);
    expect(run.get('B')).toMatchObject({ status: 'running', lane: { state: 'running', mergeState: 'none', passedOutput: 'B ok', worktree: { id: 'lane-B' } } });
    expect(run.get('B').lane?.preMerge).toBeUndefined();
    expect(run.events('lane_merge_halted')).toHaveLength(1);

    run.halted = false;
    expect(await runLanes(run)).toEqual({ kind: 'done' });
    expect(run.items.map(i => i.status)).toEqual(['done', 'done']);
    expect(run.bodyCalls.B).toHaveLength(1);
    expect(run.head).toBe('m2-B');
    expect(run.events('lane_merged').map(e => e.payload.itemId)).toEqual(['A', 'B']);
  });
});

describe('user skips are re-read', () => {
  test('a skip during the body drops the lane: no merge, worktree removed, item stays skipped', async () => {
    const run = new FakeRun([item('A', 0)]);
    run.bodies.A = async () => { run.get('A').status = 'skipped'; return { kind: 'passed', output: 'A' }; };
    expect(await runLanes(run)).toEqual({ kind: 'done' });
    expect(run.get('A').status).toBe('skipped');
    expect(run.head).toBe('c0');
    expect(run.removed).toEqual([['lane-A', false]]);
  });

  test('a skip during the post-merge gate rolls the merge back before the item could be marked done', async () => {
    const run = new FakeRun([item('A', 0)]);
    const original = run.postMergeGates.bind(run);
    run.postMergeGates = async (i: LaneItem) => { run.get('A').status = 'skipped'; return original(i); };
    expect(await runLanes(run)).toEqual({ kind: 'done' });
    expect(run.get('A').status).toBe('skipped');
    expect(run.rollbacks).toEqual([['m1-A', 'c0']]);
  });
});

test('a halted run waits for its lanes and keeps their state for resume', async () => {
  const run = new FakeRun([item('A', 0)]);
  run.bodies.A = async (_i, _l, progress) => { await progress({ stage: 'QA', walk: { cursor: 'qa' } }); run.halted = true; return { kind: 'stopped' }; };
  expect(await runLanes(run)).toEqual({ kind: 'halted' });
  expect(run.get('A').lane).toMatchObject({ state: 'running', stage: 'QA', walk: { cursor: 'qa' } });
  run.halted = false;
  run.bodies.A = async (_i, lane) => { expect(lane.walk).toEqual({ cursor: 'qa' }); return { kind: 'passed', output: 'A' }; };
  expect(await runLanes(run)).toEqual({ kind: 'done' });
});

describe('review fixes: merge transaction, restart reconciliation, skips, resumes', () => {
  test('an exception rollback stays inside the merge lane: a queued sibling merges only onto the rolled-back tree (#1)', async () => {
    const run = new FakeRun([item('A', 0), item('B', 1)]);
    const holdRollback = deferred();
    run.rollbackHold = holdRollback.promise;
    run.gateResult.A = [new Error('gate runner crashed')];
    const done = runLanes(run);
    // A's rollback is pending; B passed its body and waits for the merge lane.
    for (let i = 0; i < 20 && !run.rollbacks.length; i++) await new Promise(r => setTimeout(r, 5));
    await new Promise(r => setTimeout(r, 20));
    expect(run.mergedOnto.B).toBeUndefined();
    holdRollback.resolve();
    expect((await done).kind).toBe('stalled');
    expect(run.mergedOnto.B).toBe('c0');
    expect(run.get('B').status).toBe('done');
    expect(run.get('A').lane).toMatchObject({ state: 'blocked', block: { kind: 'failed', reason: 'gate runner crashed' } });
    expect(run.get('A').lane?.preMerge).toBeUndefined();
  });

  test('a failed rollback halts further merges and keeps the merge intent for the restart (#1)', async () => {
    const run = new FakeRun([item('A', 0), item('B', 1)]);
    run.gateResult.A = [new Error('gate runner crashed')];
    run.rollbackFails = true;
    const result = await runLanes(run);
    expect(result.kind).toBe('stalled');
    expect(run.mergedOnto.B).toBeUndefined();
    expect(run.get('B').status).toBe('pending');
    expect(run.get('B').lane).toMatchObject({ state: 'blocked', passedOutput: 'B ok', block: { reason: expect.stringMatching(/^merges halted/) } });
    expect(run.get('A').lane).toMatchObject({ state: 'blocked', preMerge: 'c0', mergeHead: 'm1-A' });
    // The restart reconciles the run branch to the last green commit, then B merges without running again.
    run.rollbackFails = false;
    for (const id of ['A', 'B']) run.get(id).lane!.resumeRequested = true;
    run.gateResult.A = [];
    run.bodyCalls = {};
    expect(await runLanes(run)).toEqual({ kind: 'done' });
    expect(run.rollbacks.at(-1)).toEqual(['m1-A', 'c0']);
    expect(run.bodyCalls.B).toBeUndefined();
    expect(run.items.map(i => i.status)).toEqual(['done', 'done']);
  });

  const wt = (id: string): LaneWorktree => ({ id: `lane-${id}`, path: `/wt/${id}`, branch: `octipus/lane-${id}`, baseSha: 'c0', repoRoot: '/repo' });

  test('restart after git merge but before mergeHead was saved: an unrecorded HEAD halts the run, nothing is reset (#2, B)', async () => {
    const run = new FakeRun([item('A', 0, { status: 'running', lane: { state: 'merging', mergeState: 'merging', passedOutput: 'A done', preMerge: 'c0', runBranch: 'main', worktree: wt('A') } })]);
    run.head = 'm9-A'; // the merge landed; the crash came before it was recorded
    await expect(runLanes(run)).rejects.toThrow('"A" has a merge that was never confirmed green, but the run branch main is at m9-A, not at its recorded merge (not recorded); '
      + 'last green commit c0. Nothing was reset, and resuming alone will not clear this: preserve any work on the checkout, '
      + 'then restore main to the last green commit c0 before resuming.');
    expect(run.rollbacks).toEqual([]);
    expect(run.head).toBe('m9-A');
  });

  test('restart after the intent was saved but before git merge ran: nothing to roll back (#2)', async () => {
    const run = new FakeRun([item('A', 0, { status: 'running', lane: { state: 'merging', mergeState: 'merging', passedOutput: 'A done', preMerge: 'c0', worktree: wt('A') } })]);
    expect(await runLanes(run)).toEqual({ kind: 'done' });
    expect(run.rollbacks).toEqual([]);
    expect(run.mergedOnto.A).toBe('c0');
  });

  test('a skipped item whose merge was waiting for its gate at the restart is rolled back too (#2)', async () => {
    const run = new FakeRun([item('A', 0, { status: 'skipped', lane: { state: 'gating', mergeState: 'gating', passedOutput: 'A done', preMerge: 'c0', mergeHead: 'm9-A', runBranch: 'main', worktree: wt('A') } }), item('B', 1)]);
    run.head = 'm9-A';
    expect(await runLanes(run)).toEqual({ kind: 'done' });
    expect(run.rollbacks[0]).toEqual(['m9-A', 'c0']);
    expect(run.mergedOnto.B).toBe('c0');
    expect(run.get('A').status).toBe('skipped');
  });

  test('skipping a blocked lane releases its footprint and its worktree (#5)', async () => {
    const run = new FakeRun([item('A', 0, { touches: ['src/shared.ts'] }), item('B', 1, { touches: ['src/shared.ts'] })]);
    run.bodies.A = async () => ({ kind: 'blocked', reason: 'decision' });
    expect(await runLanes(run)).toEqual({ kind: 'stalled', reasons: { A: 'decision', B: 'touches overlap with A' } });
    run.get('A').status = 'skipped';
    expect(await runLanes(run)).toEqual({ kind: 'done' });
    expect(run.get('B').status).toBe('done');
    expect(run.removed).toContainEqual(['lane-A', false]);
    expect(run.get('A').lane).toMatchObject({ state: 'done', worktree: undefined });
  });

  test('resumed blocked lanes go through admission: lane limit and budget (#8)', async () => {
    const blocked = (id: string, n: number) => item(id, n, { lane: { state: 'blocked', resumeRequested: true, worktree: wt(id), block: { kind: 'paused', reason: 'x', at: '' } } });
    const run = new FakeRun([blocked('A', 0), blocked('B', 1), blocked('C', 2)]);
    run.limitsNow = limits({ maxParallelItems: 1 });
    expect(await runLanes(run)).toEqual({ kind: 'done' });
    expect(run.maxRunning).toBe(1);

    // Near exhaustion: the pool fits one more item, so only one resumed lane may start.
    const plan = scheduleLanes([blocked('A', 0), blocked('B', 1)], limits({ budget: { pool: 1000, spent: 850, perItem: 100, spentByItem: {} } }));
    expect(plan.start).toEqual(['A']);
    expect(plan.waiting.get('B')).toMatch(/^token pool/);
  });
});

describe('re-review fixes: confirmed merges survive a restart, rollback only from the recorded merge', () => {
  const wt = (id: string): LaneWorktree => ({ id: `lane-${id}`, path: `/wt/${id}`, branch: `octipus/lane-${id}`, baseSha: 'c0', repoRoot: '/repo' });
  const gating = (head: string): LaneState => ({ state: 'gating', mergeState: 'gating', passedOutput: 'A done', preMerge: 'c0', mergeHead: head, runBranch: 'main', worktree: wt('A') });

  test('A green but not yet finished, B merged and done, then a restart: B\'s merge survives and A finishes (A)', async () => {
    const run = new FakeRun([item('A', 0), item('B', 1)]);
    const finishA = deferred();
    run.finishHold.A = finishA.promise;
    const bGo = deferred();
    run.bodies.B = async () => { await bGo.promise; return { kind: 'passed', output: 'B' }; };
    const first = runLanes(run);
    for (let i = 0; i < 100 && run.get('A').lane?.mergeState !== 'merged'; i++) await new Promise(r => setTimeout(r, 5));
    bGo.resolve();
    for (let i = 0; i < 100 && run.get('B').status !== 'done'; i++) await new Promise(r => setTimeout(r, 5));
    expect(run.get('B').status).toBe('done');
    // Crash here: A is still `gating` (finishItem never returned), B is done with its merge on top of A's.
    const restarted = new FakeRun(run.items.map(i => ({ ...i, lane: i.lane ? { ...i.lane } : null })));
    restarted.head = run.head;
    expect(restarted.head).toBe('m2-B');
    expect(await runLanes(restarted)).toEqual({ kind: 'done' });
    expect(restarted.rollbacks).toEqual([]);
    expect(restarted.head).toBe('m2-B');
    expect(restarted.bodyCalls.A).toBeUndefined();
    expect(restarted.items.map(i => i.status)).toEqual(['done', 'done']);
    finishA.resolve();
    await first;
  });

  test('restart with the checkout advanced past the recorded merge: no reset, the run halts with the reason (B)', async () => {
    const run = new FakeRun([item('A', 0, { status: 'running', lane: gating('m9-A') })]);
    run.head = 'u1-user';
    await expect(runLanes(run)).rejects.toThrow('the run branch main is at u1-user, not at its recorded merge m9-A; last green commit c0. Nothing was reset, '
      + 'and resuming alone will not clear this: preserve any work on the checkout, then restore main to the last green commit c0 '
      + '(or to the recorded merge m9-A) before resuming.');
    expect(run.rollbacks).toEqual([]);
    expect(run.head).toBe('u1-user');
  });

  test('a merge port that moved HEAD and then threw: no reset from an unrecorded HEAD, merges halt (B)', async () => {
    const run = new FakeRun([item('A', 0), item('B', 1, { dependsOn: ['A'] })]);
    run.merge = async () => { run.head = 'x1-unrecorded'; throw new Error('lost HEAD after the merge'); };
    expect((await runLanes(run)).kind).toBe('stalled');
    expect(run.rollbacks).toEqual([]);
    expect(run.head).toBe('x1-unrecorded');
    expect(run.events('lane_merges_halted')[0]?.payload.reason).toMatch(/without a recorded merge/);
    expect(run.get('A').lane).toMatchObject({ state: 'blocked', preMerge: 'c0' });
  });

  test('a failed confirmation save rolls back and leaves nothing marked merged: resume merges again (1)', async () => {
    const run = new FakeRun([item('A', 0)]);
    const saveLane = run.saveLane.bind(run);
    let failed = false;
    run.saveLane = async (id, lane, status) => {
      if (!failed && lane?.mergeState === 'merged') { failed = true; throw new Error('db down'); }
      return saveLane(id, lane, status);
    };
    expect((await runLanes(run)).kind).toBe('stalled');
    expect(run.rollbacks).toEqual([['m1-A', 'c0']]);
    expect(run.head).toBe('c0');
    expect(run.get('A')).toMatchObject({ status: 'pending', lane: { state: 'blocked', mergeState: 'none' } });
    run.get('A').lane!.resumeRequested = true;
    expect(await runLanes(run)).toEqual({ kind: 'done' });
    expect(run.head).toBe('m2-A');
    expect(run.mergedOnto.A).toBe('c0');
    expect(run.get('A').status).toBe('done');
  });

  test('restart with the checkout switched to another branch at the same commit: no reset, the run halts (B)', async () => {
    const run = new FakeRun([item('A', 0, { status: 'running', lane: gating('m9-A') })]);
    run.head = 'm9-A';
    run.branch = 'user-topic';
    await expect(runLanes(run)).rejects.toThrow(/checkout is on user-topic, not main/);
    expect(run.head).toBe('m9-A');
  });
});

describe('lane teardown: nothing a lane started outlives it', () => {
  class TornRun extends FakeRun {
    torn: string[] = [];
    async teardown(i: LaneItem, w: LaneWorktree | undefined) {
      // What the lane's worktree looked like when its leftovers were stopped.
      this.torn.push(`${i.id}:${w?.id ?? '-'}:${this.removed.length}`);
    }
  }

  test('a merged lane is torn down before its worktree goes', async () => {
    const run = new TornRun([item('A', 0)]);
    expect(await runLanes(run)).toEqual({ kind: 'done' });
    expect(run.torn[0]).toBe('A:lane-A:0');
    expect(run.removed).toEqual([['lane-A', true]]);
  });

  test('a skipped lane is torn down', async () => {
    const run = new TornRun([item('A', 0)]);
    run.bodies.A = async () => { run.get('A').status = 'skipped'; return { kind: 'passed', output: 'A' }; };
    await runLanes(run);
    expect(run.torn[0]).toBe('A:lane-A:0');
  });

  test('a failed lane is torn down and keeps its worktree', async () => {
    const run = new TornRun([item('A', 0)]);
    run.bodies.A = async () => { throw new Error('provider refused'); };
    expect((await runLanes(run)).kind).toBe('stalled');
    expect(run.torn).toEqual(['A:lane-A:0']);
    expect(run.removed).toEqual([]);
  });

  test('a requeued lane is torn down before it runs again', async () => {
    const run = new TornRun([item('A', 0)]);
    run.mergeResult.A = [{ ok: false, conflict: true, detail: 'merge conflict in src/A.ts' }];
    expect(await runLanes(run)).toEqual({ kind: 'done' });
    expect(run.bodyCalls.A).toHaveLength(2);
    expect(run.torn.length).toBeGreaterThanOrEqual(2);
    expect(run.torn[0]).toBe('A:lane-A:0');
  });

  test('a throwing teardown never fails the lane', async () => {
    const run = new TornRun([item('A', 0)]);
    let attempts = 0;
    run.teardown = async () => { attempts++; throw new Error('docker exploded'); };
    expect(await runLanes(run)).toEqual({ kind: 'done' });
    expect(attempts).toBeGreaterThan(0);
    expect(run.get('A').status).toBe('done');
  });
});
