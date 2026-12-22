import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { describe, it } from 'node:test';
import { computeCoverage, groupCoverage, httpOpsByTag, nativeGateFailures, type Observed } from '../src/coverage.ts';
import { diff } from '../src/compare.ts';

type Row = Record<string, unknown>;
interface Http { method: string; path: string; status: number; response: Row | string }
interface Recording {
  scenario: string;
  crash: unknown;
  unmatched: unknown[];
  tests: { passed: boolean; error: unknown }[];
  http: Http[];
  ws: { path: string; frames: { dir: string; data: Row }[] }[];
}
const read = (file: string): unknown => JSON.parse(readFileSync(new URL(file, import.meta.url), 'utf8'));
const recording = (): Recording => read('../baseline/47-voice-recording.json') as Recording;
const contract = () => read('../../contract/openapi.json') as Parameters<typeof computeCoverage>[0];
const observed = (http: Http[]): Observed => ({
  http: http.map((h) => ({ method: h.method, path: h.path.split('?')[0] })),
  wsOut: new Set(), wsIn: new Set(), covers: new Set(),
});
const coverage = (http: Http[]) => computeCoverage(contract(), {}, {}, observed(http));
const gate = (http: Http[]) => nativeGateFailures(contract(), {}, coverage(http), { groups: ['voice'], routes: [] });

describe('voice record-only evidence', () => {
  it('covers all 19 operations with traffic and no scenario failures', () => {
    const b = recording();
    assert.equal(b.scenario, 'voice-recording');
    assert.equal(b.crash, null);
    assert.deepEqual(b.unmatched, []);
    assert.ok(b.tests.length > 70);
    assert.deepEqual(b.tests.filter((t) => !t.passed || t.error !== null), []);
    assert.deepEqual(groupCoverage(contract(), coverage(b.http)).voice, { total: 19, covered: 19 });
    assert.deepEqual(gate(b.http), []);
    // Native since the joint cutover (c9764a53).
    const native = read('../../rust/crates/octipus-api/native-routes.json') as { groups: string[]; routes: { group: string }[] };
    assert.equal(native.groups.includes('voice'), true);
    assert.equal(native.routes.filter((r) => r.group === 'voice').length, 19);
  });

  it('fails the prospective group gate for every individually missing operation', () => {
    const b = recording();
    const operations = httpOpsByTag(contract()).get('voice') ?? [];
    assert.equal(operations.length, 19);
    const matches = b.http.map((h) => new Set(coverage([h]).http.coveredItems));
    for (const operation of operations) {
      assert.ok(gate(b.http.filter((_, i) => !matches[i].has(operation))).some((f) => f.endsWith('uncovered ' + operation)), operation);
    }
    assert.equal(gate(b.http.map((h) => ({ ...h, method: 'OPTIONS' }))).length, 19);
  });

  it('preserves profile redaction, engine writes and installer boundaries', () => {
    const b = recording();
    const profiles = b.http.filter((h) => h.path === '/api/voice/voices' && h.status === 200)
      .map((h) => (h.response as Row).profiles as Row[]);
    const member = profiles.flat().find((p) => p.name === 'Conformance Narrator');
    assert.ok(member);
    assert.equal(member.description, 'Public note');
    for (const key of ['instructions', 'refText', 'speed', 'model']) assert.equal(member[key], undefined);
    for (const method of ['POST', 'PATCH', 'DELETE']) {
      assert.ok(b.http.some((h) => h.method === method && h.path.startsWith('/api/voice/engines') && h.status === 200), method);
    }
    const installs = b.http.filter((h) => h.path === '/api/voice/engines/install');
    assert.ok(installs.some((h) => h.status === 401));
    assert.ok(installs.some((h) => h.status === 403));
    assert.ok(installs.some((h) => h.status === 422));
    assert.equal(installs.some((h) => h.status === 200), false);
    for (const provider of ['twilio', 'telnyx', 'plivo', 'unknown']) {
      const webhook = b.http.find((h) => h.path === '/api/voice/webhook/' + provider);
      assert.equal(webhook?.status, 200);
      assert.match(String(webhook?.response), /<Hangup\/>/);
    }
  });

  it('records voice errors and auth/stream-token closes without hiding payload drift', () => {
    const b = recording();
    const voice = b.ws.filter((s) => s.path === '/voice');
    assert.equal(voice.length, 4);
    assert.deepEqual(voice.map((s) => s.frames.find((f) => f.dir === 'close')?.data.code), [4001, 4001, 4002, 4002]);
    assert.ok(voice[2].frames.some((f) => f.dir === 'in' && f.data.type === 'error'));
    assert.ok(voice[3].frames.some((f) => f.dir === 'in' && f.data.type === 'error'));
    assert.equal(b.ws.find((s) => s.path === '/voice/media/twilio')?.frames.find((f) => f.dir === 'close')?.data.code, 4001);
    const changed = structuredClone(b);
    const frame = changed.ws[2].frames.find((f) => f.dir === 'in');
    assert.ok(frame);
    frame.data.message = 'different refusal';
    assert.ok(diff(b, changed).some((d) => d.path.includes('message')));
  });
});
