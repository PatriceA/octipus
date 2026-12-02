import assert from 'node:assert/strict';
import { test } from 'node:test';
import { settle } from '../src/knowledge-scenario.ts';

const fast = { tries: 10, intervalMs: 0 };

test('settle resolves once the sample repeats', async () => {
  let n = 0;
  await settle(() => String(Math.min(n++, 2)), fast);
});

test('settle fails when the sample never stops changing', async () => {
  let n = 0;
  await assert.rejects(settle(() => String(n++), fast), /not settled after 10 samples/);
});

test('settle fails while the backlog is still pending', async () => {
  await assert.rejects(settle(() => null, fast), /last: pending/);
});
