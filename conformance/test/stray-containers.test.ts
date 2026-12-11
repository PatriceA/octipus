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
