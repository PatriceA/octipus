import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { diff } from '../src/compare.ts';
import { normalize, normalizeTables } from '../src/normalize.ts';

// Freeze the capture clock: exact boundary checks must not depend on test speed.
const NOW = 1_795_644_000_000;
const DAY = 86_400_000;

describe('notes normalization review regressions', () => {
  for (const key of ['sortOrder', 'sort_order']) {
    it(`${key}: masks the inclusive default window only`, (t) => {
      t.mock.method(Date, 'now', () => NOW);
      for (const offset of [-DAY, -DAY + 1, 0, DAY - 1, DAY]) {
        assert.deepEqual(normalize({ [key]: -NOW + offset }, { replace: [] }), { [key]: '<time>' });
      }
      for (const offset of [-DAY - 1, DAY + 1]) {
        const value = -NOW + offset;
        assert.deepEqual(normalize({ [key]: value }, { replace: [] }), { [key]: value });
      }
    });

    it(`${key}: preserves explicit orders and invalid input shapes`, (t) => {
      t.mock.method(Date, 'now', () => NOW);
      for (const value of [0, 0.5, -0.5, 1e12, 2e12, -1e12, -2e12, Number.MAX_SAFE_INTEGER, -Number.MAX_SAFE_INTEGER, null, true, false, [], { value: 3 }]) {
        assert.deepEqual(normalize({ [key]: value }, { replace: [] }), { [key]: value });
      }
      assert.deepEqual(normalize({ unrelatedOrder: -NOW }, { replace: [] }), { unrelatedOrder: -NOW });
    });

    it(`${key}: normalization plus comparison rejects explicit order drift in HTTP and DB`, (t) => {
      t.mock.method(Date, 'now', () => NOW);
      const response = (value: number) => normalize({ tasks: [{ [key]: value }] }, { replace: [] });
      const database = (value: number) => normalizeTables({ tasks: [{ title: 'note task', [key]: value }] }, { replace: [] }).tables;
      for (const [left, right] of [[1e12, 2e12], [-1e12, -2e12], [0, 1], [-NOW - DAY - 1, -NOW - DAY - 2]]) {
        assert.ok(diff(response(left), response(right)).length > 0);
        assert.ok(diff(database(left), database(right)).length > 0);
      }
      assert.deepEqual(diff(response(-NOW), response(-NOW + 1)), []);
      assert.deepEqual(diff(database(-NOW), database(-NOW + 1)), []);
    });
  }

  it('DB anchor labels survive renamed IDs, reversed rows and changed references', () => {
    const snapshot = (a: string, b: string, swapped = false, reverse = false) => {
      const notes = [{ title: 'alpha', body: `first ^todo-${a}` }, { title: 'beta', body: `second ^todo-${b}` }];
      const tasks = [{ title: 'alpha task', anchor: swapped ? b : a }, { title: 'beta task', noteAnchor: swapped ? a : b }];
      return normalizeTables({ notes: reverse ? notes.reverse() : notes, tasks: reverse ? tasks.reverse() : tasks }, { replace: [] }).tables;
    };
    const original = snapshot('aaaaaaaa', 'bbbbbbbb');
    assert.deepEqual(diff(original, snapshot('cccccccc', 'dddddddd', false, true)), []);
    assert.ok(diff(original, snapshot('cccccccc', 'dddddddd', true, true)).length > 0);
  });

  it('body anchors preserve duplicate references and detect an unknown target', () => {
    const recording = (target: string) => normalize({ body: 'first ^todo-aaaaaaaa\nsecond ^todo-bbbbbbbb', tasks: [{ anchor: 'aaaaaaaa' }, { anchor: target }] }, { ids: new Map(), replace: [] });
    assert.ok(diff(recording('bbbbbbbb'), recording('aaaaaaaa')).length > 0);
    assert.ok(diff(recording('bbbbbbbb'), recording('cccccccc')).length > 0);
    assert.deepEqual(recording('aaaaaaaa'), {
      body: 'first ^todo-<anchor:1>\nsecond ^todo-<anchor:2>',
      tasks: [{ anchor: '<anchor:1>' }, { anchor: '<anchor:1>' }],
    });
  });
});
