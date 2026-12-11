import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { performance } from 'node:perf_hooks';
import { describe, it } from 'node:test';
import { compareDirs, diff } from '../src/compare.ts';
import { sortUnorderedArrays } from '../src/normalize.ts';

const rows = Array.from({ length: 5 }, (_, id) => ({
  id: `folder-${id}`, label: `Label ${id}`, path: `<work>/scan-${id}`,
  nested: { warnings: ['first', 'second'] },
}));
const record = (response: unknown, concurrent = false) => ({
  http: sortUnorderedArrays([{ method: 'GET', path: '/api/scan-folders?enabled=true', status: 200, response }], concurrent),
});
const permutations = <T>(values: T[]): T[][] => values.length === 0 ? [[]] :
  values.flatMap((value, i) => permutations(values.filter((_, j) => i !== j)).map((tail) => [value, ...tail]));

describe('QA: scan-folders normalization boundaries', () => {
  it('accepts all 120 five-row orders in both modes and remains idempotent', () => {
    const expected = record(rows);
    for (const concurrent of [false, true]) {
      for (const order of permutations(rows)) {
        const actual = record(order, concurrent);
        assert.deepEqual(diff(expected, actual), []);
        assert.deepEqual(sortUnorderedArrays(actual.http, concurrent), actual.http);
      }
    }
  });

  it('preserves empty, singleton and malformed response values', () => {
    for (const value of [[], [rows[0]], null, false, 0, 'bad', { rows }]) {
      assert.deepEqual(record(value).http[0].response, value);
      if (!Array.isArray(value)) assert.ok(diff(record(rows), record(value)).length > 0);
    }
  });

  it('does not mutate frozen inputs, sort nested lists or leak between calls', () => {
    const frozenRows = Object.freeze(rows.map((row) => Object.freeze({
      ...row, nested: Object.freeze({ warnings: Object.freeze([...row.nested.warnings]) }),
    })).reverse());
    const before = JSON.stringify(frozenRows);
    const expected = record(frozenRows);
    assert.equal(JSON.stringify(frozenRows), before);
    const changed = rows.map((row) => ({ ...row, nested: { warnings: [...row.nested.warnings].reverse() } }));
    assert.ok(diff(expected, record(changed)).length > 0);
    assert.deepEqual(record(frozenRows), expected);
    const pairs = [
      { method: 'GET', path: '/api/scan-folders', status: 200, response: frozenRows },
      { method: 'GET', path: '/api/documents', status: 200, response: frozenRows },
    ];
    const normalized = sortUnorderedArrays(pairs, false);
    assert.deepEqual(normalized[1], pairs[1]);
    assert.equal(normalized[1].response, frozenRows);
  });

  it('keeps status changes and duplicate multiplicity visible through recording files', () => {
    const root = mkdtempSync(join(tmpdir(), 'scan-folders-qa-'));
    try {
      const base = join(root, 'baseline');
      const run = join(root, 'run');
      mkdirSync(base);
      mkdirSync(run);
      const file = '46-documents-native.json';
      writeFileSync(join(base, file), JSON.stringify(record(rows)));
      writeFileSync(join(run, file), JSON.stringify(record([...rows].reverse())));
      assert.equal(compareDirs(base, run, () => {}), 0);
      const changedStatus = record(rows);
      changedStatus.http[0].status = 500;
      for (const actual of [record([...rows, rows[0]]), record(rows.slice(1)), changedStatus]) {
        writeFileSync(join(run, file), JSON.stringify(actual));
        assert.equal(compareDirs(base, run, () => {}), 1);
      }
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  it('benchmarks 1000 isolated comparisons without a timing-dependent pass threshold', (t) => {
    const start = performance.now();
    for (let i = 0; i < 1000; i++) {
      assert.deepEqual(diff(record(rows), record([...rows].reverse())), []);
    }
    t.diagnostic(`1000 scan-folders comparisons: ${(performance.now() - start).toFixed(2)} ms (observational)`);
  });
});
