import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { performance } from 'node:perf_hooks';
import { describe, it } from 'node:test';
import { computeCoverage, groupCoverage, httpOpsByTag, nativeGateFailures, observedFrom } from '../src/coverage.ts';

type Json = Record<string, unknown>;
interface Recording {
  scenario: string;
  crash: unknown;
  unmatched: unknown[];
  provider: unknown[];
  tests: { passed: boolean; error: unknown }[];
  http: { method: string; path: string; status: number; response: unknown }[];
  ws: { path: string; frames: { dir: string; data: unknown }[] }[];
}
const GROUPS = ['records', 'cases', 'evaluations', 'eval', 'graph', 'digest', 'notifications',
  'heartbeat', 'webhooks', 'openai-compat', 'search', 'context-hooks', 'hooks', 'octipus-artifact-client.js'];
const NATIVE = ['records', 'cases', 'evaluations', 'graph', 'notifications', 'context-hooks', 'octipus-artifact-client.js'];
const read = (file: string): unknown => JSON.parse(readFileSync(new URL(file, import.meta.url), 'utf8'));
const contract = read('../../contract/openapi.json') as Json;
const recording = read('../baseline/52-remaining-recording.json') as Recording;
const coverage = () => computeCoverage(contract, {}, {}, observedFrom(new URL('../baseline', import.meta.url).pathname));

describe('remaining route groups: recorded evidence and D13 boundaries', () => {
  it('covers every group operation with actual HTTP traffic and no unplanned provider call', () => {
    assert.equal(recording.scenario, 'remaining-recording');
    assert.equal(recording.crash, null);
    assert.deepEqual(recording.unmatched, []);
    assert.deepEqual(recording.provider, []);
    assert.ok(recording.tests.length > 0);
    assert.deepEqual(recording.tests.filter((t) => !t.passed || t.error !== null), []);
    const cov = coverage();
    const groups = groupCoverage(contract, cov);
    for (const group of GROUPS) {
      assert.ok(groups[group]?.total > 0, group);
      assert.equal(groups[group].covered, groups[group].total, group);
    }
    assert.deepEqual(nativeGateFailures(contract, {}, cov, { groups: GROUPS, routes: [] }), []);
  });

  it('fails the prospective group gate for every individually missing operation', () => {
    const cov = coverage();
    for (const [group, ops] of httpOpsByTag(contract)) {
      if (!GROUPS.includes(group)) continue;
      for (const op of ops) {
        const missing = { ...cov, http: { ...cov.http,
          covered: cov.http.covered - 1,
          coveredItems: cov.http.coveredItems.filter((item) => item !== op),
          uncovered: [...cov.http.uncovered, op],
        } };
        assert.deepEqual(nativeGateFailures(contract, {}, missing, { groups: [group], routes: [] }),
          [`${group}: uncovered ${op}`]);
      }
    }
  });

  it('keeps D13 deferred groups proxied and registers only accepted native groups', () => {
    const registry = read('../../rust/crates/octipus-api/native-routes.json') as {
      groups: string[]; routes: { group: string | null }[];
    };
    for (const group of GROUPS) {
      assert.equal(registry.groups.includes(group), NATIVE.includes(group), group);
      assert.equal(registry.routes.some((r) => r.group === group), NATIVE.includes(group), group);
    }
  });

  it('records federation refusal without accepting a peer or hiding close code', () => {
    const federation = recording.ws.filter((s) => s.path === '/federation');
    assert.equal(federation.length, 1);
    assert.deepEqual(federation[0].frames, [{ dir: 'close', data: { code: 4403 } }]);
  });

  it('preserves successful lifecycle traffic, validation failures and owner refusals', () => {
    for (const prefix of ['/api/records', '/api/cases', '/api/context-hooks']) {
      const rows = recording.http.filter((h) => h.path === prefix || h.path.startsWith(`${prefix}/`) || h.path.startsWith(`${prefix}?`));
      assert.ok(rows.some((h) => h.method === 'POST' && h.status >= 200 && h.status < 300), prefix);
      assert.ok(rows.some((h) => h.method === 'PATCH' && h.status === 200), prefix);
      assert.ok(rows.some((h) => h.method === 'DELETE' && h.status === 200), prefix);
      for (const status of [400, 401, 404, 422]) assert.ok(rows.some((h) => h.status === status), `${prefix}: ${status}`);
    }
  });

  it('benchmarks 100 isolated group-gate checks without a timing threshold', (t) => {
    const cov = coverage();
    const before = JSON.stringify(cov);
    const began = performance.now();
    for (let n = 0; n < 100; n++) {
      const isolated = structuredClone(cov);
      assert.deepEqual(nativeGateFailures(contract, {}, isolated, { groups: [...GROUPS], routes: [] }), []);
    }
    assert.equal(JSON.stringify(cov), before);
    t.diagnostic(`100 isolated remaining-group gates: ${(performance.now() - began).toFixed(2)} ms (observational)`);
  });
});
