import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { DRIFT_SQL, diffSnapshots } from '../src/seeds.ts';

describe('seed snapshot diff', () => {
  const snap = (sha: string, rows: unknown[]) => ({ roles: { count: rows.length, sha, rows } });

  it('reports nothing for equal snapshots', () => {
    assert.deepEqual(diffSnapshots(snap('a', [{ role: 'x' }]), snap('a', [{ role: 'x' }])), []);
  });

  it('reports a changed or missing table with a differing row', () => {
    const [line] = diffSnapshots(snap('a', [{ role: 'x' }, { role: 'y' }]), snap('b', [{ role: 'x' }]));
    assert.match(line, /^roles: 2 vs 1 rows; e\.g\. only left: \{"role":"y"\}$/);
    assert.match(diffSnapshots({}, snap('a', []))[0], /^roles: missing vs 0 rows/);
  });

  it('drifts every seeded table', () => {
    for (const table of ['skills', 'skill_topic_assignments', 'roles', 'pipeline_templates']) assert.match(DRIFT_SQL, new RegExp(`\\b${table}\\b`));
  });
});
