import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import * as encoding from 'lib0/encoding';
import * as Y from 'yjs';
import { canonicalDocFrames, normalize } from '../src/normalize.ts';

const b64 = (u: Uint8Array) => Buffer.from(u).toString('base64');

/** A doc.sync frame for `text` written by a Y.Doc with client id `client`, under `epoch`. */
function sync(client: number, text: string, epoch: string) {
  const doc = new Y.Doc();
  doc.clientID = client;
  doc.getText('body').insert(0, text);
  return { dir: 'in', data: { type: 'doc.sync', noteId: 'n', epoch, state: b64(Y.encodeStateAsUpdate(doc)), stateVector: b64(Y.encodeStateVector(doc)) } };
}

function awareness(client: number, clock: number, state: unknown) {
  const enc = encoding.createEncoder();
  encoding.writeVarUint(enc, 1);
  encoding.writeVarUint(enc, client);
  encoding.writeVarUint(enc, clock);
  encoding.writeVarString(enc, JSON.stringify(state));
  return { dir: 'out', data: { type: 'doc.awareness', noteId: 'n', update: b64(encoding.toUint8Array(enc)) } };
}

describe('doc.* frame canonicalisation', () => {
  it('equal content under other client ids and epochs is equal', () => {
    const a = canonicalDocFrames([sync(111, 'hello', 'EPOCHaaaaaaa'), awareness(7, 1, { cursor: 1 })]);
    const b = canonicalDocFrames([sync(999, 'hello', 'EPOCHbbbbbbb'), awareness(8, 1, { cursor: 1 })]);
    assert.deepEqual(a, b);
    assert.equal((a[0].data as { epoch: string }).epoch, '<epoch:1>');
  });

  it('different text, clocks, epochs or awareness states differ', () => {
    const base = canonicalDocFrames([sync(1, 'hello', 'E1'), sync(1, 'hello', 'E1')]);
    assert.notDeepEqual(canonicalDocFrames([sync(1, 'hellp', 'E1'), sync(1, 'hello', 'E1')]), base);
    // A second epoch is a new label, not the first one again.
    assert.notDeepEqual(canonicalDocFrames([sync(1, 'hello', 'E1'), sync(1, 'hello', 'E2')]), base);
    // Two writers are two labels.
    assert.notDeepEqual(canonicalDocFrames([sync(1, 'hello', 'E1'), sync(2, 'hello', 'E1')]), base);
    assert.notDeepEqual(canonicalDocFrames([awareness(7, 1, { cursor: 1 })]), canonicalDocFrames([awareness(7, 2, { cursor: 1 })]));
    assert.notDeepEqual(canonicalDocFrames([awareness(7, 1, { cursor: 1 })]), canonicalDocFrames([awareness(7, 1, { cursor: 2 })]));
  });

  it('leaves other frames and undecodable bytes as they are', () => {
    const other = { dir: 'in', data: { type: 'event', update: 'AAAA' } };
    const broken = { dir: 'in', data: { type: 'doc.update', noteId: 'n', epoch: 'E', update: '!!not-yjs!!' } };
    const [o, b] = canonicalDocFrames([other, broken]);
    assert.equal(o, other);
    assert.deepEqual((b.data as { update: unknown }).update, { undecodable: '!!not-yjs!!' });
    // Not masked afterwards as a clock value (`update` matches RULES.timeKeys).
    assert.deepEqual(normalize(b.data, { replace: [] }), { epoch: '<epoch:1>', noteId: 'n', type: 'doc.update', update: { undecodable: '!!not-yjs!!' } });
  });
});
