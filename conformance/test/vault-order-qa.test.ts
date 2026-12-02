import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { performance } from 'node:perf_hooks';
import { describe, it } from 'node:test';
import { compareDirs, diff } from '../src/compare.ts';
import { sortUnorderedArrays } from '../src/normalize.ts';

const rows = Array.from({ length: 6 }, (_, i) => ({
  id: `<uuid:${i + 1}>`, name: `conf_vault_${i}`,
  createdAt: '<time>', accessCount: i, scopes: ['read', 'write'],
}));
const record = (credentials: unknown, path = '/api/vault', method = 'GET', concurrent = false) =>
  ({ http: sortUnorderedArrays([{ method, path, status: 200, response: { credentials } }], concurrent) });

function* permutations<T>(values: T[]): Generator<T[]> {
  if (!values.length) { yield []; return; }
  for (let i = 0; i < values.length; i++) {
    for (const tail of permutations(values.filter((_, j) => j !== i))) yield [values[i], ...tail];
  }
}

describe('QA: vault list heap-order parity', () => {
  it('accepts all 720 six-row heap orders with tied timestamps in both scenario modes', () => {
    for (const concurrent of [false, true]) {
      const expected = record(rows, '/api/vault', 'GET', concurrent);
      let count = 0;
      for (const order of permutations(rows)) {
        assert.deepEqual(diff(expected, record(order, '/api/vault', 'GET', concurrent)), []);
        count++;
      }
      assert.equal(count, 720);
    }
  });

  it('preserves duplicate multiplicity and detects missing, extra and changed rows', () => {
    const expected = record([rows[0], rows[0], rows[1]]);
    assert.deepEqual(diff(expected, record([rows[1], rows[0], rows[0]])), []);
    for (const actual of [
      [rows[0], rows[1]], [rows[0], rows[1], rows[1]],
      [rows[0], rows[0], rows[1], rows[2]],
      [rows[0], rows[0], { ...rows[1], accessCount: 99 }],
      [rows[0], rows[0], { ...rows[1], scopes: ['write', 'read'] }],
    ]) assert.ok(diff(expected, record(actual)).length > 0);
  });

  it('handles empty, singleton and malformed response values without inventing rows', () => {
    for (const value of [[], [rows[0]], null, undefined, {}, 'invalid', 0]) {
      assert.deepEqual(record(value).http[0].response.credentials, value);
    }
    assert.ok(diff(record([]), record(null)).length > 0);
    assert.ok(diff(record([]), record({})).length > 0);
  });

  it('matches query strings but leaves other methods, detail and lookalike paths ordered', () => {
    assert.deepEqual(record(rows, '/api/vault?workspaceId=x'), record([...rows].reverse(), '/api/vault?workspaceId=x'));
    for (const [path, method] of [
      ['/api/vault', 'POST'], ['/api/vault', 'PATCH'], ['/api/vaults', 'GET'],
      ['/api/vault/id', 'GET'], ['/api/vault/', 'GET'], ['/api/vault-extra', 'GET'],
    ]) assert.ok(diff(record(rows, path, method), record([...rows].reverse(), path, method)).length > 0);
  });

  it('does not mutate frozen inputs or leak ordering between independent calls', () => {
    const input = Object.freeze([...rows].reverse().map((row) => Object.freeze({ ...row, scopes: Object.freeze([...row.scopes]) })));
    const before = JSON.stringify(input);
    record(input);
    record([]);
    assert.equal(JSON.stringify(input), before);
    assert.deepEqual(record(input), record(rows));
  });

  it('compares recording files order-free while keeping semantic changes visible', () => {
    const root = mkdtempSync(join(tmpdir(), 'vault-order-qa-'));
    try {
      const base = join(root, 'base');
      const run = join(root, 'run');
      mkdirSync(base);
      mkdirSync(run);
      writeFileSync(join(base, '39-vault-native.json'), JSON.stringify(record(rows)));
      writeFileSync(join(run, '39-vault-native.json'), JSON.stringify(record([...rows].reverse())));
      const lines: string[] = [];
      assert.equal(compareDirs(base, run, (line) => lines.push(line)), 0);
      assert.deepEqual(lines, ['✓ 39-vault-native.json']);
      writeFileSync(join(run, '39-vault-native.json'), JSON.stringify(record(rows.slice(1))));
      assert.equal(compareDirs(base, run, () => {}), 1);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  it('benchmarks 1000 isolated six-row comparisons without a flaky time limit', (t) => {
    const start = performance.now();
    for (let i = 0; i < 1000; i++) {
      const offset = i % rows.length;
      assert.deepEqual(diff(record(rows), record([...rows.slice(offset), ...rows.slice(0, offset)])), []);
    }
    t.diagnostic(`1000 vault-list comparisons: ${(performance.now() - start).toFixed(2)} ms (observational)`);
  });
});
