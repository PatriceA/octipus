import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { describe, it } from 'node:test';
import { computeCoverage, groupCoverage, nativeGateFailures, observedFrom, templateRe } from '../src/coverage.ts';

type Json = Record<string, unknown>;
interface Recording {
  scenario: string;
  crash: unknown;
  unmatched: unknown[];
  provider: unknown[];
  tests: { passed: boolean; error: unknown }[];
  http: { method: string; path: string; status: number }[];
}
const GROUPS = ['plugin-host', 'plugin-packages', 'plugins'];
const read = (file: string): unknown => JSON.parse(readFileSync(new URL(file, import.meta.url), 'utf8'));
const contract = read('../../contract/openapi.json') as Json;
const recording = read('../baseline/57-plugins-recording.json') as Recording;

describe('plugin route groups (P3r): recorded evidence', () => {
  it('a {*} template matches one or more segments, a {param} exactly one', () => {
    assert.ok(templateRe('/api/plugins/{name}/store/{*}').test('/api/plugins/x/store/a/b'));
    assert.ok(templateRe('/api/plugins/{name}/store/{*}').test('/api/plugins/x/store/a'));
    assert.ok(!templateRe('/api/plugins/{name}/store/{*}').test('/api/plugins/x/store/'));
    assert.ok(!templateRe('/api/plugins/{name}').test('/api/plugins/x/y'));
  });

  it('covers every operation of the three groups with passing, provider-free tests', () => {
    assert.equal(recording.scenario, 'plugins-recording');
    assert.equal(recording.crash, null);
    assert.deepEqual(recording.unmatched, []);
    assert.deepEqual(recording.provider, []);
    assert.deepEqual(recording.tests.filter((t) => !t.passed || t.error !== null), []);
    const cov = computeCoverage(contract, {}, {}, observedFrom(new URL('../baseline', import.meta.url).pathname));
    const groups = groupCoverage(contract, cov);
    for (const group of GROUPS) {
      assert.ok(groups[group]?.total > 0, group);
      assert.equal(groups[group].covered, groups[group].total, group);
    }
    assert.deepEqual(nativeGateFailures(contract, {}, cov, { groups: GROUPS, routes: [] }), []);
  });

  it('records the host API on its refusals only: no host token exists outside a package call', () => {
    const host = recording.http.filter((p) => p.path.startsWith('/api/plugin-host/'));
    assert.ok(host.length >= 35);
    assert.deepEqual(host.filter((p) => p.status !== 401 && p.status !== 422), []);
  });
});
