import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { rankTasks } from '../../src/core/tasks/rank.ts';
import { maskClocks, normalize, normalizeTables } from '../src/normalize.ts';
import { dueIn, midnightWait } from '../src/tasks-scenario.ts';

const DAY = 86_400_000;
// Simulated run clocks: either side of a UTC midnight, the day after, and a month/year end.
const CLOCKS = ['2026-11-25T00:00:00.000Z', '2026-11-25T23:59:59.999Z', '2026-11-26T00:00:00.000Z', '2026-12-31T23:59:59.999Z', '2027-02-28T12:00:00.000Z'].map(Date.parse);

const rank = (dueAt: string, now: number) =>
  rankTasks([{ id: 't', title: 't', status: 'open', priority: 2, dueAt, createdAt: '2026-11-01T08:00:00Z' }], new Date(now), { timezone: 'UTC' })[0];

describe('task countdown fixtures across UTC dates', () => {
  it('dueIn keeps the countdown and bucket on every simulated date', () => {
    for (const now of CLOCKS) {
      for (const [days, reason] of [[6, 'due in 6 days'], [7, 'due in 7 days']] as const) {
        const r = rank(dueIn(days, 10, now), now);
        assert.deepEqual([r.bucket, r.reason], ['upcoming', reason], new Date(now).toISOString());
      }
    }
  });

  it('a changed due date still changes the recorded countdown', () => {
    const now = CLOCKS[0];
    const six = normalize({ dueAt: dueIn(6, 10, now), reason: rank(dueIn(6, 10, now), now).reason }, { replace: [] });
    const five = normalize({ dueAt: dueIn(5, 10, now), reason: rank(dueIn(5, 10, now), now).reason }, { replace: [] });
    assert.notDeepEqual(six, five);
    assert.equal(rank(dueIn(6, 10, now), now + DAY).reason, 'due in 5 days', 'the backend clock moving a day is visible');
  });

  it('midnightWait moves a run off the midnight boundary only when close to it', () => {
    for (const iso of ['2026-11-25T23:55:00.001Z', '2026-11-25T23:59:59.999Z']) {
      const now = Date.parse(iso);
      const wait = midnightWait(now);
      assert.ok(wait > 0);
      assert.equal(new Date(now + wait).toISOString().slice(0, 10), '2026-11-26');
      assert.equal(midnightWait(now + wait), 0);
    }
    for (const iso of ['2026-11-26T00:00:00.000Z', '2026-11-25T12:00:00.000Z', '2026-11-25T23:54:59.999Z']) assert.equal(midnightWait(Date.parse(iso)), 0);
  });
});

describe('trajectory-date rule', () => {
  const path = (d: string) => `<work>/workspace/trajectories/${d}.jsonl`;
  const ctx = () => ({ ids: new Map<string, string>(), replace: [] as Array<[string, string]> });

  it('masks the recording day in a trajectory file path', () => {
    assert.equal(normalize(path('2026-11-25'), ctx()), '<work>/workspace/trajectories/<date>.jsonl');
    assert.equal(normalize(path('2026-11-26'), ctx()), normalize(path('2026-11-25'), ctx()));
  });

  it('keeps other dates and other trajectory files', () => {
    for (const s of ['daily/2026-11-25', '<work>/workspace/trajectories/other.jsonl', '<work>/notes/2026-11-25.jsonl', '/trajectories/2026-11-25.json']) {
      assert.equal(normalize(s, ctx()), s);
    }
  });

  it('DB id labels do not depend on the recording day', () => {
    const runA = '11111111-1111-4111-8111-111111111111';
    const runB = '22222222-2222-4222-8222-222222222222';
    const tables = (d: string) => ({
      trajectory_runs: [
        { id: runA, jsonl_path: path(d), jsonl_line: 1 },
        { id: runB, jsonl_path: path(d), jsonl_line: 2 },
      ],
      agent_events: [{ run_id: runB, kind: 'b' }, { run_id: runA, kind: 'a' }],
    });
    const a = normalizeTables(tables('2026-11-25'), ctx());
    const b = normalizeTables(tables('2026-11-26'), ctx());
    assert.deepEqual(b.tables, a.tables);
    assert.deepEqual([...b.ids], [...a.ids]);
  });
});

describe('clock text length', () => {
  const clock = (d: string) => `CURRENT DATE/TIME: ${d}. Treat any time-relative phrasing as relative to it. Task: audit the folder and report the three largest files back.`;
  const wed = clock('Wednesday, November 25, 2026 23:22 (UTC)');
  const thu = clock('Thursday, November 26, 2026 0:22 (UTC)');

  it('provider log cut: masking before the cut makes it date-independent', () => {
    assert.notEqual(normalize(wed.slice(0, 60), { replace: [] }), normalize(thu.slice(0, 60), { replace: [] }), 'raw cut moves with the weekday');
    assert.equal(maskClocks(wed).slice(0, 60), maskClocks(thu).slice(0, 60));
    assert.notEqual(maskClocks(wed).slice(0, 120), maskClocks(wed.replace('relative to it', 'relative to UTC')).slice(0, 120), 'the rest of the text still diffs');
    assert.equal(maskClocks('no clock here'), 'no clock here');
  });

  const composition = (brief: number, other: number) => ({
    sections: [{ label: 'Persona', tier: 'static', chars: other, tokens: other / 4 }, { label: 'Brief', tier: 'volatile', chars: brief, tokens: Math.ceil(brief / 4) }],
    totals: { prefixTokens: other / 4, tokens: other / 4 + Math.ceil(brief / 4), turnTokens: Math.ceil(brief / 4) },
  });

  it('a Brief section length and its turn totals are masked', () => {
    assert.deepEqual(normalize(composition(2335, 400), { replace: [] }), normalize(composition(2336, 400), { replace: [] }));
  });

  it('every other section and prefixTokens still diff; no Brief = nothing masked', () => {
    assert.notDeepEqual(normalize(composition(2335, 400), { replace: [] }), normalize(composition(2335, 404), { replace: [] }));
    const noBrief = { sections: [{ label: 'Your new message', chars: 10, tokens: 3 }], totals: { tokens: 3, turnTokens: 3 } };
    assert.deepEqual(normalize(noBrief, { replace: [] }), noBrief);
  });
});
