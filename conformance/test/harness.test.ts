import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { describe, it } from 'node:test';
import { compareDirs, diff } from '../src/compare.ts';
import { computeCoverage, mcpToolNames, observedFrom, regressions, uncoveredHttp, wsCatalogue } from '../src/coverage.ts';
import { canonicalWsFrames, normalize, normalizeRow, RULES, runReplacements, sortRows } from '../src/normalize.ts';

const A = '3f2504e0-4f89-11d3-9a0c-0305e82c3301';
const B = '7c9e6679-7425-40de-944b-e07fc1f90ae7';

describe('normalize', () => {
  it('numbers uuids by first appearance, so references survive and fresh ids do not', () => {
    const run = (x: string, y: string) => normalize({ id: x, parent: y, again: x, path: `/sessions/${x}/messages` }, { ids: new Map(), replace: [] });
    assert.deepEqual(run(A, B), run(B, A));
    assert.deepEqual(run(A, B), { again: '<uuid:1>', id: '<uuid:1>', parent: '<uuid:2>', path: '/sessions/<uuid:1>/messages' });
    assert.notDeepEqual(run(A, B), run(A, A), 'a changed reference is still a difference');
  });

  it('masks secrets, clocks, durations, tokens; keeps the rest; sorts keys', () => {
    const out = normalize({
      token: 'abc', password: 'p', createdAt: '2026-11-24T10:00:00.000Z', expires: 1790000000000, latencyMs: 12, ok: true, count: 3,
      note: 'at 2026-11-24 10:00:00 by eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig_nature-x, hash 9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08',
      emptySecret: '',
    }, { ids: new Map(), replace: [] });
    assert.deepEqual(Object.keys(out as object), Object.keys(out as object).slice().sort());
    assert.deepEqual(out, {
      count: 3, createdAt: '<time>', emptySecret: '', expires: '<time>', latencyMs: '<num>', ok: true, password: '<redacted>', token: '<redacted>',
      note: 'at <ts> by <jwt>, hash <hex>',
    });
  });

  it('replaces literal run-specific strings (temp dirs, ports) and parses JSON-in-strings', () => {
    const out = normalize({ path: '/tmp/x-123/workspace/a', payload: `{"id":"${A}","url":"http://127.0.0.1:5555/api"}` }, { ids: new Map(), replace: [['/tmp/x-123', '<work>'], ['http://127.0.0.1:5555', '<backend>']] });
    assert.deepEqual(out, { path: '<work>/workspace/a', payload: { $json: { id: '<uuid:1>', url: '<backend>/api' } } });
  });

  it('DB rows: vectors digested to their length, uuids unnumbered, rows order-independent', () => {
    const vec = `[${Array.from({ length: 512 }, (_, i) => (i % 7) / 10).join(',')}]`;
    assert.deepEqual(normalizeRow('t', { id: A, embedding: vec }, { replace: [] }), { embedding: '<vector:512>', id: '<uuid>' });
    assert.deepEqual(sortRows([{ a: 2 }, { a: 1 }]), sortRows([{ a: 1 }, { a: 2 }]));
  });
});

describe('compare', () => {
  it('reports each differing path and nothing for equal values', () => {
    assert.deepEqual(diff({ a: [1, { b: 2 }] }, { a: [1, { b: 2 }] }), []);
    assert.deepEqual(diff({ a: [1, { b: 2 }], c: 1 }, { a: [1, { b: 3 }] }).map((d) => d.path), ['$.a[1].b', '$.c']);
  });

  it('compareDirs counts differing and missing recordings', () => {
    const root = mkdtempSync(join(tmpdir(), 'conf-cmp-'));
    for (const d of ['base', 'run']) mkdirSync(join(root, d));
    writeFileSync(join(root, 'base', '01-a.json'), '{"x":1}');
    writeFileSync(join(root, 'run', '01-a.json'), '{"x":1}');
    const lines: string[] = [];
    assert.equal(compareDirs(join(root, 'base'), join(root, 'run'), (l) => lines.push(l)), 0);
    writeFileSync(join(root, 'run', '01-a.json'), '{"x":2}');
    writeFileSync(join(root, 'run', '02-b.json'), '{}');
    writeFileSync(join(root, 'run', 'index.json'), '{"ignored":true}');
    assert.equal(compareDirs(join(root, 'base'), join(root, 'run'), (l) => lines.push(l)), 2);
    assert.ok(lines.some((l) => l.includes('$.x')));
  });
});

describe('coverage', () => {
  const openapi = { paths: { '/sessions/{id}/messages': { get: {}, delete: {} }, '/health': { get: {} }, '/vault': { post: {} } } };
  const ws = { 'x-messages': { clientToServer: { 'chat.send': {}, auth: {} }, serverToClient: { auth_ok: {}, 'chat.delivery': {} } } };
  const mcp = { groups: { a: ['octipus_list_x', 'octipus_y'] } };

  it('matches OpenAPI templates against recorded paths and covers lists', () => {
    const obs = { http: [{ method: 'GET', path: '/api/sessions/<uuid:1>/messages' }, { method: 'GET', path: '/api/health' }], wsOut: new Set<string>(), wsIn: new Set<string>(), covers: new Set(['POST /vault']) };
    assert.deepEqual(uncoveredHttp(openapi, obs), ['DELETE /sessions/{id}/messages']);
  });

  it('reads WS types by direction and MCP tool names from every document shape', () => {
    assert.deepEqual(wsCatalogue(ws), { clientToServer: ['auth', 'chat.send'], serverToClient: ['auth_ok', 'chat.delivery'] });
    assert.deepEqual(mcpToolNames([{ name: 'a' }]), ['a']);
    assert.deepEqual(mcpToolNames({ tools: [{ name: 'b' }] }), ['b']);
    assert.deepEqual(mcpToolNames(mcp), ['octipus_list_x', 'octipus_y']);
  });

  it('observes recordings: WS direction, mcp: test names; tolerates a missing directory', () => {
    assert.equal(observedFrom('/nonexistent/conformance').http.length, 0);
    const dir = mkdtempSync(join(tmpdir(), 'conf-cov-'));
    writeFileSync(join(dir, '01-a.json'), JSON.stringify({
      http: [{ method: 'GET', path: '/api/health?x=1' }],
      ws: [{ frames: [{ dir: 'out', data: { type: 'auth' } }, { dir: 'in', data: { type: 'auth_ok' } }, { dir: 'in', data: { type: 'chat.send' } }] }],
      tests: [{ name: 'mcp:octipus_list_x' }, { name: 'other' }],
    }));
    writeFileSync(join(dir, 'index.json'), '{"http":[{"method":"POST","path":"/vault"}]}');
    const obs = observedFrom(dir);
    const cov = computeCoverage(openapi, ws, mcp, obs);
    assert.deepEqual([cov.http.covered, cov.wsClientToServer.coveredItems, cov.wsServerToClient.coveredItems, cov.mcp.coveredItems], [1, ['auth'], ['auth_ok'], ['octipus_list_x']]);
    assert.equal(cov.wsClientToServer.uncovered.includes('chat.send'), true, 'a type seen in the wrong direction does not count');
  });

  it('ratchet: a previously covered item that is no longer covered is a regression; new coverage is not', () => {
    const obs = { http: [{ method: 'GET', path: '/api/health' }], wsOut: new Set<string>(), wsIn: new Set<string>(), covers: new Set<string>() };
    const before = computeCoverage(openapi, ws, mcp, obs);
    assert.deepEqual(regressions(before, before), []);
    const more = computeCoverage(openapi, ws, mcp, { ...obs, covers: new Set(['POST /vault', 'mcp:octipus_y']) });
    assert.deepEqual(regressions(before, more), []);
    assert.deepEqual(regressions(more, before), ['http: POST /vault', 'mcp: octipus_y']);
  });
});

describe('normalize: app-minted ids', () => {
  it('labels non-uuid ids under id keys, keeps names, and finds uuids glued to prefixes', () => {
    const ctx = { ids: new Map(), replace: [] as Array<[string, string]> };
    const out = normalize({ event: { id: 'cfab83dd658b5x' }, sourceEventId: 'cfab83dd658b5x', toolId: 'filesystem', channel_id: 'chat-55122d47', run: `run_${A}` }, ctx);
    // Keys are visited in sorted order, so channel_id is labelled first.
    assert.deepEqual(out, { channel_id: '<id:1>', event: { id: '<id:2>' }, run: 'run_<uuid:3>', sourceEventId: '<id:2>', toolId: 'filesystem' });
    assert.equal(normalize('Tue, 24 Nov 2026 10:04:51 GMT', ctx), '<http-date>');
    assert.deepEqual(normalize({ encryption_iv: 'h0Rty7be8eLNScvj' }, ctx), { encryption_iv: '<redacted>' });
  });

  it('truncated strings compare equal when only volatile digits before the cut differ', () => {
    const long = (ms: number) => `${'x'.repeat(100)} durationMs="${ms}" ${'y'.repeat(60)}`.slice(0, 150) + '…';
    const n = (v: string) => normalize(v, { ids: new Map(), replace: [] });
    assert.equal(n(long(51)), n(long(1234)));
  });
});

/**
 * One case per rule in RULES: what it masks, and a near-miss it must leave alone, so a real value change still
 * diffs. The last test fails when a rule is added without a case here.
 */
describe('normalize: every rule, positive and negative', () => {
  const n = (v: unknown) => normalize(v, { ids: new Map(), replace: [] });

  const PATTERN_CASES: Record<string, { masks: [string, string]; keeps: string }> = {
    uuid: { masks: [`x ${A}`, 'x <uuid:1>'], keeps: '3f2504e0-4f89-11d3-9a0c' },
    'cut-uuid': { masks: ['ref 3f2504e0-4f89-11d3…', 'ref <uuid-cut>…'], keeps: 'ref 3f2504e0 done' },
    'more-chars': { masks: ['abc… [856 more chars]', 'abc… [<n> more chars]'], keeps: 'abc [856 more chars]' },
    jwt: { masks: ['Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2ln', 'Bearer <jwt>'], keeps: 'eyJhbGciOiJIUzI1NiJ9 alone' },
    'http-date': { masks: ['Date: Tue, 24 Nov 2026 10:04:51 GMT', 'Date: <http-date>'], keeps: 'Tue, 24 Nov' },
    'long-date': { masks: ['Now: Tuesday, November 24, 2026 10:10 (UTC)', 'Now: <long-date>'], keeps: 'Tuesday, November' },
    'iso-ts': { masks: ['at 2026-11-24T10:00:00.123Z.', 'at <ts>.'], keeps: 'version 2026-11' },
    'epoch-ms': { masks: ['t=1790000000000', 't=<epoch>'], keeps: 't=179000000000' },
    'api-agent': { masks: ['agent api-mi3k2x9a', 'agent api-<time36>'], keeps: 'agent api-short' },
    'attr-duration': { masks: ['<R durationMs="51">', '<R durationMs="<num>">'], keeps: '<R count="51">' },
    hex: { masks: [`sha ${'ab'.repeat(16)}`, 'sha <hex>'], keeps: `sha ${'ab'.repeat(15)}` },
    'b64-secret': { masks: [`k ${'xY7'.repeat(15)}`, 'k <b64>'], keeps: `k ${'xy'.repeat(30)}` },
  };

  for (const [name, c] of Object.entries(PATTERN_CASES)) {
    it(`pattern ${name}`, () => {
      assert.equal(n(c.masks[0]), c.masks[1]);
      assert.equal(n(c.keeps), c.keeps, 'near-miss stays as is');
    });
  }

  it('every pattern in RULES has a case above', () => {
    assert.deepEqual(RULES.patterns.map((p) => p.name).sort(), Object.keys(PATTERN_CASES).sort());
  });

  it('redactKeys / keepKeys: secrets masked, token counts kept, other values diff', () => {
    assert.deepEqual(n({ apiKey: 'k1', refresh_token: 'r', inputTokens: 12, total_tokens: 3, name: 'k1' }), { apiKey: '<redacted>', inputTokens: 12, name: 'k1', refresh_token: '<redacted>', total_tokens: 3 });
    assert.notDeepEqual(n({ inputTokens: 12 }), n({ inputTokens: 13 }));
    // Objects under a secret-looking key are walked, not swallowed.
    assert.deepEqual(n({ tokenInfo: { scope: 'a' } }), { tokenInfo: { scope: 'a' } });
  });

  it('timeKeys: clocks masked; booleans and objects under such keys are not', () => {
    assert.deepEqual(n({ updatedAt: 1, started: '2026-01-01', completed: true }), { completed: true, started: '<time>', updatedAt: '<time>' });
    assert.notDeepEqual(n({ completed: true }), n({ completed: false }));
  });

  it('durationKeys: numbers only', () => {
    assert.deepEqual(n({ latencyMs: 5, duration: '5s', count: 5 }), { count: 5, duration: '5s', latencyMs: '<num>' });
    assert.notDeepEqual(n({ count: 5 }), n({ count: 6 }));
  });

  it('idKeys / idValue: minted ids numbered, names and short values kept', () => {
    const out = n({ id: 'evt0a1b2c3d', toolId: 'filesystem', agentId: 'a1' });
    assert.deepEqual(out, { agentId: 'a1', id: '<id:1>', toolId: 'filesystem' });
    assert.notDeepEqual(n({ toolId: 'filesystem' }), n({ toolId: 'shell' }));
  });

  it('truncatedTail: only long truncated strings are cut; a change early in the text still diffs', () => {
    const t = (head: string) => `${head}${'z'.repeat(120)}…`;
    assert.notEqual(n(t('alpha ')), n(t('omega ')));
    assert.equal(n('short…'), 'short…');
  });

  it('vector: pgvector literals reduced to their length; short arrays kept', () => {
    assert.deepEqual(normalizeRow('t', { e: `[${Array(9).fill(0.5).join(',')}]`, s: '[1,2,3]' }, { replace: [] }), { e: '<vector:9>', s: { $json: [1, 2, 3] } });
    assert.notDeepEqual(normalizeRow('t', { e: `[${Array(9).fill(0.5).join(',')}]` }, { replace: [] }), normalizeRow('t', { e: `[${Array(10).fill(0.5).join(',')}]` }, { replace: [] }));
  });

  it('excludeColumns: only the listed column of the listed table', () => {
    assert.deepEqual(normalizeRow('agent_events', { id: 7, type: 'x' }, { replace: [] }), { type: 'x' });
    assert.deepEqual(normalizeRow('other', { id: 7 }, { replace: [] }), { id: 7 });
  });

  it('racyPaths: columns and json paths dropped only once a concurrent scenario has run', () => {
    assert.deepEqual(normalizeRow('vault', { access_count: '46', name: 'k' }, { replace: [], afterConcurrent: true }), { name: 'k' });
    assert.deepEqual(normalizeRow('sessions', { context: { currentTopic: 'data', mode: 'x' } }, { replace: [], afterConcurrent: true }), { context: { mode: 'x' } });
    assert.deepEqual(normalizeRow('sessions', { context: null }, { replace: [], afterConcurrent: true }), { context: null });
    assert.notDeepEqual(normalizeRow('vault', { access_count: '46' }, { replace: [] }), normalizeRow('vault', { access_count: '44' }, { replace: [] }), 'sequential runs still compare it');
  });

  it('truncatedTail on multi-line text: the partial last line is dropped, a change in a complete line still diffs', () => {
    const t = (dur: string, head = 'line one') => `${head}\n<R durationMs="${dur}">\n${'q'.repeat(200)}…`;
    assert.equal(n(t('5')), n(t('12345')));
    assert.match(String(n(t('5'))), /<R durationMs="<num>">\n<…truncated>$/);
    assert.notEqual(n(t('5')), n(t('5', 'line two')));
  });

  it('dropGatewayEvents: only the listed event types inside gateway `event` frames', () => {
    const ev = (type: string) => ({ dir: 'in', data: { type: 'event', event: { type } } });
    assert.deepEqual(canonicalWsFrames([ev('session.stats'), ev('chat.response')]), [ev('chat.response')]);
    assert.deepEqual(canonicalWsFrames([{ dir: 'in', data: { type: 'session.stats' } }]), [{ dir: 'in', data: { type: 'session.stats' } }]);
  });

  it('excludeTables and dropStatuses are fixed lists', () => {
    assert.deepEqual(RULES.excludeTables, ['__drizzle_migrations', 'kv_queue', 'kv_store', 'rate_limits']);
    assert.deepEqual(RULES.dropStatuses, [429]);
  });

  it('dropWsTypes + canonicalWsFrames: heartbeats dropped, groups sorted, order within a type kept', () => {
    const f = (dir: string, type: string, i: number) => ({ dir, data: { type, i } });
    const frames = [f('in', 'event', 1), f('in', 'ping', 0), f('out', 'chat.send', 0), f('in', 'ack', 0), f('in', 'event', 2)];
    assert.deepEqual(canonicalWsFrames(frames), [f('in', 'ack', 0), f('in', 'event', 1), f('in', 'event', 2), f('out', 'chat.send', 0)]);
    const swapped = [f('in', 'event', 2), f('in', 'event', 1)];
    assert.notDeepEqual(canonicalWsFrames(swapped), canonicalWsFrames([f('in', 'event', 1), f('in', 'event', 2)]), 'reordered events of one type still diff');
  });

  it('runReplacements: run-specific literals, origin before host', () => {
    const replace = runReplacements({ work: '/tmp/w', repo: '/src/octi', providerUrl: 'http://127.0.0.1:1', backendOrigin: 'http://127.0.0.1:2', port: 2, dbUrl: 'postgres://u@h:3/d' });
    assert.deepEqual(normalize({ a: '/tmp/w/x', r: '/src/octi/mcp-server/dist/index.js', b: 'http://127.0.0.1:2/api', c: 'ws://127.0.0.1:2/g', d: 'http://127.0.0.1:1/v1' }, { ids: new Map(), replace }), { a: '<work>/x', r: '<repo>/mcp-server/dist/index.js', b: '<backend>/api', c: 'ws://<backend-host>/g', d: '<provider>/v1' });
  });
});
