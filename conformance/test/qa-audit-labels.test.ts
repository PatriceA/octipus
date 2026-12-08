import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { describe, it } from 'node:test';
import { compareDirs, diff } from '../src/compare.ts';
import { normalizeTables } from '../src/normalize.ts';

type Row = Record<string, unknown>;
type Tables = Record<string, Row[]>;
const uuid = (n: number) => `00000000-0000-4000-8000-${n.toString(16).padStart(12, '0')}`;
const norm = (tables: Tables, known = new Map<string, string>()) => normalizeTables(tables, { replace: [] }, known);
const permutations = <T>(xs: T[]): T[][] => xs.length <= 1 ? [xs] : xs.flatMap((x, i) => permutations([...xs.slice(0, i), ...xs.slice(i + 1)]).map((p) => [x, ...p]));
const fixture = (count: number): Row[] => Array.from({ length: count }, (_, n) => [200, 404].map((status, i) => ({
  id: uuid(100 + n * 2 + i), path: `/api/notes/${uuid(n + 1)}`, status,
}))).flat();

describe('QA: audit label ties', () => {
  it('canonicalizes three symmetric deleted notes across all 720 physical orders', () => {
    const rows = fixture(3);
    const expected = norm({ audit_log: rows }).tables;
    for (const order of permutations(rows)) assert.deepEqual(norm({ audit_log: order }).tables, expected);
  });

  it('ignores fresh UUID values and table insertion order across audit/backlog references', () => {
    const original: Tables = {
      audit_log: fixture(2),
      index_backlog: [1, 2].map((n) => ({ id: uuid(200 + n), entity_id: uuid(n), kind: 'note' })),
    };
    const renamed = JSON.parse(JSON.stringify(original).replace(/00000000-0000-4000-8000-/g, 'ffffffff-ffff-4fff-8fff-')) as Tables;
    const expected = norm(original).tables;
    for (const rows of permutations(renamed.audit_log)) {
      assert.deepEqual(norm({ index_backlog: [...renamed.index_backlog].reverse(), audit_log: rows }).tables, expected);
    }
  });

  it('preserves known labels, starts new labels after them and leaves frozen input untouched', () => {
    const known = new Map([[uuid(1), '<uuid:1>'], [uuid(2), '<uuid:2>']]);
    const rows = fixture(2);
    for (const row of rows) Object.freeze(row);
    Object.freeze(rows);
    const raw = Object.freeze({ audit_log: rows });
    const before = JSON.stringify(raw);
    const expected = norm(raw, known);
    for (const order of permutations(rows)) {
      const actual = norm({ audit_log: order }, known);
      assert.deepEqual(actual.tables, expected.tables);
      assert.equal(actual.ids.get(uuid(1)), '<uuid:1>');
      assert.equal(actual.ids.get(uuid(2)), '<uuid:2>');
      assert.equal(actual.ids.size, 6);
      assert.equal(new Set(actual.ids.values()).size, 6);
    }
    assert.deepEqual([...known], [[uuid(1), '<uuid:1>'], [uuid(2), '<uuid:2>']]);
    assert.equal(JSON.stringify(raw), before);
    assert.deepEqual(norm(raw).tables, norm(raw).tables, 'fresh calls have isolated state');
  });

  it('handles empty tables, one repeated id, nulls and absent optional fields', () => {
    assert.deepEqual(norm({}).tables, {});
    assert.deepEqual(norm({ audit_log: [] }).tables, { audit_log: [] });
    const rows: Row[] = [{ id: uuid(1), path: `/api/notes/${uuid(1)}`, status: null }, { path: null }];
    const result = norm({ audit_log: rows });
    assert.equal(result.ids.size, 1);
    assert.deepEqual(result.tables, norm({ audit_log: [...rows].reverse() }).tables);
    assert.notDeepEqual(result.tables, norm({ audit_log: [{ ...rows[0], status: 0 }, rows[1]] }).tables);
    assert.notDeepEqual(norm({ audit_log: [{ path: null }] }).tables, norm({ audit_log: [{}] }).tables);
  });

  it('does not hide status, path, multiplicity or reference changes', () => {
    const rows = fixture(2);
    const expected = norm({ audit_log: rows }).tables;
    const changedStatus = rows.map((r, i) => i === 0 ? { ...r, status: 500 } : r);
    const changedPath = rows.map((r, i) => i === 0 ? { ...r, path: `/api/tasks/${uuid(1)}` } : r);
    const changedReference = rows.map((r, i) => i === 0 ? { ...r, path: `/api/notes/${uuid(2)}` } : r);
    for (const changed of [changedStatus, changedPath, changedReference, rows.slice(1), [...rows, rows[0]]]) {
      assert.notDeepEqual(norm({ audit_log: changed }).tables, expected);
    }
  });

  it('keeps late backlog writes visible even when audit rows are unchanged', () => {
    const audit = fixture(2);
    const early = norm({ audit_log: audit, index_backlog: [] });
    const lateRows = [1, 2].map((n) => ({ id: uuid(200 + n), entity_id: uuid(n), kind: 'note' }));
    const late = norm({ audit_log: audit, index_backlog: lateRows });
    const differences = diff(early.tables, late.tables);
    assert.ok(differences.some((d) => d.path.startsWith('$.index_backlog')));
    assert.deepEqual(late.tables, norm({ index_backlog: [...lateRows].reverse(), audit_log: [...audit].reverse() }).tables);
    assert.equal(early.tables.index_backlog.length, 0);
    assert.equal(late.tables.index_backlog.length, 2);
  });

  it('integrates canonical snapshots with recording comparison while exposing changed data', () => {
    const dir = mkdtempSync(join(tmpdir(), 'audit-label-qa-'));
    try {
      const left = join(dir, 'baseline');
      const right = join(dir, 'run');
      mkdirSync(left);
      mkdirSync(right);
      const rows = fixture(2);
      const recording = (audit: Row[]) => ({ db: norm({ audit_log: audit }).tables });
      writeFileSync(join(left, '34-notes-native.json'), JSON.stringify(recording(rows)));
      writeFileSync(join(right, '34-notes-native.json'), JSON.stringify(recording([...rows].reverse())));
      assert.equal(compareDirs(left, right, () => {}), 0);
      writeFileSync(join(right, '34-notes-native.json'), JSON.stringify(recording(rows.slice(1))));
      const messages: string[] = [];
      assert.equal(compareDirs(left, right, (s) => messages.push(s)), 1);
      assert.ok(messages.some((s) => s.includes('$.db.audit_log')));
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it('terminates on a reference ring refinement cannot split and stays order independent', () => {
    // Every id is structurally identical, so only individualisation can break the tie; it must terminate.
    const ring = [1, 2, 3, 4].map((n) => ({ id: uuid(n), next: uuid((n % 4) + 1) }));
    const expected = norm({ links: ring }).tables;
    for (const order of permutations(ring)) assert.deepEqual(norm({ links: order }).tables, expected);
    const twoPairs = [1, 2, 3, 4].map((n) => ({ id: uuid(n), next: uuid(n % 2 ? n + 1 : n - 1) }));
    assert.notDeepEqual(norm({ links: twoPairs }).tables, expected, 'one 4-ring and two 2-rings stay distinct');
  });

  // Documented ceiling in normalizeTables: labels of ids symmetric in an earlier snapshot are fixed by that snapshot's
  // physical row order, so a later snapshot that tells them apart (one of two created notes deleted) can flip labels.
  // todo keeps the reproduction running without failing the suite until the owner item lands a fix.
  it('numbers a later snapshot independently of the earlier snapshot row order', { todo: 'cross-snapshot ceiling, see docs/handoffs/f4c12844.md' }, () => {
    const created = [1, 2].flatMap((n) => [200, 201].map((status, i) => ({ id: uuid(100 + n * 2 + i), path: `/api/notes/${uuid(n)}`, status })));
    const deleted = { id: uuid(200), path: `/api/notes/${uuid(1)}`, status: 404 };
    const later = (first: Row[]) => norm({ audit_log: [...created, deleted] }, norm({ audit_log: first }).ids).tables;
    const expected = later(created);
    for (const order of permutations(created)) assert.deepEqual(later(order), expected);
  });

  it('benchmarks 100 isolated four-row normalizations without a flaky timing threshold', (t) => {
    const rows = fixture(2);
    const start = performance.now();
    for (let i = 0; i < 100; i++) assert.equal(norm({ audit_log: rows }).tables.audit_log.length, 4);
    t.diagnostic(`100 isolated audit normalizations: ${(performance.now() - start).toFixed(2)} ms (observational)`);
  });
});
