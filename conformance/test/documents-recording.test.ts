import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { describe, it } from 'node:test';
import { diff } from '../src/compare.ts';
import { computeCoverage, groupCoverage, httpOpsByTag, nativeGateFailures, type Observed } from '../src/coverage.ts';

type Row = Record<string, unknown>;
interface Http { method: string; path: string; status: number; request: Row | string | null; response: Row }
interface Recording { scenario: string; crash: unknown; unmatched: unknown[]; tests: { passed: boolean; error: unknown }[]; http: Http[] }
const groups = ['documents', 'scan-folders', 'code-index', 'media'];
const read = (file: string) => JSON.parse(readFileSync(new URL(file, import.meta.url), 'utf8'));
// Parse anew for each test: mutation probes must never change another test's input.
const recording = (): Recording => read('../baseline/46-documents-native.json');
const contract = () => read('../../contract/openapi.json');
const observed = (http: Http[]): Observed => ({
  http: http.map((h) => ({ method: h.method, path: h.path.split('?')[0] })),
  wsOut: new Set(), wsIn: new Set(), covers: new Set(),
});
const coverage = (http: Http[]) => computeCoverage(contract(), {}, {}, observed(http));
const gate = (http: Http[]) => nativeGateFailures(contract(), {}, coverage(http), { groups, routes: [] });
function find(http: Http[], predicate: (h: Http) => boolean): Http {
  const found = http.find(predicate);
  assert.ok(found, 'required documents exchange missing');
  return found;
}
const body = (h: Http): Row => typeof h.request === 'object' && h.request !== null ? h.request : {};

describe('QA: record-only documents contract', () => {
  it('records all 18 operations without declared coverage, crashes or failed assertions', () => {
    const b = recording();
    assert.equal(b.scenario, 'documents-native');
    assert.equal(b.crash, null);
    assert.deepEqual(b.unmatched, []);
    assert.equal(b.tests.length, 129);
    assert.deepEqual(b.tests.filter((t) => !t.passed || t.error !== null), []);
    const perGroup = groupCoverage(contract(), coverage(b.http));
    for (const [i, count] of [6, 5, 4, 3].entries()) assert.deepEqual(perGroup[groups[i]], { total: count, covered: count });
    assert.deepEqual(gate(b.http), []);
  });

  it('rejects every individually missing operation and path/method impostors', () => {
    const b = recording();
    const api = contract();
    const ops = groups.flatMap((g) => httpOpsByTag(api).get(g) ?? []);
    assert.equal(ops.length, 18);
    const matches = b.http.map((h) => new Set(coverage([h]).http.coveredItems));
    for (const op of ops) {
      // Remove all requests matching this operation using the public coverage API,
      // including query variants and deliberately invalid ids.
      const reduced = b.http.filter((_, i) => !matches[i].has(op));
      assert.ok(gate(reduced).some((failure) => failure.endsWith(`uncovered ${op}`)), op);
    }
    for (const http of [[], b.http.map((h) => ({ ...h, method: 'OPTIONS' })), b.http.map((h) => ({ ...h, path: `/lookalike${h.path}` }))]) {
      assert.equal(gate(http).length, 18);
    }
  });

  it('pins upload completion, raw-file deviation, missing files and cancellation states', () => {
    const http = recording().http;
    const upload = find(http, (h) => h.path === '/api/documents/upload' && h.status === 200);
    const uploaded = (upload.response.uploaded as Row[])[0];
    assert.equal(uploaded.status, 'queued');
    const path = `/api/documents/${uploaded.id}`;
    const doc = find(http, (h) => h.path === path && h.status === 200).response;
    assert.equal(doc.status, 'completed');
    assert.equal(doc.protectionLevel, 1);
    assert.equal(doc.ocrText, 'Conformance invoice 42\nAmount due: 12.50 EUR\nPayable within 14 days.\n');
    for (const suffix of ['/raw', '/raw?download=1']) {
      assert.deepEqual(find(http, (h) => h.path === path + suffix && h.status === 200).response, { path: doc.storagePath, size: 69 });
    }
    assert.deepEqual(find(http, (h) => h.status === 410).response, { error: 'File no longer available on disk' });
    assert.deepEqual(http.filter((h) => h.path.endsWith('/cancel') && h.status === 200).map((h) => h.response), [
      { action: 'removed_from_queue', success: true },
      { action: 'marked_cancelled', success: true },
      { error: 'Document is already completed', success: false },
    ]);
  });

  it('retains anonymous refusals, owner isolation, zero-limit and denied-workspace behavior', () => {
    const http = recording().http;
    assert.deepEqual(gate(http.filter((h) => h.status === 401)), []);
    const bob = find(http, (h) => h.path === '/api/documents' && (h.response.documents as Row[] | undefined)?.[0]?.originalName === 'bob.txt');
    assert.equal((bob.response.documents as Row[]).length, 1);
    const upload = find(http, (h) => h.path === '/api/documents/upload' && h.status === 200);
    const id = (upload.response.uploaded as Row[])[0].id;
    for (const suffix of ['', '/raw']) assert.equal(find(http, (h) => h.path === `/api/documents/${id}${suffix}` && h.status === 404).response.error, 'Document not found');
    for (const [method, suffix] of [['DELETE', ''], ['POST', '/cancel']]) {
      assert.ok(http.some((h) => h.method === method && h.path.startsWith('/api/documents/') && h.path.endsWith(suffix) && h.status === 404));
    }
    assert.deepEqual(find(http, (h) => h.path === '/api/documents?limit=0').response.documents, []);
    assert.equal(find(http, (h) => h.response.code === 'workspace_denied').status, 404);
  });

  it('pins scan path/level boundaries, duplicate-path defect and single-file idempotency', () => {
    const http = recording().http.filter((h) => h.path.startsWith('/api/scan-folders'));
    for (const path of ['relative/dir', '/', '/etc']) assert.equal(find(http, (h) => h.method === 'POST' && body(h).path === path).status, 400);
    for (const level of [0, 5]) assert.equal(find(http, (h) => body(h).defaultProtectionLevel === level).status, 422);
    assert.equal(find(http, (h) => body(h).enabled === 'yes').status, 422);
    assert.deepEqual(http.filter((h) => h.status === 500).map((h) => h.method), ['POST', 'PATCH']);
    assert.deepEqual(http.filter((h) => h.path.endsWith('/scan') && h.status === 200).map((h) => h.response.filed), [1, 0]);
    assert.ok(http.some((h) => h.path.endsWith('/scan') && h.status === 409));
    assert.ok(recording().http.some((h) => h.response.status === 'completed' && (h.response.metadata as Row | undefined)?.source === 'scan_folder'));
    const modules = recording().http.filter((h) => h.method === 'GET' && h.path === '/api/modules');
    assert.deepEqual(modules.at(-1)?.response.enabled, modules[0].response.enabled);
  });

  it('separates invalid media/embedding inputs from missing capabilities and token shapes', () => {
    const http = recording().http;
    for (const [path, invalid, capability] of [
      ['/api/media/images', (h: Http) => body(h).prompt === '', 'draw'],
      ['/api/media/describe', (h: Http) => h.status !== 401 && Object.keys(body(h)).length === 0, 'see'],
      ['/api/code-index/cocoindex/document/embeddings', (h: Http) => Array.isArray(body(h).input) && (body(h).input as unknown[]).length === 0, 'embedding'],
    ] as const) {
      assert.equal(find(http, (h) => h.path === path && invalid(h)).status, 422);
      const refused = find(http, (h) => h.path === path && h.status === 409);
      assert.equal(refused.response.capability, capability);
      assert.equal(refused.response.code, 'capability_not_configured');
    }
    assert.equal(find(http, (h) => body(h).workspacePath === 'a\u0000b').status, 400);
    const publicLinks = http.filter((h) => h.path.startsWith('/api/media/public/'));
    assert.deepEqual(publicLinks.map((h) => h.status), [401, 404]);
  });

  it('detects changed isolation/status/scan results and benchmarks isolated comparisons', (t) => {
    const baseline = recording().http;
    const original = JSON.stringify(baseline);
    const start = performance.now();
    for (let i = 0; i < 50; i++) {
      const actual = structuredClone(baseline);
      assert.deepEqual(diff(baseline, actual), []);
      find(actual, (h) => h.response.code === 'workspace_denied').status = 200;
      find(actual, (h) => h.path.endsWith('/scan') && h.response.filed === 0).response.filed = 1;
      const changes = diff(baseline, actual);
      assert.ok(changes.some((d) => d.path.endsWith('.status')));
      assert.ok(changes.some((d) => d.path.endsWith('.response.filed')));
    }
    assert.equal(JSON.stringify(baseline), original);
    t.diagnostic(`50 isolated documents recording comparisons: ${(performance.now() - start).toFixed(2)} ms (observational; no timing threshold)`);
  });
});
