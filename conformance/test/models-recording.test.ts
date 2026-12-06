import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { describe, it } from 'node:test';
import { diff } from '../src/compare.ts';
import { computeCoverage, groupCoverage, httpOpsByTag, nativeGateFailures, observedFrom, type NativeRegistry, type Observed } from '../src/coverage.ts';

type Row = Record<string, unknown>;
interface Http { method: string; path: string; status: number; response: Row }
interface Table { count: number; rows?: Row[] }
interface Recording {
  scenario: string;
  crash: unknown;
  unmatched: unknown[];
  tests: { passed: boolean; error: unknown }[];
  http: Http[];
  db: Record<string, Table>;
}
const read = (file: string): unknown => JSON.parse(readFileSync(new URL(file, import.meta.url), 'utf8'));
const recording = (): Recording => read('../baseline/48-models-recording.json') as Recording;
const contract = () => read('../../contract/openapi.json') as Parameters<typeof computeCoverage>[0];
const counts = { models: 36, capabilities: 4, 'local-engine': 3, modules: 3, onboarding: 4 };
const registry: NativeRegistry = { groups: Object.keys(counts), routes: [] };
type Traffic = Pick<Http, 'method' | 'path'>;
const coverage = (http: Traffic[]) => {
  const observed: Observed = { http: http.map((h) => ({ method: h.method, path: h.path.split('?')[0] })), wsOut: new Set(), wsIn: new Set(), covers: new Set() };
  return computeCoverage(contract(), {}, {}, observed);
};
const gate = (http: Traffic[]) => nativeGateFailures(contract(), {}, coverage(http), registry);
const baselineTraffic = () => observedFrom(fileURLToPath(new URL('../baseline/', import.meta.url))).http
  .filter((h) => /^\/(?:api\/(?:models|me\/models|capabilities|local-engine|modules|onboarding)(?:\/|$)|v1\/models$)/.test(h.path));
const responses = (b: Recording, method: string, path: string, status: number) => b.http
  .filter((h) => h.method === method && h.path === path && h.status === status).map((h) => h.response);

describe('models record-only evidence', () => {
  it('covers all 50 operations from traffic with no failures and keeps groups proxied', () => {
    const b = recording();
    assert.equal(b.scenario, 'models-recording');
    assert.equal(b.crash, null);
    assert.deepEqual(b.unmatched, []);
    assert.equal(b.tests.length, 157);
    assert.deepEqual(b.tests.filter((t) => !t.passed || t.error !== null), []);
    // Six model operations are recorded by earlier scenarios in the shared baseline.
    assert.deepEqual(groupCoverage(contract(), coverage(b.http)).models, { total: 36, covered: 30 });
    const groups = groupCoverage(contract(), coverage(baselineTraffic()));
    const report = read('../coverage.json') as { groups: typeof groups };
    const native = read('../../rust/crates/octipus-api/native-routes.json') as NativeRegistry;
    for (const [group, total] of Object.entries(counts)) {
      assert.deepEqual(groups[group], { total, covered: total });
      assert.deepEqual(report.groups[group], groups[group]);
      assert.equal(native.groups.some((g) => g === group || g.startsWith(group + ':/')), false);
      assert.equal(native.routes.some((r) => r.group === group), false);
    }
    assert.deepEqual(gate(baselineTraffic()), []);
  });

  it('rejects each missing operation, empty traffic and wrong HTTP methods', () => {
    const http = baselineTraffic();
    const operations = [...httpOpsByTag(contract())].filter(([tag]) => tag in counts).flatMap(([, ops]) => ops);
    assert.equal(operations.length, 50);
    const matches = http.map((h) => new Set(coverage([h]).http.coveredItems));
    for (const operation of operations) {
      assert.ok(gate(http.filter((_, i) => !matches[i].has(operation))).some((f) => f.endsWith('uncovered ' + operation)), operation);
    }
    assert.equal(gate([]).length, 50);
    assert.equal(gate(http.map((h) => ({ ...h, method: 'OPTIONS' }))).length, 50);
  });

  it('pins installer and destructive calls to refusals and schema errors', () => {
    const b = recording();
    for (const [method, path] of [
      ['POST', '/api/capabilities/install-all-missing'], ['POST', '/api/capabilities/browser/install'],
      ['DELETE', '/api/local-engine'], ['POST', '/api/models/recommend'],
    ]) {
      assert.deepEqual(b.http.filter((h) => h.method === method && h.path === path).map((h) => h.status), [401, 403]);
    }
    assert.deepEqual(b.http.filter((h) => h.path === '/api/local-engine/install').map((h) => h.status), [401, 403, 400, 422, 422]);
    assert.deepEqual(b.http.filter((h) => h.path === '/api/capabilities/no-such-tool/install').map((h) => h.status), [409]);
    assert.deepEqual(b.http.filter((h) => h.path === '/v1/models').map((h) => h.status), [401, 200, 200]);
    assert.deepEqual(b.http.filter((h) => h.path === '/api/modules/artifacts').map((h) => h.status), [403, 422]);
  });

  it('retains personal-model ownership, duplicate and invalid-input boundaries', () => {
    const b = recording();
    const creates = responses(b, 'POST', '/api/me/models', 201).map((r) => r.model as Row);
    assert.equal(creates.length, 2);
    assert.equal(creates[0].slug, 'mine');
    assert.equal(creates[1].slug, 'mine');
    assert.notEqual(creates[0].name, creates[1].name);
    const lists = responses(b, 'GET', '/api/me/models', 200).map((r) => r.models as Row[]);
    assert.deepEqual(lists, creates.map((m) => [m]));
    for (const model of creates) {
      assert.equal(model.hasKey, true);
      assert.equal(Object.hasOwn(model, 'key'), false);
    }
    assert.equal(responses(b, 'POST', '/api/me/models', 409).length, 1);
    assert.equal(responses(b, 'POST', '/api/me/models', 400).length, 3);
    assert.deepEqual(b.http.filter((h) => h.method === 'DELETE' && h.path === '/api/me/models/mine').map((h) => h.status), [200, 404, 200]);
    const patched = responses(b, 'PATCH', '/api/me/models/mine', 200)[0].model as Row;
    assert.equal(patched.name, creates[0].name);
    assert.equal(patched.isEnabled, false);
    assert.equal(patched.label, 'Mine');
  });

  it('preserves progress merge, isolation and oversized-answer refusal', () => {
    const b = recording();
    const writes = responses(b, 'PUT', '/api/onboarding/progress', 200);
    assert.equal(writes.length, 5);
    assert.deepEqual(writes[0], {});
    assert.deepEqual(writes[1], { dismissed: true });
    assert.deepEqual(writes[2], { dismissed: true, useCases: [] });
    assert.equal((writes[3].answers as Row).name, 'Ada');
    assert.deepEqual(writes[4], writes[3]);
    assert.deepEqual(responses(b, 'GET', '/api/onboarding/progress', 200), [{}, writes[4], {}]);
    assert.equal(responses(b, 'PUT', '/api/onboarding/progress', 422).length, 3);
    assert.deepEqual(responses(b, 'PUT', '/api/onboarding/progress', 413), [{ error: 'Answers are too large' }]);
  });

  it('stores standing instructions once per owner without duplicate text', () => {
    const b = recording();
    assert.equal(responses(b, 'PUT', '/api/onboarding/standing-instructions', 200).length, 3);
    const notes = b.db.notes;
    assert.equal(notes.count, 2);
    assert.ok(notes.rows);
    assert.equal(notes.rows.length, 2);
    assert.deepEqual(notes.rows.map((n) => n.body).sort(), ['# HEARTBEAT\nCheck the inbox.\n', 'Bob only.\n']);
    assert.equal(new Set(notes.rows.map((n) => n.user_id)).size, 2);
    assert.ok(notes.rows.every((n) => n.slug === 'heartbeat' && n.pinned === true));
  });

  it('detects response and DB drift and benchmarks isolated comparisons', (t) => {
    const b = recording();
    const changed = structuredClone(b);
    const model = changed.http.find((h) => h.path === '/api/me/models' && h.status === 201);
    assert.ok(model);
    (model.response.model as Row).hasKey = false;
    assert.ok(diff(b.http, changed.http).some((d) => d.path.includes('hasKey')));
    assert.ok(changed.db.notes.rows);
    changed.db.notes.rows[0].body = 'Changed standing instructions';
    assert.ok(diff(b.db, changed.db).some((d) => d.path.includes('body')));
    const start = performance.now();
    for (let i = 0; i < 10; i++) {
      assert.deepEqual(diff(b.http, structuredClone(b.http)), []);
      assert.deepEqual(diff(b.db, structuredClone(b.db)), []);
    }
    t.diagnostic(`10 isolated models HTTP/DB comparisons: ${(performance.now() - start).toFixed(2)} ms (observational; no timing threshold)`);
  });
});
