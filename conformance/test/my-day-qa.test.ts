import assert from 'node:assert/strict';
import { performance } from 'node:perf_hooks';
import { describe, it } from 'node:test';
import { diff } from '../src/compare.ts';
import { normalize, relativeDay } from '../src/normalize.ts';

const DAY = 86_400_000;
const clocks = [
  '2026-12-02T00:00:00.000Z',
  '2026-12-03T23:59:59.999Z',
  '2026-12-31T23:59:59.999Z',
  '2027-01-01T00:00:00.000Z',
  '2028-02-29T23:59:59.999Z',
  '2028-03-01T00:00:00.000Z',
  '1969-12-31T23:59:59.999Z',
].map(Date.parse);

const dateAt = (now: number, offset: number) => new Date(Math.floor(now / DAY) * DAY + offset * DAY).toISOString().slice(0, 10);
const recording = (now: number, offset = 0) => ({
  http: [{ method: 'GET', path: '/api/tasks/my-day', response: {
    tasks: [{ title: 'today', myDayOn: dateAt(now, offset) }],
    suggestions: [{ title: 'yesterday', myDayOn: dateAt(now, -1) }],
  } }],
});

describe('QA: My Day normalization and recording comparison', () => {
  it('normalizes complete responses across UTC, year, leap-day and epoch boundaries', (t) => {
    let now = clocks[0];
    t.mock.method(Date, 'now', () => now);
    const baseline = normalize(recording(now), { replace: [] });
    for (now of clocks) {
      const input = recording(now);
      const saved = structuredClone(input);
      assert.deepEqual(diff(baseline, normalize(input, { replace: [] })), []);
      assert.deepEqual(input, saved);
      for (const offset of [-366, -1, 0, 1, 366]) {
        assert.equal(relativeDay(dateAt(now, offset), now), `<day${offset < 0 ? '' : '+'}${offset}>`);
      }
    }
  });

  it('reports the precise response path for an incorrect day offset on a later clock', (t) => {
    let now = clocks[0];
    t.mock.method(Date, 'now', () => now);
    const baseline = normalize(recording(now), { replace: [] });
    now = clocks[1];
    for (const offset of [-1, 1]) {
      assert.deepEqual(diff(baseline, normalize(recording(now, offset), { replace: [] })), [{
        path: '$.http[0].response.tasks[0].myDayOn', expected: '<day+0>', actual: `<day${offset < 0 ? '' : '+'}${offset}>`,
      }]);
    }
  });

  it('preserves calendar-invalid and malformed inputs rather than hiding them', (t) => {
    t.mock.method(Date, 'now', () => clocks[0]);
    for (const value of ['2026-02-29', '2028-02-30', '2026-04-31', '2026-13-01', '2026-00-01', '2026-12-00', '2026-12-32', 'not-a-date', '2026-1-01', '']) {
      assert.equal(relativeDay(value, clocks[0]), value, value);
      assert.deepEqual(normalize({ myDayOn: value }, { replace: [] }), { myDayOn: value }, value);
    }
    for (const value of [null, 0, false]) {
      assert.deepEqual(normalize({ myDayOn: value }, { replace: [] }), { myDayOn: value });
    }
    assert.equal(relativeDay('2028-02-29', Date.parse('2028-03-01T00:00:00Z')), '<day-1>');
    assert.equal(relativeDay('2026-12-03T00:00:00Z', clocks[0]), '2026-12-03T00:00:00Z');
    assert.deepEqual(normalize({ myDayOn: '2026-12-03T00:00:00Z' }, { replace: [] }), { myDayOn: '<ts>' });
  });

  it('keeps date strings outside calendar-day keys and snake_case timestamp handling distinct', (t) => {
    t.mock.method(Date, 'now', () => clocks[0]);
    assert.deepEqual(normalize({ title: '2026-12-02', myDayOn: '2026-12-02', my_day_on: '2026-12-02' }, { replace: [] }), {
      title: '2026-12-02', myDayOn: '<day+0>', my_day_on: '<time>',
    });
    assert.deepEqual(normalize({ myDayOn: '<day-1>' }, { replace: [] }), { myDayOn: '<day-1>' });
  });

  it('benchmarks 10000 isolated response normalizations with exact comparisons', (t) => {
    t.mock.method(Date, 'now', () => clocks[0]);
    const baseline = normalize(recording(clocks[0]), { replace: [] });
    const started = performance.now();
    for (let i = 0; i < 10_000; i++) {
      assert.deepEqual(diff(baseline, normalize(recording(clocks[0]), { replace: [] })), []);
    }
    t.diagnostic(`10000 My Day response normalizations and comparisons: ${(performance.now() - started).toFixed(2)} ms (observational)`);
  });
});
