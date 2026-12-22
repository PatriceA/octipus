import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { describe, it } from 'node:test';
import { compareDirs, diff } from '../src/compare.ts';
import { computeCoverage, groupCoverage, mcpToolNames, nativeGateFailures, observedFrom, regressions, uncoveredHttp, wsCatalogue } from '../src/coverage.ts';
import { canonicalWsFrames, normalize, normalizeRow, normalizeTables, RULES, runReplacements, sortRows, sortUnorderedArrays } from '../src/normalize.ts';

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

  it('DB rows: vectors digested, uuids masked without an id map, rows order-independent', () => {
    const vec = `[${Array.from({ length: 512 }, (_, i) => (i % 7) / 10).join(',')}]`;
    const row = normalizeRow('t', { id: A, embedding: vec }, { replace: [] }) as { embedding: string; id: string };
    assert.equal(row.id, '<uuid>');
    assert.match(row.embedding, /^<vector:512:[0-9a-f]{12}>$/);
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

  it('compareDirs folds the 07-agents run snapshot race and nothing else (02f7a4ac)', () => {
    const root = mkdtempSync(join(tmpdir(), 'conf-race-'));
    for (const d of ['base', 'run']) mkdirSync(join(root, d));
    const snap = (status: string, extra: Record<string, unknown> = {}) =>
      JSON.stringify({ http: [{ method: 'GET', path: '/api/agents/<hex>', status: 200, response: { id: '<hex>', status, totalTokens: status === 'running' ? 0 : 125, ...extra } }] });
    const cmp = (file: string, base: string, run: string) => {
      writeFileSync(join(root, 'base', file), base);
      writeFileSync(join(root, 'run', file), run);
      return compareDirs(join(root, 'base'), join(root, 'run'), () => {}, 40, [file]);
    };
    assert.equal(cmp('07-agents.json', snap('running'), snap('completed', { completedAt: '<time>' })), 0);
    assert.equal(cmp('07-agents.json', snap('running'), snap('failed')), 1, 'a failed run still diffs');
    assert.equal(cmp('07-agents.json', snap('running'), snap('completed', { model: 'other' })), 1, 'other fields still diff');
    assert.equal(cmp('08-tools.json', snap('running'), snap('completed')), 1, 'only 07-agents is masked');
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

  it('matches a recorded path with a malformed escape raw instead of throwing', () => {
    const obs = { http: [{ method: 'DELETE', path: '/api/sessions/abc%3/messages' }], wsOut: new Set<string>(), wsIn: new Set<string>(), covers: new Set<string>() };
    assert.ok(!uncoveredHttp(openapi, obs).includes('DELETE /sessions/{id}/messages'));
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

  it('native-group gate: fails on uncovered ops, unknown groups and foreign routes of a native group; per-tag numbers', () => {
    const tagged = { paths: { '/sessions/{id}': { get: { tags: ['sessions'] }, delete: { tags: ['sessions'] } }, '/health': { get: { tags: ['health'] } } } };
    const obs = { http: [{ method: 'GET', path: '/api/sessions/<uuid:1>' }, { method: 'GET', path: '/api/health' }], wsOut: new Set(['auth']), wsIn: new Set(['auth_ok']), covers: new Set(['mcp:octipus_y']) };
    const cov = computeCoverage(tagged, ws, mcp, obs);
    type NativeRoutes = Array<{ method: string; path: string; group: string | null }>;
    const gate = (groups: string[], routes: NativeRoutes = []) => nativeGateFailures(tagged, mcp, cov, { groups, routes });
    assert.deepEqual(gate([], [{ method: 'GET', path: '/metrics', group: null }]), [], 'no native group: ratchet only');
    assert.deepEqual(gate([], [{ method: 'GET', path: '/health', group: null }]), ['null: native route GET /health is not an operation of this tag (contract tags: health)']);
    assert.deepEqual(gate(['health'], [{ method: 'GET', path: '/health', group: 'health' }]), []);
    assert.deepEqual(gate(['sessions']), ['sessions: uncovered DELETE /sessions/{id}']);
    assert.deepEqual(gate(['nope']), ['nope: not an OpenAPI tag, ws, mcp:* or mcp:<group> of the contract']);
    assert.deepEqual(gate(['mcp:a']), ['mcp:a: uncovered mcp:octipus_list_x']);
    assert.deepEqual(gate(['ws']), ['ws: uncovered ws:chat.send', 'ws: uncovered ws:chat.delivery']);
    assert.deepEqual(gate(['health'], [{ method: 'POST', path: '/health', group: 'health' }]), ['health: native route POST /health is not an operation of this tag']);
    assert.deepEqual(groupCoverage(tagged, cov), { health: { total: 1, covered: 1 }, sessions: { total: 2, covered: 1 } });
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

  it('labels a webchat channel id whose random hex has no digit', () => {
    const ctx = { ids: new Map(), replace: [] as Array<[string, string]> };
    assert.deepEqual(normalize({ channel_id: 'chat-abcdefab', other_id: 'chat-abcdefa' }, ctx), { channel_id: '<id:1>', other_id: 'chat-abcdefa' });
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
    'trajectory-date': { masks: ['<work>/workspace/trajectories/2026-11-25.jsonl', '<work>/workspace/trajectories/<date>.jsonl'], keeps: 'daily/2026-11-25.jsonl' },
    'epoch-ms': { masks: ['t=1790000000000', 't=<epoch>'], keeps: 't=179000000000' },
    'api-agent': { masks: ['agent api-mi3k2x9a', 'agent api-<time36>'], keeps: 'agent api-short' },
    'mcp-channel': { masks: ['channel mcp-mwvnflca', 'channel mcp-<time36>'], keeps: 'channel mcp-short' },
    'capture-time': { masks: ['## Tasks\n- 04:52 milk', '## Tasks\n- <hh:mm> milk'], keeps: 'at - 04:52 milk' },
    'archived-aside': { masks: ['daily/2026-03-06-archived-mwwkg6aa', 'daily/2026-03-06-archived-<time36>'], keeps: 'daily/2026-03-06-archived-old' },
    'space-slug': { masks: ['slug space-5d34f342f341', 'slug space-<hex12>'], keeps: 'slug space-5d34f342f34' },
    'script-nonce': { masks: ['<script nonce="1PmRZ5lBE4g+SH3N6FElrA==">', '<script nonce="<nonce>">'], keeps: '<meta nonce="1PmRZ5lBE4g+SH3N6FElrA==">' },
    'api-token-prefix': { masks: ['prefix octi_3eB57du', 'prefix octi_<prefix7>'], keeps: 'prefix octi_3eB57du9' },
    'todo-anchor': { masks: ['- [ ] draft ^todo-tk2dduga', '- [ ] draft ^todo-<anchor:1>'], keeps: '- [ ] draft ^todo-…' },
    'latency-ms': { masks: ['Cached: no | Latency: 47ms', 'Cached: no | Latency: <num>ms'], keeps: 'Latency: 47s' },
    'attr-duration': { masks: ['<R durationMs="51">', '<R durationMs="<num>">'], keeps: '<R count="51">' },
    'knowledge-list-sql': {
      masks: ['Failed to list knowledge entries: Failed query: SELECT count(*)\nparams: x', 'Failed to list knowledge entries: Failed query: <racing sql>'],
      keeps: 'Failed to list notes: Failed query: SELECT 1',
    },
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

  it('anchorKeys: to-do anchors numbered, other values under the key kept', () => {
    assert.deepEqual(n({ anchor: 'tk2dduga', noteAnchor: 'h3jq42nf', line: 'tk2dduga' }), { anchor: '<anchor:1>', line: 'tk2dduga', noteAnchor: '<anchor:2>' });
    assert.deepEqual(n({ anchor: 'Not-An-Anchor' }), { anchor: 'Not-An-Anchor' });
  });

  it('anchorKeys + todo-anchor: a to-do pointing at the wrong line diffs', () => {
    const body = '- [ ] a ^todo-aaaaaaaa\n- [ ] b ^todo-bbbbbbbb';
    const todos = (first: string) => n({ body, todos: [{ anchor: first }, { anchor: first === 'aaaaaaaa' ? 'bbbbbbbb' : 'aaaaaaaa' }] });
    assert.deepEqual(todos('aaaaaaaa'), { body: '- [ ] a ^todo-<anchor:1>\n- [ ] b ^todo-<anchor:2>', todos: [{ anchor: '<anchor:1>' }, { anchor: '<anchor:2>' }] });
    assert.notDeepEqual(todos('aaaaaaaa'), todos('bbbbbbbb'));
    // Fresh random anchors in the same relation still compare equal.
    assert.deepEqual(n({ body: '^todo-cccccccc', anchor: 'cccccccc' }), n({ body: '^todo-dddddddd', anchor: 'dddddddd' }));
  });

  it('anchors in DB snapshots keep cross-table identity', () => {
    const snap = (a: string, b: string) => normalizeTables({ todos: [{ anchor: a }], notes: [{ body: `x ^todo-${b}` }] }, { replace: [] }).tables;
    assert.deepEqual(snap('eeeeeeee', 'eeeeeeee'), snap('ffffffff', 'ffffffff'));
    assert.notDeepEqual(snap('eeeeeeee', 'eeeeeeee'), snap('eeeeeeee', 'gggggggg'));
  });

  it('clockOrderKeys: clock-derived orders masked, explicit orders diff', () => {
    const now = Date.now();
    assert.deepEqual(n({ sortOrder: -now - 0.656, sort_order: -now + 60_000 }), { sortOrder: '<time>', sort_order: '<time>' });
    // Explicit orders of clock magnitude are behaviour too (sent via POST/PATCH /tasks sortOrder).
    assert.notDeepEqual(n({ sortOrder: 1e12 }), n({ sortOrder: 2e12 }));
    assert.notDeepEqual(n({ sort_order: -1e12 }), n({ sort_order: -2e12 }));
    assert.notDeepEqual(n({ sortOrder: now }), n({ sortOrder: now + 1 }));
    assert.notDeepEqual(n({ sortOrder: -now - 3 * 86_400_000 }), n({ sortOrder: -now - 4 * 86_400_000 }));
    assert.deepEqual(n({ sortOrder: 5e15 }), { sortOrder: 5e15 });
    assert.notDeepEqual(n({ sortOrder: 1 }), n({ sortOrder: 2 }));
    assert.notDeepEqual(n({ sort_order: -1.5 }), n({ sort_order: 3 }));
    assert.deepEqual(n({ sortOrder: 3 }), { sortOrder: 3 });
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

  it('vector: pgvector literals reduced to dimension + content digest; short arrays kept', () => {
    const v = (x: number, len = 9) => normalizeRow('t', { e: `[${Array(len).fill(0.5).with(3, x).join(',')}]` }, { replace: [] }) as { e: string };
    assert.match(v(0.5).e, /^<vector:9:[0-9a-f]{12}>$/);
    assert.deepEqual(v(0.5), v(0.5), 'same content, same digest');
    assert.notDeepEqual(v(0.5), v(0.25), 'a changed component still diffs');
    assert.notDeepEqual(v(0.5), v(0.5, 10));
    assert.deepEqual(normalizeRow('t', { s: '[1,2,3]' }, { replace: [] }), { s: { $json: [1, 2, 3] } });
  });

  describe('normalizeTables: DB ids numbered canonically across tables', () => {
    const S1 = A;
    const S2 = B;
    const M1 = '11111111-1111-4111-8111-111111111111';
    const M2 = '22222222-2222-4222-8222-222222222222';
    const db = (s1: string, s2: string, m1: string, m2: string, owner2 = s2) => ({
      sessions: [{ id: s1, title: 'alpha' }, { id: s2, title: 'beta' }],
      messages: [{ id: m1, session_id: s1, text: 'hi' }, { id: m2, session_id: owner2, text: 'yo' }],
    });
    const norm = (raw: Record<string, Array<Record<string, unknown>>>, known?: Map<string, string>) => normalizeTables(raw, { replace: [] }, known);

    it('labels are independent of id values and row order', () => {
      const a = norm(db(S1, S2, M1, M2));
      const b = norm({ sessions: db(M2, M1, S2, S1).sessions.reverse(), messages: db(M2, M1, S2, S1).messages.reverse() });
      assert.deepEqual(a.tables, b.tables);
      assert.ok(JSON.stringify(a.tables).includes('<uuid:'), 'ids are numbered, not masked');
    });

    it('a reference moved to another row still diffs (negative)', () => {
      assert.notDeepEqual(norm(db(S1, S2, M1, M2)).tables, norm(db(S1, S2, M1, M2, S1)).tables);
    });

    it('a reference to an unknown id still diffs (negative)', () => {
      assert.notDeepEqual(norm(db(S1, S2, M1, M2)).tables, norm(db(S1, S2, M1, M2, M1)).tables);
    });

    it('symmetric rows that differ only by id compare equal in either order', () => {
      const raw = (x: string, y: string) => ({ t: [{ id: x, v: 1 }, { id: y, v: 1 }], r: [{ ref: x, n: 'a' }, { ref: y, n: 'b' }] });
      assert.deepEqual(norm(raw(S1, S2)).tables, norm(raw(S2, S1)).tables);
    });

    it('symmetric ids tied across several row classes are numbered the same in every row order (audit_log swap)', () => {
      // Two deleted notes X, Y each leave a 200 and a 404 audit row; X and Y get the same colour. Numbering tied rows
      // per class in physical order paired X's 200 row with Y's 404 row in one order and not in another.
      const X = '33333333-3333-4333-8333-333333333333';
      const Y = '44444444-4444-4444-8444-444444444444';
      const row = (note: string, status: number, id: string) => ({ id, path: `/api/notes/${note}`, status });
      const rows = [row(X, 200, M1), row(Y, 200, M2), row(X, 404, S1), row(Y, 404, S2)];
      const permutations = (xs: typeof rows): Array<typeof rows> => (xs.length <= 1 ? [xs] : xs.flatMap((x, i) => permutations([...xs.slice(0, i), ...xs.slice(i + 1)]).map((p) => [x, ...p])));
      const outputs = new Set(permutations(rows).map((p) => JSON.stringify(norm({ audit_log: p }).tables)));
      assert.equal(outputs.size, 1, [...outputs].join('\n'));
    });

    it('labels of earlier snapshots are kept, new ids continue the numbering', () => {
      const first = norm({ sessions: [{ id: S1, title: 'alpha' }], messages: [] });
      const second = norm(db(S1, S2, M1, M2), first.ids);
      assert.equal(second.ids.get(S1), first.ids.get(S1));
      assert.deepEqual(second.tables.sessions.find((r) => (r as { title: string }).title === 'alpha'), first.tables.sessions[0]);
      assert.equal(second.ids.size, 4);
    });
  });

  it('unorderedArrays: only listed response arrays are sorted, nested and other arrays keep their order', () => {
    const nodes = [{ n: 2, tags: ['b', 'a'] }, { n: 1, tags: [] }];
    const [swarm, other] = sortUnorderedArrays([
      { method: 'GET', path: '/api/swarm/nodes?rootSessionId=<uuid>', response: { nodes } },
      { method: 'GET', path: '/api/topics', response: { nodes } },
    ]);
    assert.deepEqual(swarm.response, { nodes: [{ n: 1, tags: [] }, { n: 2, tags: ['b', 'a'] }] });
    assert.deepEqual(other.response, { nodes }, 'unlisted path keeps its order (negative)');
    const [post] = sortUnorderedArrays([{ method: 'POST', path: '/api/swarm/nodes?x', response: { nodes } }]);
    assert.deepEqual(post.response, { nodes }, 'unlisted method keeps its order (negative)');
    const [err] = sortUnorderedArrays([{ method: 'GET', path: '/api/swarm/nodes?x', response: { error: 'x' } }]);
    assert.deepEqual(err.response, { error: 'x' });
  });

  it('unorderedArrays: the vault list (heap order) is sorted in sequential scenarios too, swarm nodes only when concurrent', () => {
    const a = { id: '<uuid:1>', name: 'conf_vault_a' };
    const b = { id: '<uuid:2>', name: 'conf_vault_b' };
    const nodes = [{ n: 2 }, { n: 1 }];
    const list = (credentials: unknown[]) => sortUnorderedArrays([
      { method: 'GET', path: '/api/vault', response: { credentials } },
      { method: 'GET', path: '/api/vault?workspaceId=<uuid:3>', response: { credentials } },
      { method: 'GET', path: '/api/swarm/nodes?rootSessionId=<uuid>', response: { nodes } },
      { method: 'GET', path: '/api/vaults', response: { credentials } },
    ], false);
    const [ba, baWs, swarm, other] = list([b, a]);
    assert.deepEqual(ba, list([a, b])[0], 'b before a (the i51 flake) compares equal to a before b');
    assert.deepEqual(ba.response, { credentials: [a, b] });
    assert.deepEqual(baWs.response, { credentials: [a, b] });
    assert.deepEqual(swarm.response, { nodes }, 'a concurrent-only rule keeps its order in a sequential scenario (negative)');
    assert.deepEqual(other.response, { credentials: [b, a] }, 'another path keeps its order (negative)');
  });

  it('excludeColumns: only the listed column of the listed table', () => {
    assert.deepEqual(normalizeRow('agent_events', { id: 7, type: 'x' }, { replace: [] }), { type: 'x' });
    assert.deepEqual(normalizeRow('other', { id: 7 }, { replace: [] }), { id: 7 });
    assert.deepEqual(normalizeRow('companion_events', { consumed_at: null, seq: 1 }, { replace: [] }), { seq: 1 });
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

  it('asyncGatewayEvents: swarm.narration racing agent events compares equal, order within narration kept', () => {
    const ev = (type: string, i = 0) => ({ dir: 'in', data: { type: 'event', event: { type, i } } });
    // 28-expert-registry-parity: the spawn narration published before or after the agent loop's first events.
    const usual = [ev('swarm.node_spawned'), ev('agent.spawned'), ev('swarm.narration', 1), ev('agent.event'), ev('agent.iteration'), ev('swarm.narration', 2)];
    const raced = [ev('swarm.node_spawned'), ev('agent.spawned'), ev('agent.event'), ev('agent.iteration'), ev('swarm.narration', 1), ev('swarm.narration', 2)];
    assert.deepEqual(canonicalWsFrames(raced), canonicalWsFrames(usual));
    assert.deepEqual(canonicalWsFrames(usual).slice(-2), [ev('swarm.narration', 1), ev('swarm.narration', 2)]);
    const swapped = [ev('swarm.narration', 2), ev('swarm.narration', 1)];
    assert.notDeepEqual(canonicalWsFrames(swapped), canonicalWsFrames([ev('swarm.narration', 1), ev('swarm.narration', 2)]), 'reordered narrations still diff');
    const otherRace = [ev('agent.iteration'), ev('agent.event')];
    assert.notDeepEqual(canonicalWsFrames(otherRace), canonicalWsFrames([ev('agent.event'), ev('agent.iteration')]), 'other event types keep their relative order (negative)');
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
