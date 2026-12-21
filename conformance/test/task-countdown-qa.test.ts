import assert from 'node:assert/strict';
import { performance } from 'node:perf_hooks';
import { describe, it } from 'node:test';
import { rankTasks } from '../node-reference/src/core/tasks/rank.ts';
import { normalize } from '../src/normalize.ts';
import { dueIn, midnightWait } from '../src/tasks-scenario.ts';

const rank = (dueAt: string, now: number) => rankTasks(
  [{ id: 'fixture', title: 'fixture', status: 'open', priority: 2, dueAt, createdAt: '2026-11-01T08:00:00Z' }],
  new Date(now), { timezone: 'UTC' },
)[0];

describe('QA: task countdown date boundaries', () => {
  it('pins the exact five-minute guard boundary and one millisecond inside it', () => {
    const boundary = Date.parse('2026-12-31T23:55:00.000Z');
    assert.equal(midnightWait(boundary - 1), 0);
    assert.equal(midnightWait(boundary), 0);
    assert.equal(midnightWait(boundary + 1), 300_999);
    assert.equal(new Date(boundary + 1 + midnightWait(boundary + 1)).toISOString(), '2027-01-01T00:00:01.000Z');
    assert.equal(midnightWait(Date.parse('2027-01-01T00:00:00.000Z')), 0);
  });

  it('keeps task ranking stable across leap-day and year rollover with isolated clocks', () => {
    for (const [before, after] of [
      ['2028-02-28T23:59:59.999Z', '2028-02-29T00:00:00.000Z'],
      ['2028-02-29T23:59:59.999Z', '2028-03-01T00:00:00.000Z'],
      ['2026-12-31T23:59:59.999Z', '2027-01-01T00:00:00.000Z'],
    ]) {
      for (const iso of [before, after]) {
        const now = Date.parse(iso);
        const dueAt = dueIn(6, 10, now);
        assert.equal(new Date(dueAt).getUTCHours(), 10);
        assert.deepEqual([rank(dueAt, now).bucket, rank(dueAt, now).reason], ['upcoming', 'due in 6 days']);
        assert.equal(dueIn(6, 10, now), dueAt, 'other clock iterations must not change this fixture');
      }
    }
  });

  it('preserves midnight, last-hour and past-day fixture offsets', () => {
    const now = Date.parse('2028-02-29T23:59:59.999Z');
    assert.equal(dueIn(0, 0, now), '2028-02-29T00:00:00.000Z');
    assert.equal(dueIn(0, 23, now), '2028-02-29T23:00:00.000Z');
    assert.equal(dueIn(-1, 10, now), '2028-02-28T10:00:00.000Z');
    assert.equal(dueIn(1, 10, now), '2028-03-01T10:00:00.000Z');
  });

  it('rejects invalid fixture timestamps rather than creating a plausible due date', () => {
    for (const now of [Number.NaN, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY]) {
      assert.throws(() => dueIn(6, 10, now), RangeError);
    }
    assert.throws(() => dueIn(Number.NaN, 10, 0), RangeError);
    assert.throws(() => dueIn(6, Number.NaN, 0), RangeError);
  });

  it('keeps a countdown-only regression visible when volatile dueAt is normalized', () => {
    const now = Date.parse('2028-02-29T12:00:00.000Z');
    const dueAt = dueIn(6, 10, now);
    const original = { dueAt, reason: rank(dueAt, now).reason };
    const changed = { dueAt, reason: rank(dueIn(5, 10, now), now).reason };
    assert.notDeepEqual(normalize(original, { replace: [] }), normalize(changed, { replace: [] }));
    assert.equal(original.reason, 'due in 6 days');
    assert.equal(changed.reason, 'due in 5 days');
  });

  it('benchmarks 1000 isolated fixture/ranking/normalization operations without a timing gate', (t) => {
    const started = performance.now();
    for (let i = 0; i < 1000; i++) {
      const now = Date.parse(i % 2 ? '2028-02-29T00:00:00Z' : '2026-12-31T23:59:59Z');
      const dueAt = dueIn(6, 10, now);
      const input = { dueAt, reason: rank(dueAt, now).reason };
      assert.equal((normalize(input, { replace: [] }) as { reason: string }).reason, 'due in 6 days');
      assert.equal(input.dueAt, dueAt);
    }
    t.diagnostic(`1000 isolated task countdown operations: ${(performance.now() - started).toFixed(2)} ms (observational)`);
  });
});
