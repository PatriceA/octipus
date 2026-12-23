import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { describe, it } from 'node:test';
import { fileURLToPath } from 'node:url';
import { computeCoverage, groupCoverage, nativeGateFailures, observedFrom, templateRe } from '../src/coverage.ts';

type Json = Record<string, unknown>;
interface Recording {
  scenario: string;
  crash: unknown;
  unmatched: unknown[];
  provider: unknown[];
  tests: { passed: boolean; error: unknown }[];
  http: { method: string; path: string; status: number; response: Json }[];
}
const GROUPS = ['plugin-host', 'plugin-packages', 'plugins'];
const read = (file: string): unknown => JSON.parse(readFileSync(new URL(file, import.meta.url), 'utf8'));
const contract = read('../../contract/openapi.json') as Json;
const recording = read('../baseline/57-plugins-recording.json') as Recording;

const failures = (http: Recording['http']) => {
  const cov = computeCoverage(contract, {}, {}, {
    http: http.map(({ method, path }) => ({ method, path: path.split('?')[0] })),
    wsOut: new Set<string>(),
    wsIn: new Set<string>(),
    covers: new Set<string>(),
  });
  return nativeGateFailures(contract, {}, cov, { groups: GROUPS, routes: [] });
};

describe('plugin route groups (P3r): recorded evidence', () => {
  it('keeps wildcard keys inside the named plugin store', () => {
    const key = templateRe('/api/plugins/{name}/store/{*}');
    assert.ok(key.test('/api/plugins/x/store/0'));
    for (const path of ['/api/plugins//store/a', '/api/plugins/x/y/store/a', '/api/plugin-host/store/a']) {
      assert.equal(key.test(path), false, path);
    }
  });

  it('requires independent recording evidence for each store method and owner', (t) => {
    const start = performance.now();
    for (const [group, template] of [
      ['plugin-host', '/api/plugin-host/store/{*}'],
      ['plugin-packages', '/api/plugins/{name}/store/{*}'],
    ] as const) {
      const key = templateRe(template);
      for (const method of ['GET', 'PUT', 'DELETE']) {
        const http = recording.http.filter((p) => p.method !== method || !key.test(p.path));
        assert.deepEqual(failures(http), [
          `${group}: uncovered ${method} ${template}`,
        ]);
      }
    }
    t.diagnostic(`Six isolated store coverage checks took ${(performance.now() - start).toFixed(2)} ms`);
  });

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
    const cov = computeCoverage(contract, {}, {}, observedFrom(fileURLToPath(new URL('../baseline', import.meta.url))));
    const groups = groupCoverage(contract, cov);
    for (const group of GROUPS) {
      assert.ok(groups[group]?.total > 0, group);
      assert.equal(groups[group].covered, groups[group].total, group);
    }
    assert.deepEqual(nativeGateFailures(contract, {}, cov, { groups: GROUPS, routes: [] }), []);
  });

  it('covers all three groups independently and rejects a missing pin reset operation', () => {
    assert.deepEqual(failures(recording.http), []);
    const withoutReset = recording.http.filter((p) => p.method !== 'DELETE' || p.path !== '/api/plugin-packages/pins');
    assert.deepEqual(failures(withoutReset), ['plugin-packages: uncovered DELETE /api/plugin-packages/pins']);
  });

  it('records pin reset validation, refusal, success and repeat deletion in order', () => {
    const pins = recording.http.filter((p) => p.method === 'DELETE' && p.path === '/api/plugin-packages/pins');
    assert.deepEqual(pins.map((p) => p.status), [401, 403, 404, 422, 404, 404, 403, 200, 404]);
    const reset = pins.find((p) => p.status === 200)?.response;
    assert.ok(reset);
    assert.equal(reset.reset, true);
    assert.equal(reset.registry, 'marketplace');
    assert.equal(reset.name, 'conf-pinned');
    assert.equal(reset.version, '1.0.0');
    assert.deepEqual(pins.at(-1)?.response, { error: 'No pin for conf-pinned 1.0.0 in marketplace' });
  });

  it('records the host API on its refusals only: no host token exists outside a package call', () => {
    const host = recording.http.filter((p) => p.path.startsWith('/api/plugin-host/'));
    assert.ok(host.length >= 35);
    assert.deepEqual(host.filter((p) => p.status !== 401 && p.status !== 422), []);
  });
});
