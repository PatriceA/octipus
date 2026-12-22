import assert from 'node:assert/strict';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { describe, it } from 'node:test';
import { fileURLToPath } from 'node:url';
import { computeCoverage, nativeGateFailures, observedFrom, regressions } from '../src/coverage.ts';
import { SCENARIOS } from '../src/scenarios.ts';

const baseline = fileURLToPath(new URL('../baseline/', import.meta.url));
const schema = JSON.parse(readFileSync(new URL('../../contract/ws-messages.schema.json', import.meta.url), 'utf8'));
const covers = SCENARIOS.flatMap((s) => s.covers ?? []);
const recording = JSON.parse(readFileSync(join(baseline, '41-remote-link.json'), 'utf8'));

describe('remote.link traffic-only coverage gate', () => {
  it('requires inbound remote.link within the existing coverage policy', () => {
    // After every scenario it could change (gateway-native); later conformance-owned scenarios follow it.
    const order = SCENARIOS.map((s) => s.name);
    assert.ok(order.indexOf('remote-link') > order.indexOf('gateway-native'));
    assert.ok(!SCENARIOS.flatMap((s) => s.covers ?? []).includes('ws:remote.link'));
    const observed = observedFrom(baseline, covers);
    assert.ok(observed.wsIn.has('remote.link'));
    assert.ok(!observed.covers.has('ws:remote.link'));
    const coverage = computeCoverage({}, schema, [], observed);
    assert.equal(coverage.wsServerToClient.covered, 24);
    assert.equal(coverage.wsServerToClient.total, 24);
    assert.deepEqual(coverage.wsServerToClient.uncovered, []);
    assert.deepEqual(nativeGateFailures({}, {}, coverage, { groups: ['ws'], routes: [] }), []);
  });

  for (const variant of ['missing', 'outbound', 'unknown-direction', 'null-data', 'numeric-type', 'misspelled-type']) {
    it(`fails the WS native gate and coverage ratchet for ${variant} remote.link traffic`, () => {
      const scratch = mkdtempSync(join(tmpdir(), 'remote-link-coverage-'));
      try {
        const changed = structuredClone(recording);
        // The socket that sees the link go down (the subscribe socket comes first and has none).
        const socket = changed.ws.find((w: { frames: Array<{ data: { type: string } }> }) => w.frames.some((f) => f.data.type === 'remote.link'));
        assert.ok(socket, 'reference must contain a socket with remote.link traffic');
        const frame = socket.frames.find((f: { data: { type: string } }) => f.data.type === 'remote.link');
        assert.ok(frame, 'reference must contain real remote.link traffic');
        if (variant === 'missing') socket.frames = socket.frames.filter((f: unknown) => f !== frame);
        if (variant === 'outbound') frame.dir = 'out';
        if (variant === 'unknown-direction') frame.dir = 'unknown';
        if (variant === 'null-data') frame.data = null;
        if (variant === 'numeric-type') frame.data.type = 0;
        if (variant === 'misspelled-type') frame.data.type = 'remote.Link';
        writeFileSync(join(scratch, '41-remote-link.json'), JSON.stringify(changed));
        const observed = observedFrom(baseline, covers);
        const previous = computeCoverage({}, schema, [], observed);
        observed.wsIn.delete('remote.link');
        const mutated = observedFrom(scratch);
        for (const type of mutated.wsIn) observed.wsIn.add(type);
        for (const type of mutated.wsOut) observed.wsOut.add(type);
        const coverage = computeCoverage({}, schema, [], observed);
        assert.equal(coverage.wsServerToClient.covered, 23);
        assert.deepEqual(coverage.wsServerToClient.uncovered, ['remote.link']);
        assert.deepEqual(regressions(previous, coverage), ['wsServerToClient: remote.link']);
        assert.deepEqual(nativeGateFailures({}, {}, coverage, { groups: ['ws'], routes: [] }), ['ws: uncovered ws:remote.link']);
      } finally {
        rmSync(scratch, { recursive: true, force: true });
      }
    });
  }
});
