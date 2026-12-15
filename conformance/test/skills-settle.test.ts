import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { stripTypeScriptTypes } from 'node:module';
import { performance } from 'node:perf_hooks';
import { describe, it } from 'node:test';
import { createContext, runInContext } from 'node:vm';
import type { DbState } from '../src/db.ts';

const source = readFileSync(new URL('../src/run.ts', import.meta.url), 'utf8');
// Exercise the real recorder code without importing its backend/bootstrap dependencies.
// Fail loudly if its boundaries change; never substitute a test copy of the algorithm.
const settleSource = source.match(/async function settle\([\s\S]*?\n}\n/)?.[0];
const selectionSource = source.match(/const debounced = [^\n]+;\n\s*const dbSnap = await settle\([^\n]+;/)?.[0];
assert.ok(settleSource, 'recorder settle function not found');
assert.ok(selectionSource, 'recorder settle call not found');
const settleJs = stripTypeScriptTypes(settleSource);

function state(sha: string): DbState {
  return { tables: { skills: { count: 1, sha } }, ids: new Map() };
}

function harness(options: { paths?: string[]; calls?: number; writeAt?: number; providerAt?: number; churn?: boolean; failure?: Error } = {}) {
  let now = 0;
  let reads = 0;
  const warnings: string[] = [];
  const before = state('before');
  const after = state('after');
  const previous = state('previous');
  const db = {};
  const ctx = {};
  const provider = { log: Array.from({ length: options.calls ?? 0 }, () => ({})) };
  const context = createContext({
    db, ctx, provider, previous,
    rec: { http: (options.paths ?? []).map((path) => ({ path })) },
    Date: { now: () => now },
    process: { stderr: { write: (s: string) => warnings.push(s) } },
    sleep: async (ms: number) => {
      now += ms;
      if (options.providerAt !== undefined && now >= options.providerAt && provider.log.length === 0) provider.log.push({});
    },
    snapshot: (actualDb: unknown, actualCtx: unknown, actualPrevious: unknown) => {
      assert.equal(actualDb, db);
      assert.equal(actualCtx, ctx);
      assert.equal(actualPrevious, previous, 'every poll keeps the scenario predecessor');
      reads++;
      if (options.failure) throw options.failure;
      if (options.churn) return state(String(reads));
      return options.writeAt !== undefined && now >= options.writeAt ? after : before;
    },
  });
  runInContext(settleJs, context);
  return {
    before, after, warnings,
    elapsed: () => now,
    reads: () => reads,
    run: () => runInContext(`(async () => { ${selectionSource} return dbSnap; })()`, context) as Promise<DbState>,
  };
}

describe('skills debounce snapshot regression', () => {
  it('captures the delayed usage write in its originating scenario without a model call', async () => {
    const h = harness({ paths: ['/api/skills/software-architecture'], writeAt: 5000 });
    assert.equal(await h.run(), h.after);
    assert.equal(h.elapsed(), 11250, 'first poll sees the tick at 5250, then waits 6000 quiet ms');
    assert.deepEqual(h.warnings, []);
  });

  it('reproduces the old early snapshot when no skills request selects the long window', async () => {
    const h = harness({ paths: ['/api/recurring-tasks'], writeAt: 5000 });
    assert.equal(await h.run(), h.before);
    assert.equal(h.elapsed(), 1500);
  });

  it('uses the long window for skills list, query strings, and mixed request batches', async () => {
    for (const paths of [['/api/skills'], ['/api/skills?limit=1'], ['/api/notes', '/api/skills/id?raw=1']]) {
      const h = harness({ paths });
      assert.equal(await h.run(), h.before);
      assert.equal(h.elapsed(), 6000, paths.join(', '));
    }
  });

  it('keeps empty and unrelated request batches on the short window', async () => {
    for (const paths of [[], ['/api/recurring-tasks'], ['/api/recurring-tasks/x/run'], ['/api/notesx'], ['/api/health?next=/api/skillsx'], ['/api/my-tasks-view']]) {
      const h = harness({ paths });
      await h.run();
      assert.equal(h.elapsed(), 1500, paths.join(', '));
    }
  });

  it('captures a deferred note re-index (5 s debounce) in the note or task scenario that caused it', async () => {
    for (const paths of [['/api/notes'], ['/api/notes/n1'], ['/api/notes?q=a'], ['/api/tasks'], ['/api/tasks/t1/notes'], ['/api/spaces/s1/tasks']]) {
      const h = harness({ paths, writeAt: 5000 });
      assert.equal(await h.run(), h.after, paths.join(', '));
      assert.equal(h.elapsed(), 11250, paths.join(', '));
    }
  });

  it('retains the long model-activity window even with no HTTP requests', async () => {
    const h = harness({ calls: 1, writeAt: 5000 });
    assert.equal(await h.run(), h.after);
    assert.equal(h.elapsed(), 11250);
  });

  it('resets the quiet window for provider activity and a write at the quiet boundary', async () => {
    const h = harness({ paths: ['/api/skills/id'], providerAt: 3000, writeAt: 9000 });
    assert.equal(await h.run(), h.after);
    assert.equal(h.elapsed(), 15000);
  });

  it('bounds continuous churn at 90 seconds and reports the last snapshot', async () => {
    const h = harness({ paths: ['/api/skills/id'], churn: true });
    const result = await h.run();
    assert.equal(h.elapsed(), 90000);
    assert.equal(h.reads(), 121);
    assert.equal(result.tables.skills.sha, '121');
    assert.deepEqual(h.warnings, ['[runner] DB did not settle within 90s; recording the last snapshot\n']);
  });

  it('propagates snapshot errors instead of recording a successful result', async () => {
    const failure = new Error('snapshot unavailable');
    const h = harness({ paths: ['/api/skills/id'], failure });
    await assert.rejects(h.run(), (error) => error === failure);
    assert.equal(h.elapsed(), 0);
    assert.deepEqual(h.warnings, []);
  });

  it('keeps scenario clocks and state isolated', async () => {
    const skills = harness({ paths: ['/api/skills/id'], writeAt: 5000 });
    const unrelated = harness();
    assert.equal(await skills.run(), skills.after);
    assert.equal(await unrelated.run(), unrelated.before);
    assert.equal(unrelated.elapsed(), 1500);
  });

  it('benchmarks 100 delayed-write recordings without wall-clock pass thresholds', async (t) => {
    const started = performance.now();
    for (let i = 0; i < 100; i++) {
      const h = harness({ paths: ['/api/skills/id'], writeAt: 5000 });
      assert.equal(await h.run(), h.after);
    }
    t.diagnostic(`100 isolated delayed-write recordings: ${(performance.now() - started).toFixed(2)} ms (observational)`);
  });
});

describe('QA: notes/tasks debounce boundaries', () => {
  it('captures writes immediately before, at and after the five-second debounce', async () => {
    for (const path of ['/api/notes', '/api/tasks/t1/notes']) {
      for (const writeAt of [0, 1, 4999, 5000, 5001, 5999, 6000]) {
        const h = harness({ paths: [path], writeAt });
        assert.equal(await h.run(), h.after, `${path} at ${writeAt}`);
        assert.equal(h.elapsed(), writeAt === 0 ? 6000 : Math.ceil(writeAt / 750) * 750 + 6000);
        assert.deepEqual(h.warnings, []);
      }
    }
  });

  it('keeps task queries and nested note routes debounced while rejecting lookalike names', async () => {
    for (const path of ['/api/tasks?done=false', '/api/spaces/s1/notes?n=1']) {
      const h = harness({ paths: [path], writeAt: 5000 });
      assert.equal(await h.run(), h.after);
    }
    for (const path of ['/api/tasks-old', '/api/notes_backup', '/api/spaces/s1/tasksx']) {
      const h = harness({ paths: [path], writeAt: 5000 });
      assert.equal(await h.run(), h.before);
      assert.equal(h.elapsed(), 1500);
    }
  });

  it('bounds notes/tasks churn and propagates database failures without hiding them', async () => {
    for (const path of ['/api/notes', '/api/tasks']) {
      const churn = harness({ paths: [path], churn: true });
      assert.equal((await churn.run()).tables.skills.sha, '121');
      assert.equal(churn.elapsed(), 90000);
      assert.equal(churn.warnings.length, 1);
      const failure = new Error('notes/tasks snapshot unavailable');
      const broken = harness({ paths: [path], failure });
      await assert.rejects(broken.run(), (error) => error === failure);
      assert.equal(broken.elapsed(), 0);
    }
  });
});
