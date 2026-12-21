import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { performance } from 'node:perf_hooks';
import * as encoding from 'lib0/encoding';
import * as Y from 'yjs';
import { diff } from '../src/compare.ts';
import { canonicalWsFrames, normalize } from '../src/normalize.ts';

const b64 = (bytes: Uint8Array) => Buffer.from(bytes).toString('base64');
const compare = (frames: Array<{ dir: string; data: unknown }>) =>
  normalize(canonicalWsFrames(frames), { replace: [], ids: new Map() });

function documentFrame(value: unknown, type = 'doc.update', client = 7) {
  const doc = new Y.Doc();
  try {
    doc.clientID = client;
    doc.getMap('root').set('value', value);
    const bytes = b64(Y.encodeStateAsUpdate(doc));
    return { dir: 'in', data: { type, noteId: 'note', [type === 'doc.sync' ? 'state' : 'update']: bytes } };
  } finally {
    doc.destroy();
  }
}

function awarenessFrame(state: unknown, client = 7) {
  const enc = encoding.createEncoder();
  encoding.writeVarUint(enc, 1);
  encoding.writeVarUint(enc, client);
  encoding.writeVarUint(enc, 1);
  encoding.writeVarString(enc, JSON.stringify(state));
  return { dir: 'in', data: { type: 'doc.awareness', update: b64(encoding.toUint8Array(enc)) } };
}

describe('QA: opaque document payload boundaries', () => {
  it('benchmarks the full document comparison path without a timing threshold', (t) => {
    const input = Array.from({ length: 1000 }, (_, index) =>
      documentFrame({ nested: [{ updatedAt: index, token: 'user text' }] }));
    const start = performance.now();
    const output = compare(input) as unknown[];
    const elapsed = performance.now() - start;
    assert.equal(output.length, 1000);
    assert.notDeepEqual(output[0], output[999]);
    assert.deepEqual(output[0], (compare([input[0]]) as unknown[])[0]);
    t.diagnostic(`1000 full-path document frames: ${elapsed.toFixed(2)} ms (observational)`);
  });
  for (const type of ['doc.update', 'doc.sync']) {
    it(`preserves nested boundary values and array order in ${type}`, () => {
      const value = {
        nested: [{ durationMs: 0, token: false, updatedAt: Number.MAX_SAFE_INTEGER,
          id: null, text: '{"updatedAt":1}', count: -1 }, ['first', 'second']],
      };
      const expected = { ws: compare([documentFrame(value, type, 1)]) };
      assert.deepEqual(diff(expected, { ws: compare([documentFrame(value, type, 4294967295)]) }), []);
      for (const [key, changed] of Object.entries({
        durationMs: 1, token: true, updatedAt: Number.MAX_SAFE_INTEGER - 1,
        id: 0, text: '{"updatedAt":2}', count: 0,
      })) {
        const other = structuredClone(value);
        Object.assign(other.nested[0], { [key]: changed });
        assert.ok(diff(expected, { ws: compare([documentFrame(other, type)]) }).length > 0, key);
      }
      const reordered = structuredClone(value);
      reordered.nested.reverse();
      assert.ok(diff(expected, { ws: compare([documentFrame(reordered, type)]) }).length > 0);
    });
  }

  it('preserves own __proto__ keys without changing object prototypes', () => {
    const a: unknown = JSON.parse('{"__proto__":{"updatedAt":1},"constructor":{"token":2}}');
    const b: unknown = JSON.parse('{"__proto__":{"updatedAt":2},"constructor":{"token":2}}');
    const result = compare([awarenessFrame(a)]);
    assert.match(JSON.stringify(result), /"__proto__":\{"updatedAt":1\}/);
    assert.notDeepEqual(result, compare([awarenessFrame(b)]));
    const state = (result as Array<{ data: { update: Array<[string, number, Record<string, unknown>]> } }>)[0].data.update[0][2];
    assert.ok(Object.hasOwn(state, '__proto__'));
    assert.equal(Object.getPrototypeOf(state), Object.prototype);
    assert.deepEqual(state.__proto__, { updatedAt: 1 });
  });

  it('decodes long Unicode awareness payloads and distinguishes null removal', () => {
    const state = { user: { token: 'x'.repeat(140), updatedAt: 0 }, cursor: ['日本語🦀', null] };
    const expected = compare([awarenessFrame(state, 1)]);
    assert.deepEqual(expected, compare([awarenessFrame(state, 4294967295)]));
    assert.match(JSON.stringify(expected), /日本語🦀/);
    assert.notDeepEqual(expected, compare([awarenessFrame({ ...state, user: { ...state.user, updatedAt: 1 } })]));
    assert.notDeepEqual(expected, compare([awarenessFrame(null)]));
    assert.notDeepEqual(compare([awarenessFrame(null)]), compare([awarenessFrame({})]));
  });

  it('confines key-rule exemption to decoded content and leaves source frames unchanged', () => {
    const frames = [
      documentFrame({ updatedAt: 17, token: 'user text' }),
      { dir: 'in', data: { type: 'doc.saved', savedAt: 17, token: 'protocol text' } },
      { dir: 'in', data: { type: 'event', payload: { updatedAt: 17, token: 'event text' } } },
    ];
    const original = structuredClone(frames);
    const canonical = canonicalWsFrames(frames);
    const result = normalize(canonical, { replace: [] });
    assert.deepEqual(frames, original);
    assert.deepEqual(result, normalize(canonical, { replace: [] }));
    assert.deepEqual(result, compare(frames));
    assert.match(JSON.stringify(result), /"updatedAt":17/);
    assert.deepEqual((result as Array<{ data: { type: string } }>).filter((entry) => entry.data.type !== 'doc.update'), [
      { dir: 'in', data: { type: 'doc.saved', savedAt: '<time>', token: '<redacted>' } },
      { dir: 'in', data: { type: 'event', payload: { updatedAt: '<time>', token: '<redacted>' } } },
    ]);
    assert.deepEqual(normalize({ updatedAt: 17, token: 'ordinary' }, { replace: [] }),
      { updatedAt: '<time>', token: '<redacted>' });
  });
});
