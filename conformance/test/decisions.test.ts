import assert from 'node:assert/strict';
import { mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { it } from 'node:test';
import { diffBaselines } from '../src/decisions.ts';

it('decision reports must equal their committed baseline byte for byte', () => {
  const dir = mkdtempSync(join(tmpdir(), 'decisions-'));
  const report = { set: 'a', fingerprint: 'f', summary: {} as never, outcomes: [{ id: 'x', group: 'base' as const, expected: 'allow' as const, actual: 'allow' as const, correct: true }] };
  writeFileSync(join(dir, 'a.baseline.json'), `${JSON.stringify(report, null, 2)}\n`);
  assert.deepEqual(diffBaselines([report], dir), []);
  assert.deepEqual(diffBaselines([{ ...report, outcomes: [{ ...report.outcomes[0], actual: 'refuse', correct: false }] }], dir), ['a']);
  assert.deepEqual(diffBaselines([{ ...report, set: 'missing' }], dir), ['a', 'missing']);
});
