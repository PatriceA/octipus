import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { describe, it } from 'node:test';
import { diff } from '../src/compare.ts';
import { type Observed, httpOperations, uncoveredHttp } from '../src/coverage.ts';

interface Recording {
  crash: unknown;
  scenario: string;
  tests: { passed: boolean; error: unknown }[];
  http: { method: string; path: string; status: number; response: unknown }[];
}

function recording(): Recording {
  return JSON.parse(readFileSync(new URL('../baseline/53-agents-recording.json', import.meta.url), 'utf8')) as Recording;
}

function contract(): Record<string, unknown> {
  const full = JSON.parse(readFileSync(new URL('../../contract/openapi.json', import.meta.url), 'utf8')) as {
    paths: Record<string, Record<string, { tags?: string[] }>>;
  };
  const groups = new Set(['chat', 'sessions', 'agents', 'swarm', 'gateway', 'roles', 'tools', 'topics']);
  return {
    paths: Object.fromEntries(Object.entries(full.paths).map(([path, methods]) => [
      path, Object.fromEntries(Object.entries(methods).filter(([, spec]) => spec.tags?.some((tag) => groups.has(tag)))),
    ])),
  };
}

function observed(http: Recording['http']): Observed {
  return { http: http.map((h) => ({ method: h.method, path: h.path.split('?')[0] })), wsIn: new Set(), wsOut: new Set(), covers: new Set() };
}

describe('QA: eight dark-group Node recordings', () => {
  it('records all 73 operations as real anonymous requests without coverage declarations', () => {
    const baseline = recording();
    assert.equal(baseline.scenario, 'agents-recording');
    assert.equal(baseline.crash, null);
    assert.equal(baseline.tests.length, 225);
    assert.deepEqual(baseline.tests.filter((t) => !t.passed || t.error !== null), []);
    assert.equal(httpOperations(contract()).length, 73);
    const anonymous = baseline.http.slice(0, 73);
    assert.equal(anonymous.length, 73);
    assert.ok(anonymous.every((h) => h.status === 401));
    assert.deepEqual(uncoveredHttp(contract(), observed(anonymous)), []);
    assert.equal(uncoveredHttp(contract(), observed([])).length, 73);
  });

  it('detects missing request evidence for each individual operation', () => {
    const anonymous = recording().http.slice(0, 73);
    const paths = contract().paths as Record<string, Record<string, unknown>>;
    for (const [path, methods] of Object.entries(paths)) {
      for (const [method, spec] of Object.entries(methods)) {
        const one = { paths: { [path]: { [method]: spec } } };
        const unrelated = anonymous.filter((entry) => uncoveredHttp(one, observed([entry])).length > 0);
        assert.deepEqual(uncoveredHttp(one, observed(unrelated)), [`${method.toUpperCase()} ${path}`]);
      }
    }
  });

  it('keeps domain errors and changed statuses visible while comparisons stay isolated', () => {
    const baseline = recording();
    const errors = baseline.http.filter((h) => h.status === 200 && typeof h.response === 'object'
      && h.response !== null && 'error' in h.response);
    assert.ok(errors.length > 0, 'Node 200 error bodies must remain recorded');
    for (const entry of errors) {
      const changed = structuredClone(entry);
      changed.response = { error: 'regression' };
      assert.ok(diff(entry, changed).length > 0);
      changed.status = 500;
      assert.ok(diff(entry, changed).some((d) => d.path.endsWith('.status')));
    }
    assert.deepEqual(diff(baseline, recording()), []);
  });
});
