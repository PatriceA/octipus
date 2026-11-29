import assert from 'node:assert/strict';
import { performance } from 'node:perf_hooks';
import { describe, it } from 'node:test';
import * as Y from 'yjs';
import { diff } from '../src/compare.ts';
import { canonicalDocFrames, canonicalWsFrames, normalize } from '../src/normalize.ts';

const b64 = (bytes: Uint8Array) => Buffer.from(bytes).toString('base64');
const frame = (update: unknown, epoch = 'epoch') => ({
  dir: 'in', data: { type: 'doc.update', noteId: 'note', epoch, update },
});
const comparable = (frames: ReturnType<typeof frame>[]) =>
  normalize(canonicalWsFrames(frames), { replace: [] });

function edited(client: number, deleted: number) {
  const doc = new Y.Doc();
  doc.clientID = client;
  doc.getText('body').insert(0, 'hello');
  doc.getText('body').delete(1, deleted);
  const update = b64(Y.encodeStateAsUpdate(doc));
  doc.destroy();
  return update;
}

describe('QA: doc frames through canonicalisation and normalization', () => {
  it('preserves delete ranges while ignoring random client identity', () => {
    assert.deepEqual(comparable([frame(edited(1, 1))]), comparable([frame(edited(999, 1))]));
    assert.notDeepEqual(comparable([frame(edited(1, 1))]), comparable([frame(edited(1, 2))]));
  });

  it('reports changed document content through the recording comparator', () => {
    const expected = { ws: comparable([frame(edited(1, 1))]) };
    assert.deepEqual(diff(expected, { ws: comparable([frame(edited(999, 1))]) }), []);
    const changed = diff(expected, { ws: comparable([frame(edited(999, 2))]) });
    assert.ok(changed.length > 0, 'deletion changes must fail parity');
    assert.ok(changed.every((entry) => entry.path.startsWith('$.ws[0].data.update.')));
    assert.ok(diff({ ws: comparable([frame('AA==')]) }, { ws: comparable([frame('AQ==')]) }).length > 0);
  });

  it('accepts an empty Yjs document but distinguishes it from corrupt bytes', () => {
    const doc = new Y.Doc();
    const empty = b64(Y.encodeStateAsUpdate(doc));
    doc.destroy();
    const output = canonicalDocFrames([frame(empty)])[0].data.update;
    assert.deepEqual(output, { structs: [], deletes: [] });
    assert.notDeepEqual(comparable([frame(empty)]), comparable([frame('')]));
  });

  it('keeps each malformed update visible after time-key normalization', () => {
    for (const raw of ['', 'AA==', 'AQ==', '!!invalid!!']) {
      const output = canonicalDocFrames([frame(raw)])[0].data.update;
      assert.deepEqual(output, { undecodable: raw });
    }
    assert.notDeepEqual(comparable([frame('AA==')]), comparable([frame('AQ==')]));
  });

  it('retains malformed sync vectors and awareness payloads as evidence', () => {
    const frames = [
      { dir: 'in', data: { type: 'doc.sync', state: 'AQ==', stateVector: 'AQ==' } },
      { dir: 'in', data: { type: 'doc.awareness', update: 'AQ==' } },
    ];
    assert.deepEqual(normalize(canonicalDocFrames(frames), { replace: [] }), [
      { dir: 'in', data: { type: 'doc.sync', state: { undecodable: 'AQ==' }, stateVector: { undecodable: 'AQ==' } } },
      { dir: 'in', data: { type: 'doc.awareness', update: { undecodable: 'AQ==' } } },
    ]);
  });

  it('preserves invalid non-string fields for comparison', () => {
    for (const value of [null, 0, false, { invalid: true }, []]) {
      assert.deepEqual(canonicalDocFrames([frame(value)])[0].data.update, { undecodable: value });
    }
    // Whole path: `update` matches RULES.timeKeys, so a bare number would collapse to <time> on both sides.
    assert.deepEqual((comparable([frame(0)]) as unknown[])[0], { dir: 'in', data: { type: 'doc.update', noteId: 'note', epoch: '<epoch:1>', update: { undecodable: 0 } } });
    assert.notDeepEqual(comparable([frame(0)]), comparable([frame(1)]));
    assert.ok(diff({ ws: comparable([frame(1700000000000)]) }, { ws: comparable([frame(1800000000000)]) }).length > 0);
  });

  it('does not mutate input and resets epoch labels between recordings', () => {
    const input = [frame('AA==', 'first'), frame('AQ==', 'second'), frame('AA==', 'first')];
    const before = structuredClone(input);
    const output = canonicalDocFrames(input);
    assert.deepEqual(input, before);
    assert.deepEqual(output.map((entry) => entry.data.epoch), ['<epoch:1>', '<epoch:2>', '<epoch:1>']);
    assert.equal(canonicalDocFrames([frame('AA==', 'second')])[0].data.epoch, '<epoch:1>');
  });

  it('passes null, primitive and unrelated frames through unchanged', () => {
    for (const data of [null, false, 0, 'doc.update', { type: 'event', update: 'AA==' }]) {
      const entry = { dir: 'in', data };
      assert.equal(canonicalDocFrames([entry])[0], entry);
    }
    assert.deepEqual(canonicalDocFrames([]), []);
  });

  it('benchmarks 1000 isolated valid updates without a timing threshold', (t) => {
    const input = Array.from({ length: 1000 }, () => frame(edited(7, 1)));
    const start = performance.now();
    const output = canonicalDocFrames(input);
    const elapsed = performance.now() - start;
    assert.equal(output.length, 1000);
    assert.deepEqual(output[0], output[999]);
    t.diagnostic(`1000 doc updates: ${elapsed.toFixed(2)} ms (observational)`);
  });
});
