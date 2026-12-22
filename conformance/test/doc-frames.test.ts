import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import * as encoding from 'lib0/encoding';
import * as Y from 'yjs';
import { canonicalDocFrames, canonicalWsFrames, normalize } from '../src/normalize.ts';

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

describe('review: doc.* semantics survive canonicalisation and normalization', () => {
  const comparable = (frames: Array<{ dir: string; data: unknown }>) => normalize(canonicalWsFrames(frames), { replace: [] });
  const update = (doc: Y.Doc) => ({ dir: 'in', data: { type: 'doc.update', noteId: 'n', epoch: 'E', update: b64(Y.encodeStateAsUpdate(doc)) } });

  /** Writer `a` types `aaa`, writer `b` then appends `bbb`; same history, arbitrary client ids. */
  function twoWriters(a: number, b: number) {
    const da = new Y.Doc();
    da.clientID = a;
    da.getText('body').insert(0, 'aaa');
    const db = new Y.Doc();
    db.clientID = b;
    Y.applyUpdate(db, Y.encodeStateAsUpdate(da));
    db.getText('body').insert(3, 'bbb');
    db.getText('body').delete(0, 1);
    return db;
  }

  it('equivalent multi-writer histories compare equal whatever the numeric id order', () => {
    const low = twoWriters(1, 2);
    const high = twoWriters(200, 100);
    const sync = (doc: Y.Doc) => ({ dir: 'in', data: { type: 'doc.sync', noteId: 'n', epoch: 'E', state: b64(Y.encodeStateAsUpdate(doc)), stateVector: b64(Y.encodeStateVector(doc)) } });
    assert.deepEqual(comparable([sync(low), update(low)]), comparable([sync(high), update(high)]));
    const multi = (x: number, y: number) => {
      const enc = encoding.createEncoder();
      encoding.writeVarUint(enc, 2);
      for (const [id, cursor] of [[x, 1], [y, 2]]) {
        encoding.writeVarUint(enc, id);
        encoding.writeVarUint(enc, 1);
        encoding.writeVarString(enc, JSON.stringify({ cursor }));
      }
      return { dir: 'out', data: { type: 'doc.awareness', noteId: 'n', update: b64(encoding.toUint8Array(enc)) } };
    };
    assert.deepEqual(comparable([multi(1, 2)]), comparable([multi(200, 100)]));
    // A different history still differs.
    const other = twoWriters(1, 2);
    other.getText('body').insert(0, 'z');
    assert.notDeepEqual(comparable([update(low)]), comparable([update(other)]));
  });

  it('keeps parent references and non-string content payloads', () => {
    const doc = (fill: (d: Y.Doc) => void) => {
      const d = new Y.Doc();
      d.clientID = 3;
      fill(d);
      return comparable([update(d)]);
    };
    const cases: Array<[string, (d: Y.Doc) => void, (d: Y.Doc) => void]> = [
      ['root parent', (d) => d.getText('body').insert(0, 'x'), (d) => d.getText('title').insert(0, 'x')],
      ['map value', (d) => d.getMap('m').set('k', { a: 1 }), (d) => d.getMap('m').set('k', { a: 2 })],
      ['array value', (d) => d.getArray('a').push([1]), (d) => d.getArray('a').push([2])],
      ['binary', (d) => d.getArray('a').push([new Uint8Array([1])]), (d) => d.getArray('a').push([new Uint8Array([2])])],
      ['format', (d) => d.getText('t').insert(0, 'x', { bold: true }), (d) => d.getText('t').insert(0, 'x', { italic: true })],
      ['embed', (d) => d.getText('t').insertEmbed(0, { img: 'a' }), (d) => d.getText('t').insertEmbed(0, { img: 'b' })],
      ['nested type', (d) => d.getMap('m').set('k', new Y.Text()), (d) => d.getMap('m').set('k', new Y.Map())],
      ['nested parent', (d) => {
        const t = new Y.Text();
        d.getMap('m').set('k', t);
        d.getMap('m').set('j', new Y.Text());
        t.insert(0, 'x');
      }, (d) => {
        const t = new Y.Text();
        d.getMap('m').set('k', new Y.Text());
        d.getMap('m').set('j', t);
        t.insert(0, 'x');
      }],
    ];
    for (const [name, a, b] of cases) {
      assert.deepEqual(doc(a), doc(a), name);
      assert.notDeepEqual(doc(a), doc(b), name);
    }
  });
});
