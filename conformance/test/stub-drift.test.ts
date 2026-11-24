import assert from 'node:assert/strict';
import { test } from 'node:test';
import { concretePath, matchesTemplate, shapeDrift, shapeOf } from '../src/stub-drift.ts';

test('shapeDrift flags stub-only fields and type changes, not API-only fields, nulls or empty arrays', () => {
  const real = shapeOf({ sessions: [{ id: 'a', title: 't', extra: 1 }], total: 2, note: null });
  assert.deepEqual(shapeDrift(shapeOf({ sessions: [{ id: 'x' }], total: 1 }), real), []);
  assert.deepEqual(shapeDrift(shapeOf({ sessions: [], note: 'n' }), real), []);
  assert.deepEqual(shapeDrift(shapeOf({ sessions: [{ id: 1 }] }), real), ['$.sessions[0].id: stub number, API string']);
  assert.deepEqual(shapeDrift(shapeOf({ items: [] }), real), ['$.items: only in the stub']);
  assert.deepEqual(shapeDrift(shapeOf({ total: [] }), real), ['$.total: stub array, API number']);
  assert.deepEqual(shapeDrift(shapeOf([{ a: 1 }]), shapeOf({ a: 1 })), ['$: stub array, API object']);
});

test('concretePath keeps fixed API paths and refuses ids and subtrees', () => {
  assert.equal(concretePath('**/api/sessions'), '/api/sessions');
  assert.equal(concretePath('**/api/agents**'), '/api/agents');
  assert.equal(concretePath('**/api/health/**'), '/api/health');
  assert.equal(concretePath('**/api/sessions/*/plan'), null);
  assert.equal(concretePath('**/other'), null);
});

test('matchesTemplate takes one segment per parameter', () => {
  assert.ok(matchesTemplate('/api/documents/{id}/raw', '/api/documents/doc-1/raw'));
  assert.ok(!matchesTemplate('/api/documents/{id}/raw', '/api/documents/a/b/raw'));
  assert.ok(!matchesTemplate('/api/documents/{id}', '/api/documents/doc-1/raw'));
});
