import assert from 'node:assert/strict';
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { performance } from 'node:perf_hooks';
import { spawnSync } from 'node:child_process';
import { describe, it } from 'node:test';
import { fileURLToPath } from 'node:url';
import { type Observed, computeCoverage, groupCoverage, nativeGateFailures } from '../src/coverage.ts';

const openapi = { paths: {
  '/notes/{id}': { parameters: [], get: { tags: ['notes', 'shared'] }, delete: { tags: ['notes'] } },
  '/health': { get: { tags: ['health'] } },
} };
const ws = { 'x-messages': { clientToServer: { auth: {}, ping: {} }, serverToClient: { auth: {}, pong: {} } } };
const mcp = { tools: [{ name: 'read' }, { name: 'write' }], groups: { reader: ['read'], writer: ['write'] } };
const observed = (): Observed => ({ http: [], wsOut: new Set<string>(), wsIn: new Set<string>(), covers: new Set<string>() });

describe('native coverage boundaries', () => {
  it('counts each tag independently and ignores path-level metadata', () => {
    const obs = observed();
    obs.covers.add('GET /notes/{id}');
    const cov = computeCoverage(openapi, ws, mcp, obs);
    assert.deepEqual(groupCoverage(openapi, cov), {
      health: { total: 1, covered: 0 }, notes: { total: 2, covered: 1 }, shared: { total: 1, covered: 1 },
    });
    assert.deepEqual(nativeGateFailures(openapi, mcp, cov, { groups: ['shared'], routes: [] }), []);
    assert.deepEqual(nativeGateFailures(openapi, mcp, cov, { groups: ['notes'], routes: [] }), ['notes: uncovered DELETE /notes/{id}']);
  });

  it('requires both WS directions even when message names overlap', () => {
    const obs = observed();
    obs.wsOut.add('auth');
    obs.wsOut.add('ping');
    obs.wsIn.add('pong');
    assert.deepEqual(nativeGateFailures(openapi, mcp, computeCoverage(openapi, ws, mcp, obs), { groups: ['ws'], routes: [] }), ['ws: uncovered ws:auth']);
    obs.wsIn.add('auth');
    assert.deepEqual(nativeGateFailures(openapi, mcp, computeCoverage(openapi, ws, mcp, obs), { groups: ['ws'], routes: [] }), []);
  });

  it('gates only selected MCP group, or every tool for mcp:*', () => {
    const obs = observed();
    obs.covers.add('mcp:read');
    const cov = computeCoverage(openapi, ws, mcp, obs);
    assert.deepEqual(nativeGateFailures(openapi, mcp, cov, { groups: ['mcp:reader'], routes: [] }), []);
    assert.deepEqual(nativeGateFailures(openapi, mcp, cov, { groups: ['mcp:writer'], routes: [] }), ['mcp:writer: uncovered mcp:write']);
    assert.deepEqual(nativeGateFailures(openapi, mcp, cov, { groups: ['mcp:*'], routes: [] }), ['mcp:*: uncovered mcp:write']);
    assert.match(nativeGateFailures(openapi, mcp, cov, { groups: ['mcp:missing'], routes: [] })[0], /not an OpenAPI tag/);
  });

  it('gates a <tag>:<path> sub-group on the tag operations at or below that path only', () => {
    const api = { paths: {
      '/api/admin/audit': { get: { tags: ['admin'] } },
      '/api/admin/auditors': { get: { tags: ['admin'] } },
      '/api/admin/users': { get: { tags: ['admin'] } },
      '/api/settings/audit': { get: { tags: ['settings'] } },
    } };
    const obs = observed();
    const cov = () => computeCoverage(api, ws, mcp, obs);
    const gate = (groups: string[], routes: Array<{ method: string; path: string; group: string | null }> = []) => nativeGateFailures(api, mcp, cov(), { groups, routes });
    const g = 'admin:/api/admin/audit';
    assert.deepEqual(gate([g]), [`${g}: uncovered GET /api/admin/audit`]);
    obs.covers.add('GET /api/admin/audit');
    assert.deepEqual(gate([g], [{ method: 'GET', path: '/api/admin/audit', group: g }]), []);
    // A prefix is matched on whole segments; another tag's or a sibling's operation is outside the sub-group.
    assert.match(gate([g], [{ method: 'GET', path: '/api/admin/auditors', group: g }])[0], /is not an operation of this tag/);
    assert.match(gate([g], [{ method: 'GET', path: '/api/admin/users', group: g }])[0], /is not an operation of this tag/);
    assert.match(gate([g], [{ method: 'GET', path: '/api/{x}/audit', group: g }])[0], /captures contract operation GET \/api\/settings\/audit/);
    assert.match(gate([g], [{ method: 'GET', path: '/api/admin/audit/extra', group: g }])[0], /is not an operation of this tag/);
    assert.match(gate([], [{ method: 'GET', path: '/api/admin/audit', group: g }])[0], /group missing from the registry groups/);
    assert.deepEqual(gate(['admin:/api/nothing']), ['admin:/api/nothing: no operation of tag admin at or below /api/nothing']);
    assert.deepEqual(gate(['nope:/api/admin/audit']), ['nope:/api/admin/audit: no operation of tag nope at or below /api/admin/audit']);
  });

  it('requires every method and descendant operation of an audit sub-group', () => {
    const api = { paths: {
      '/api/admin/audit': { get: { tags: ['admin'] }, post: { tags: ['admin'] } },
      '/api/admin/audit/{id}': { get: { tags: ['admin'] } },
      '/api/admin/auditors': { get: { tags: ['admin'] } },
      '/api/admin/audit/{id}/foreign': { get: { tags: ['settings'] } },
    } };
    const obs = observed();
    const group = 'admin:/api/admin/audit';
    const gate = () => nativeGateFailures(api, mcp, computeCoverage(api, ws, mcp, obs), {
      groups: [group], routes: [{ method: 'GET', path: '/api/admin/audit/{entry}', group }],
    });
    obs.covers.add('GET /api/admin/audit');
    assert.deepEqual(gate(), [
      `${group}: uncovered POST /api/admin/audit`,
      `${group}: uncovered GET /api/admin/audit/{id}`,
    ]);
    obs.covers.add('POST /api/admin/audit');
    obs.covers.add('GET /api/admin/audit/{id}');
    assert.deepEqual(gate(), [], 'uncovered sibling and foreign tag stay outside this sub-group');
    const wrongRoute = nativeGateFailures(api, mcp, computeCoverage(api, ws, mcp, obs), {
      groups: [group], routes: [{ method: 'GET', path: '/api/admin/audit/{entry}/foreign', group }],
    });
    assert.ok(wrongRoute.some((failure) => failure.includes('contract tags: settings')));
  });

  it('treats plain mcp as the HTTP tag of /api/mcp, not the MCP tool set', () => {
    const api = { paths: { ...openapi.paths, '/api/mcp/circuit': { get: { tags: ['mcp'] } } } };
    const obs = observed();
    obs.covers.add('mcp:read');
    obs.covers.add('mcp:write');
    const cov = computeCoverage(api, ws, mcp, obs);
    assert.deepEqual(nativeGateFailures(api, mcp, cov, { groups: ['mcp'], routes: [] }), ['mcp: uncovered GET /api/mcp/circuit']);
    assert.deepEqual(nativeGateFailures(api, mcp, cov, { groups: ['mcp:*'], routes: [] }), []);
    const tagged = { paths: { ...api.paths, '/ws': { get: { tags: ['ws'] } } } };
    assert.match(nativeGateFailures(tagged, mcp, computeCoverage(tagged, ws, mcp, obs), { groups: ['ws'], routes: [] })[0], /ambiguous/);
  });

  it('rejects contract operations served natively outside their tag group', () => {
    const obs = observed();
    obs.covers.add('GET /health');
    const cov = computeCoverage(openapi, ws, mcp, obs);
    const gate = (groups: string[], route: { method: string; path: string; group: string | null }) => nativeGateFailures(openapi, mcp, cov, { groups, routes: [route] });
    assert.match(gate([], { method: 'GET', path: '/notes/{id}', group: null })[0], /^null: native route GET \/notes\/\{id\} is not an operation of this tag \(contract tags: notes, shared\)/);
    assert.match(gate(['ws'], { method: 'GET', path: '/notes/{id}', group: 'ws' }).at(-1) ?? '', /^ws: native route GET \/notes\/\{id\} is not an operation/);
    assert.match(gate([], { method: 'GET', path: '/health', group: 'health' })[0], /group missing from the registry groups/);
    assert.deepEqual(gate([], { method: 'GET', path: '/metrics', group: null }), []);
    // Renamed parameters, axum `:id` syntax and a trailing slash are the same operation.
    for (const path of ['/notes/{qaParam}', '/notes/:noteId', '/notes/{id}/']) {
      assert.match(gate([], { method: 'get', path, group: null })[0], /contract tags: notes, shared/);
      assert.deepEqual(gate(['shared'], { method: 'GET', path, group: 'shared' }).filter((x) => x.includes('native route')), []);
    }
    assert.match(gate([], { method: 'GET', path: '/{*rest}', group: null })[0], /is a wildcard/);
    // A literal path that a contract template matches serves that operation (GET /notes/{id} with id=export).
    assert.match(gate([], { method: 'GET', path: '/notes/export', group: null })[0], /contract tags: notes, shared/);
    assert.deepEqual(gate(['shared'], { method: 'GET', path: '/notes/export', group: 'shared' }).filter((x) => x.includes('native route')), []);
    assert.deepEqual(gate([], { method: 'POST', path: '/notes/export', group: null }), []);
    assert.deepEqual(gate([], { method: 'GET', path: '/notes/export/raw', group: null }), []);
  });

  it('rejects parameter routes that capture literal or foreign-tag contract operations', () => {
    const api = { paths: {
      '/api/notes': { get: { tags: ['notes'] } },
      '/api/notes/{id}': { get: { tags: ['notes'] } },
      '/api/tasks/export': { get: { tags: ['tasks'] } },
      '/api/files/{*}': { get: { tags: ['files'] } },
    } };
    const obs = observed();
    for (const op of ['GET /api/notes', 'GET /api/notes/{id}', 'GET /api/tasks/export', 'GET /api/files/{*}']) obs.covers.add(op);
    const cov = computeCoverage(api, ws, mcp, obs);
    const gate = (groups: string[], route: { method: string; path: string; group: string | null }) => nativeGateFailures(api, mcp, cov, { groups, routes: [route] });
    assert.deepEqual(gate([], { method: 'GET', path: '/api/{segment}', group: null }), [
      'null: native route GET /api/{segment} captures contract operation GET /api/notes outside this tag (contract tags: notes)',
    ]);
    assert.deepEqual(gate(['notes'], { method: 'GET', path: '/api/{one}/{two}', group: 'notes' }), [
      'notes: native route GET /api/{one}/{two} captures contract operation GET /api/tasks/export outside this tag (contract tags: tasks)',
      'notes: native route GET /api/{one}/{two} captures contract operation GET /api/files/{*} outside this tag (contract tags: files)',
    ]);
    // Captures only its own tag: allowed; the group's coverage gate still applies.
    assert.deepEqual(gate(['notes'], { method: 'GET', path: '/api/notes/{x}', group: 'notes' }), []);
    assert.match(gate([], { method: 'GET', path: '/api/files/a/b/c', group: null })[0], /captures contract operation GET \/api\/files\/\{\*\}/);
    assert.deepEqual(gate([], { method: 'POST', path: '/api/{segment}', group: null }), []);
    // The contract's own catch-all: allowed under its tag, still a wildcard elsewhere.
    assert.deepEqual(gate(['files'], { method: 'GET', path: '/api/files/{*}', group: 'files' }), []);
    assert.match(gate(['notes'], { method: 'GET', path: '/api/files/{*}', group: 'notes' })[0], /is a wildcard/);
    assert.match(gate([], { method: 'GET', path: '/api/files/{*}', group: null })[0], /is a wildcard/);
  });

  it('accepts a literal/parameter split that a static-first router resolves like Node, only when both sides are mounted', () => {
    // POST /api/hooks/{id}/test (hooks) and POST /api/hooks/incoming/{hookId} (webhooks) share
    // POST /api/hooks/incoming/test; Elysia and matchit both give it to the literal `incoming` route.
    const api = { paths: {
      '/api/hooks/{id}/test': { post: { tags: ['hooks'] } },
      '/api/hooks/incoming/{hookId}': { post: { tags: ['webhooks'] } },
    } };
    const obs = observed();
    for (const op of ['POST /api/hooks/{id}/test', 'POST /api/hooks/incoming/{hookId}']) obs.covers.add(op);
    const cov = computeCoverage(api, ws, mcp, obs);
    const hooks = { method: 'POST', path: '/api/hooks/{id}/test', group: 'hooks' };
    const incoming = { method: 'POST', path: '/api/hooks/incoming/{hookId}', group: 'webhooks' };
    assert.deepEqual(nativeGateFailures(api, mcp, cov, { groups: ['hooks', 'webhooks'], routes: [hooks, incoming] }), []);
    // Without the literal route mounted, the parameter route would take /api/hooks/incoming/test.
    assert.deepEqual(nativeGateFailures(api, mcp, cov, { groups: ['hooks'], routes: [hooks] }), [
      'hooks: native route POST /api/hooks/{id}/test captures contract operation POST /api/hooks/incoming/{hookId} outside this tag (contract tags: webhooks)',
    ]);
    // A literal route that is not itself an operation of its tag still captures.
    assert.match(nativeGateFailures(api, mcp, cov, { groups: ['hooks', 'webhooks'], routes: [hooks, { ...incoming, group: 'other' }] }).join('\n'), /captures contract operation POST \/api\/hooks\/\{id\}\/test/);
  });

  it('rejects broad null-group parameter routes against the real contract', () => {
    const real = JSON.parse(readFileSync(resolve(fileURLToPath(import.meta.url), '../../../contract/openapi.json'), 'utf8'));
    const cov = computeCoverage(real, ws, mcp, observed());
    for (const path of ['/api/{segment}', '/api/{one}/{two}']) {
      assert.ok(nativeGateFailures(real, mcp, cov, { groups: [], routes: [{ method: 'GET', path, group: null }] }).some((f) => f.includes('captures contract operation')), path);
    }
  });

  it('rejects method, path and tag mismatches for otherwise fully covered groups', () => {
    const obs = observed();
    obs.covers.add('GET /health');
    const cov = computeCoverage(openapi, ws, mcp, obs);
    for (const route of [
      { method: 'POST', path: '/health', group: 'health' },
      { method: 'GET', path: '/health/extra', group: 'health' },
      { method: 'GET', path: '/notes/{id}', group: 'health' },
    ]) assert.match(nativeGateFailures(openapi, mcp, cov, { groups: ['health'], routes: [route] })[0], /not an operation of this tag/);
    assert.deepEqual(nativeGateFailures(openapi, mcp, cov, { groups: ['health'], routes: [{ method: 'get', path: '/health', group: 'health' }] }), []);
  });

  it('does not count a HEAD recording as coverage of GET or DELETE on the same path', () => {
    const api = { paths: { '/notes/{id}': {
      get: { tags: ['notes'] }, head: { tags: ['notes'] }, delete: { tags: ['notes'] },
    } } };
    const obs = observed();
    obs.http.push({ method: 'HEAD', path: '/api/notes/one' });
    const cov = computeCoverage(api, ws, mcp, obs);
    assert.deepEqual(cov.http.coveredItems, ['HEAD /notes/{id}']);
    assert.deepEqual(nativeGateFailures(api, mcp, cov, { groups: ['notes'], routes: [] }), [
      'notes: uncovered GET /notes/{id}', 'notes: uncovered DELETE /notes/{id}',
    ]);
  });

  it('benchmarks gate at contract scale without a flaky timing threshold', (t) => {
    const paths = Object.fromEntries(Array.from({ length: 796 }, (_, i) => [`/items/${i}`, { get: { tags: [`group-${i % 75}`] } }]));
    const api = { paths };
    const obs = observed();
    for (const path of Object.keys(paths)) obs.covers.add(`GET ${path}`);
    const groups = Array.from({ length: 75 }, (_, i) => `group-${i}`);
    const started = performance.now();
    for (let i = 0; i < 20; i++) {
      const cov = computeCoverage(api, ws, mcp, obs);
      assert.equal(cov.http.covered, 796);
      assert.equal(Object.keys(groupCoverage(api, cov)).length, 75);
      assert.deepEqual(nativeGateFailures(api, mcp, cov, { groups, routes: [] }), []);
    }
    t.diagnostic(`coverage + native gate: 20 × 796 operations / 75 groups, ${(performance.now() - started).toFixed(2)} ms (observational)`);
  });
});

// Exercise the real CLI with private contract/baseline/report files. No backend,
// database, environment file or committed coverage report is used or changed.
describe('native coverage CLI', () => {
  function fixture(t: { after: (fn: () => void) => void }) {
    const root = mkdtempSync(join(tmpdir(), 'native-coverage-'));
    t.after(() => rmSync(root, { recursive: true, force: true }));
    const conf = join(root, 'conformance');
    for (const path of ['src', 'baseline']) mkdirSync(join(conf, path), { recursive: true });
    mkdirSync(join(root, 'contract'));
    mkdirSync(join(root, 'rust/crates/octipus-api'), { recursive: true });
    writeFileSync(join(root, 'package.json'), '{"type":"module"}');
    copyFileSync(resolve(import.meta.dirname, '../src/coverage.ts'), join(conf, 'src/coverage.ts'));
    writeFileSync(join(conf, 'src/scenarios.ts'), 'export const SCENARIOS = [];');
    const json = (path: string, value: unknown) => writeFileSync(path, JSON.stringify(value));
    json(join(root, 'contract/openapi.json'), openapi);
    json(join(root, 'contract/ws-messages.schema.json'), ws);
    json(join(root, 'contract/mcp-tools.json'), mcp);
    json(join(conf, 'baseline/index.json'), {});
    json(join(conf, 'baseline/01.json'), { http: [{ method: 'GET', path: '/api/health' }] });
    const registry = join(root, 'rust/crates/octipus-api/native-routes.json');
    json(registry, { groups: [], routes: [] });
    const run = (args: string[] = [], override?: string) => spawnSync(process.execPath, [fileURLToPath(import.meta.resolve('tsx/cli')), join(conf, 'src/coverage.ts'), ...args], {
      cwd: conf, encoding: 'utf8', timeout: 15000,
      env: { PATH: process.env.PATH, ...(override ? { CONFORMANCE_NATIVE_ROUTES: override } : {}) },
    });
    json(join(conf, 'coverage.json'), {});
    return { root, conf, registry, json, run };
  }

  it('exits 0 for no native groups and writes per-group totals', (t) => {
    const f = fixture(t);
    const result = f.run();
    assert.equal(result.status, 0, result.stderr);
    assert.deepEqual(JSON.parse(readFileSync(join(f.conf, 'coverage.json'), 'utf8')).groups, {
      health: { total: 1, covered: 1 }, notes: { total: 2, covered: 0 }, shared: { total: 1, covered: 0 },
    });
  });

  it('exits 1 for synthetic native group with uncovered operations; accepts covered group', (t) => {
    const f = fixture(t);
    f.json(f.registry, { groups: ['notes'], routes: [{ method: 'GET', path: '/notes/{id}', group: 'notes' }] });
    const result = f.run();
    assert.equal(result.status, 1, result.stderr);
    assert.match(result.stderr, /notes: uncovered GET \/notes\/\{id\}/);
    assert.match(result.stderr, /notes: uncovered DELETE \/notes\/\{id\}/);
    f.json(f.registry, { groups: ['health'], routes: [{ method: 'GET', path: '/health', group: 'health' }] });
    const covered = f.run();
    assert.equal(covered.status, 0, covered.stderr);
  });

  it('honors override and fails closed for unknown, missing or malformed registry', (t) => {
    const f = fixture(t);
    const override = join(f.root, 'override.json');
    f.json(override, { groups: ['unknown'], routes: [] });
    const unknown = f.run([], override);
    assert.equal(unknown.status, 1, unknown.stderr);
    assert.match(unknown.stderr, /unknown: not an OpenAPI tag/);
    const missing = f.run([], join(f.root, 'missing.json'));
    assert.equal(missing.status, 1, missing.stderr);
    assert.match(missing.stderr, /ENOENT/);
    writeFileSync(override, '{broken');
    const malformed = f.run([], override);
    assert.equal(malformed.status, 1, malformed.stderr);
    assert.match(malformed.stderr, /JSON|property name/i);
  });

  it('keeps ratchet report unchanged on loss and strict rejects non-native gaps', (t) => {
    const f = fixture(t);
    const report = join(f.conf, 'coverage.json');
    f.json(report, { http: { coveredItems: ['GET /notes/{id}'] } });
    const before = readFileSync(report, 'utf8');
    const lost = f.run();
    assert.equal(lost.status, 1, lost.stderr);
    assert.match(lost.stderr, /Coverage dropped/);
    assert.equal(readFileSync(report, 'utf8'), before);
    f.json(report, {});
    const strict = f.run(['--strict']);
    assert.equal(strict.status, 1, strict.stderr);
    assert.match(strict.stderr, /--strict: \d+ contract item\(s\) uncovered/);
  });

  it('enforces WS and MCP native groups through the CLI, independently of HTTP coverage', (t) => {
    const f = fixture(t);
    for (const [group, missing] of [['ws', 'ws:auth'], ['mcp:*', 'mcp:write'], ['mcp:writer', 'mcp:write']]) {
      f.json(f.registry, { groups: [group], routes: [] });
      const result = f.run();
      assert.equal(result.status, 1, result.stderr);
      assert.ok(result.stderr.includes(`${group}: uncovered ${missing}`), result.stderr);
    }
    f.json(join(f.conf, 'baseline/02.json'), {
      ws: [{ frames: [
        { dir: 'out', data: { type: 'auth' } }, { dir: 'out', data: { type: 'ping' } },
        { dir: 'in', data: { type: 'auth' } }, { dir: 'in', data: { type: 'pong' } },
      ] }],
      tests: [{ name: 'mcp:read' }, { name: 'mcp:write' }],
    });
    f.json(f.registry, { groups: ['ws', 'mcp:*', 'mcp:writer'], routes: [] });
    const covered = f.run();
    assert.equal(covered.status, 0, covered.stderr);
  });

  it('fails closed on empty contract sections, missing report or recording-free baseline', (t) => {
    const f = fixture(t);
    f.json(join(f.root, 'contract/openapi.json'), { paths: {} });
    const noHttp = f.run();
    assert.equal(noHttp.status, 1, noHttp.stderr);
    assert.match(noHttp.stderr, /contract has no items for: http/);
    f.json(join(f.root, 'contract/openapi.json'), openapi);
    f.json(join(f.root, 'contract/mcp-tools.json'), {});
    assert.match(f.run().stderr, /no items for: mcp/);
    f.json(join(f.root, 'contract/mcp-tools.json'), mcp);
    rmSync(join(f.conf, 'coverage.json'));
    const noReport = f.run();
    assert.equal(noReport.status, 1, noReport.stderr);
    assert.match(noReport.stderr, /coverage\.json is missing/);
    f.json(join(f.conf, 'coverage.json'), {});
    rmSync(join(f.conf, 'baseline/01.json'));
    const noRec = f.run();
    assert.equal(noRec.status, 1, noRec.stderr);
    assert.match(noRec.stderr, /has no recordings/);
  });
});
