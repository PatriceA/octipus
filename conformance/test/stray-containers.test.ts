/** `strayContainers`: only containers whose owning run is gone are removed (parallel lanes record side by side). */
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { strayContainers } from '../src/db.ts';

test('a live run keeps its container; a dead or unnamed one is stray', () => {
  const rows = ['a1 octipus-conformance-node-100', 'b2 octipus-conformance-rust-200', 'c3 octipus-seeds-node-300', 'd4 legacy-name', ''].join('\n');
  assert.deepEqual(strayContainers(rows, (pid) => pid === 100), ['b2', 'c3', 'd4']);
  assert.deepEqual(strayContainers(`e5 octipus-conformance-node-${process.pid}`, () => true), ['e5']);
});

test("another lane's container stays even when its pid looks dead; this lane's dead one goes", () => {
  const rows = ['a1 octipus-conformance-node-100 lane-a', 'b2 octipus-conformance-node-200 lane-b', 'c3 octipus-conformance-node-300 lane-b', 'd4 octipus-seeds-node-400'].join('\n');
  assert.deepEqual(strayContainers(rows, (pid) => pid === 300, 'lane-b'), ['b2', 'd4']);
  assert.deepEqual(strayContainers(rows, () => false, ''), ['d4']);
});

test('foreign lane ownership takes precedence over current pid and malformed legacy names', () => {
  const rows = [`a1 octipus-conformance-node-${process.pid} foreign`, 'b2 legacy foreign'].join('\n');
  assert.deepEqual(strayContainers(rows, () => { throw new Error('must not probe a foreign pid'); }, 'mine'), []);
});

test('empty inventory is inert; legacy pid boundaries retain only live owners', () => {
  assert.deepEqual(strayContainers('', () => { throw new Error('empty inventory has no pid'); }, 'mine'), []);
  const probes: number[] = [];
  assert.deepEqual(strayContainers([
    'a1 octipus-conformance-node-1',
    'b2 octipus-seeds-rust-2147483647 mine',
    'c3 octipus-conformance-node-invalid mine',
    `d4 octipus-conformance-node-${process.pid} mine`,
  ].join('\n'), (pid) => { probes.push(pid); return true; }, 'mine'), ['c3', 'd4']);
  assert.deepEqual(probes, [1, 2147483647]);
});

test('lane selection stays isolated across repeated calls', () => {
  const rows = 'a1 legacy lane-a\nb2 legacy lane-b\nc3 legacy';
  for (const lane of ['lane-a', 'lane-b', 'lane-a']) {
    assert.deepEqual(strayContainers(rows, () => false, lane), [lane === 'lane-a' ? 'a1' : 'b2', 'c3']);
  }
});

test('benchmarks a large mixed-lane inventory without a timing threshold', (t) => {
  const rows = Array.from({ length: 10000 }, (_, i) => `id${i} legacy lane-${i % 2}`).join('\n');
  const start = performance.now();
  const selected = strayContainers(rows, () => false, 'lane-0');
  t.diagnostic(`10000 container rows: ${(performance.now() - start).toFixed(2)} ms (observational)`);
  assert.equal(selected.length, 5000);
  assert.equal(selected[0], 'id0');
  assert.equal(selected.at(-1), 'id9998');
});
