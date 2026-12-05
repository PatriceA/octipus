import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { describe, it } from 'node:test';
import { diff } from '../src/compare.ts';
import { type Coverage, nativeGateFailures } from '../src/coverage.ts';

type Row = Record<string, unknown>;
interface Http {
  method: string;
  path: string;
  request: Row | null;
  response: Row;
  status: number;
}
interface Recording {
  crash: unknown;
  scenario: string;
  tests: { name: string; passed: boolean; error: unknown }[];
  http: Http[];
}

// Every test owns its parsed recording; mutation probes cannot change fixtures
// used by another test. Live endpoint behavior remains the compare gate's job.
function recording(): Recording {
  return JSON.parse(readFileSync(new URL('../baseline/45-mcp-native.json', import.meta.url), 'utf8')) as Recording;
}

function row(value: unknown): Row {
  assert.ok(value && typeof value === 'object' && !Array.isArray(value));
  return value as Row;
}

function operation(h: Http): string {
  return `${h.method} ${h.path.replace(/\/servers\/[^/]+/, '/servers/{id}').replace(/\/tools\/[^/]+\/exposure$/, '/tools/{tool}/exposure').replace(/\/circuit\/[^/]+\/reset$/, '/circuit/{serverId}/reset')}`;
}

function find(http: Http[], predicate: (h: Http) => boolean): Http {
  const found = http.find(predicate);
  assert.ok(found, 'required MCP exchange missing');
  return found;
}

describe('QA: Node MCP recording contract', () => {
  it('passes the prospective mcp group gate and fails closed for each missing operation', () => {
    const read = (path: string) => JSON.parse(readFileSync(new URL(path, import.meta.url), 'utf8'));
    const openapi = read('../../contract/openapi.json');
    const mcp = read('../../contract/mcp-tools.json');
    const cov = read('../coverage.json') as Coverage;
    // Prospective registry only: the recorded Park decision leaves disk's
    // native registry and route ownership untouched.
    const registry = { groups: ['mcp'], routes: [] };
    assert.deepEqual(nativeGateFailures(openapi, mcp, cov, registry), []);
    const ops = cov.http.coveredItems.filter((op) => op.includes(' /api/mcp/'));
    assert.equal(ops.length, 15);
    for (const op of ops) {
      const missing = structuredClone(cov);
      missing.http.covered--;
      missing.http.coveredItems = missing.http.coveredItems.filter((x) => x !== op);
      missing.http.uncovered.push(op);
      assert.deepEqual(nativeGateFailures(openapi, mcp, missing, registry), [`mcp: uncovered ${op}`]);
    }
  });

  it('records all 15 operations with successful assertions and both access refusals', () => {
    const b = recording();
    const contract = JSON.parse(readFileSync(new URL('../../contract/openapi.json', import.meta.url), 'utf8')) as {
      paths: Record<string, Record<string, { tags?: string[] }>>;
    };
    const expected = Object.entries(contract.paths).flatMap(([path, methods]) =>
      Object.entries(methods).filter(([, spec]) => spec.tags?.includes('mcp')).map(([method]) => `${method.toUpperCase()} ${path}`));
    assert.equal(expected.length, 15);
    assert.deepEqual([...new Set(b.http.map(operation))].sort(), expected.sort());
    for (const op of expected) {
      const responses = b.http.filter((h) => operation(h) === op);
      assert.ok(responses.some((h) => h.status === 401 && h.response.error === 'Authentication required'), op);
      assert.ok(responses.some((h) => h.status === 403 && h.response.error === 'Admin access required'), op);
      assert.ok(responses.some((h) => h.status === 200), op);
    }
    assert.equal(b.scenario, 'mcp-native');
    assert.equal(b.crash, null);
    assert.equal(b.tests.length, 93);
    assert.deepEqual(b.tests.filter((t) => !t.passed || t.error !== null), []);
  });

  it('pins invalid types and numeric/string boundaries separately from exposure refusals', () => {
    const b = recording();
    const adds = b.http.filter((h) => h.method === 'POST' && h.path === '/api/mcp/servers' && h.status !== 401 && h.status !== 403);
    // Recording normalization erases timeout values and hex-only strings. Pin
    // their scenario labels too; the live compare reruns the original inputs.
    for (const name of ['POST /mcp/servers with a zero timeout is 422', 'POST /mcp/servers with too long a description is 422']) {
      assert.ok(b.tests.some((t) => t.name === name && t.passed));
    }
    for (const predicate of [
      (h: Http) => !h.request?.name,
      (h: Http) => Array.isArray(h.request?.args) && h.request.args[0] === 1,
      (h: Http) => h.request?.requestTimeoutMs === '<num>',
      (h: Http) => h.request?.description === '<hex>',
    ]) assert.equal(find(adds, predicate).status, 422);
    assert.equal(find(adds, (h) => h.request?.exposure === 'loud').status, 400);
    assert.equal(find(adds, (h) => row(h.request?.toolExposure ?? {}).echo === 'loud').status, 400);
    const toggles = recording().http.filter((h) => h.method === 'POST' && h.path.endsWith('/toggle'));
    assert.equal(find(toggles, (h) => h.request !== null && Object.keys(h.request).length === 0).status, 422);
  });

  it('protects revision conflicts, strict editor schema and authorization redaction', () => {
    const http = recording().http;
    const writes = http.filter((h) => h.method === 'PUT' && h.path.endsWith('/config') && h.status !== 401 && h.status !== 403);
    for (const [predicate, status, error] of [
      [(h: Http) => h.request?.label === 'y', 400, 'Invalid server configuration'],
      [(h: Http) => h.request?.revision === undefined, 400, 'Invalid server configuration'],
      [(h: Http) => h.request?.revision === 'stale', 409, 'Server changed. Close and reopen the editor to reload its configuration.'],
      [(h: Http) => h.request?.sseUrl === 'ftp://x', 400, 'Server URLs must use HTTP or HTTPS'],
      [(h: Http) => h.request?.transport === 'stdio', 400, 'A command or executable path is required'],
    ] as const) {
      const h = find(writes, predicate);
      assert.equal(h.status, status);
      assert.deepEqual(h.response, { error });
    }
    const configs = http.filter((h) => h.method === 'GET' && h.path === '/api/mcp/servers/conformance-off/config' && h.status === 200).map((h) => row(h.response.server));
    assert.equal(configs.length, 3);
    assert.deepEqual(configs.map((s) => s.hasAuthorization), [true, true, false]);
    assert.deepEqual(configs.map((s) => s.envNames), [[], ['A'], ['A']]);
    assert.deepEqual(configs.map((s) => s.name), ['Conformance Off', 'Conformance Off 2', 'Conformance Off 2']);
    for (const server of configs) {
      assert.equal('headers' in server, false);
      assert.equal('authorization' in server, false);
      assert.equal('env' in server, false);
    }
    const patch = find(writes, (h) => h.request?.cwd === '');
    assert.deepEqual(patch.request?.envPatch, { A: '1', B: null });
    assert.deepEqual(patch.response, { success: true });
  });

  it('preserves missing-server response quirks and idempotent deletion', () => {
    const http = recording().http.filter((h) => h.path.includes('conformance-unknown') && h.status !== 401 && h.status !== 403);
    for (const suffix of ['/toggle', '/connect', '/tools']) {
      const h = find(http, (h) => h.path.endsWith(suffix));
      assert.equal(h.status, 200);
      assert.deepEqual(h.response, { error: suffix === '/tools' ? 'Server not connected' : 'Server not found' });
    }
    assert.equal(find(http, (h) => h.method === 'GET' && h.path.endsWith('/config')).status, 404);
    assert.deepEqual(find(http, (h) => h.method === 'DELETE').response, { deleted: false });
    assert.deepEqual(find(http, (h) => h.path.endsWith('/disconnect')).response, { success: true });
    assert.equal(find(http, (h) => h.path.endsWith('/reset')).response.reset, true);
  });

  it('records disconnect/reconnect, tool override removal and final server cleanup', () => {
    const http = recording().http;
    const lists = http.filter((h) => h.method === 'GET' && h.path === '/api/mcp/tools' && h.status === 200);
    assert.ok(lists.some((h) => Array.isArray(h.response.tools) && h.response.tools.length === 0));
    const tools = http.filter((h) => h.method === 'GET' && h.path === '/api/mcp/servers/conformance-fixture/tools' && h.status === 200 && Array.isArray(h.response.tools));
    assert.ok(tools.length >= 2);
    const final = tools.at(-1);
    assert.ok(final);
    assert.deepEqual((final.response.tools as Row[]).map((t) => [t.name, t.exposure]), [['echo', 'deferred'], ['add', 'hidden']]);
    assert.deepEqual(final.response.prompts, [{ description: 'Greet', name: 'greet' }]);
    const reset = find(http, (h) => h.path === '/api/mcp/circuit/conformance-fixture/reset' && h.status === 200);
    assert.equal(row(reset.response.state).failureCount, 0);
    assert.equal(row(reset.response.state).state, 'closed');
    assert.deepEqual(http.at(-1)?.response, { servers: [] });
    assert.deepEqual(http.filter((h) => h.method === 'DELETE' && h.status === 200).map((h) => h.response.deleted), [true, true, false]);
  });

  it('runs real fixture protocol with notification, zero id, blank lines and unknown method', () => {
    const config = find(recording().http, (h) => h.method === 'GET' && h.path.endsWith('/conformance-fixture/config') && h.status === 200);
    const server = row(config.response.server);
    const args = server.args as string[];
    assert.equal(server.command, 'node');
    assert.equal(args[0], '-e');
    const methods = ['initialize', 'tools/list', 'resources/list', 'resources/templates/list', 'prompts/list', 'unknown'];
    const input = '\n  \n' + JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized' }) + '\n' + methods.map((method, id) => JSON.stringify({ jsonrpc: '2.0', id, method, params: { protocolVersion: '2025-03-26' } })).join('\n') + '\n';
    const child = spawnSync(process.execPath, args, { input, encoding: 'utf8', timeout: 5000 });
    assert.ifError(child.error);
    assert.equal(child.status, 0, child.stderr);
    const replies = child.stdout.trim().split('\n').map((line) => JSON.parse(line) as Row);
    assert.deepEqual(replies.map((r) => r.id), [0, 1, 2, 3, 4, 5]);
    assert.equal(row(replies[0].result).protocolVersion, '2025-03-26');
    assert.deepEqual((row(replies[1].result).tools as Row[]).map((t) => t.name), ['echo', 'add']);
    assert.deepEqual(row(replies[2].result).resources, [{ uri: 'fixture://readme', name: 'readme', mimeType: 'text/plain' }]);
    assert.deepEqual(row(replies[3].result).resourceTemplates, []);
    assert.deepEqual(row(replies[4].result).prompts, [{ name: 'greet', description: 'Greet' }]);
    assert.deepEqual(replies[5].error, { code: -32601, message: 'Method not found' });
  });

  it('detects response regressions and benchmarks isolated recording comparisons', (t) => {
    const baseline = recording().http;
    const original = JSON.stringify(baseline);
    const start = performance.now();
    for (let i = 0; i < 100; i++) {
      const actual = structuredClone(baseline);
      assert.deepEqual(diff(baseline, actual), []);
      const missing = find(actual, (h) => h.path.endsWith('/conformance-unknown/connect'));
      missing.status = 404;
      missing.response = { error: 'Changed' };
      const paths = diff(baseline, actual).map((d) => d.path);
      assert.ok(paths.some((p) => p.endsWith('.status')));
      assert.ok(paths.some((p) => p.endsWith('.response.error')));
    }
    assert.equal(JSON.stringify(baseline), original);
    t.diagnostic(`100 isolated MCP recording comparisons: ${(performance.now() - start).toFixed(2)} ms (observational; no timing threshold)`);
  });
});
