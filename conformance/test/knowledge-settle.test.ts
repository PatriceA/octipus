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

test('settle accepts the final allowed sample without reading again', async () => {
  let calls = 0;
  await settle(() => {
    calls++;
    assert.ok(calls <= 4, 'must stop at the stable boundary');
    return 'ready';
  }, { tries: 4, intervalMs: 0 });
  assert.equal(calls, 4);
});

test('settle rejects one sample short of the stable boundary', async () => {
  let calls = 0;
  await assert.rejects(settle(() => {
    calls++;
    return 'ready';
  }, { tries: 3, intervalMs: 0 }), {
    message: 'not settled after 3 samples (last: ready)',
  });
  assert.equal(calls, 3);
});

for (const interruption of [null, 'changed']) {
  test(`settle resets consecutive stability after ${interruption ?? 'pending'}`, async () => {
    const samples = ['ready', 'ready', 'ready', interruption, 'ready', 'ready', 'ready', 'ready'];
    let calls = 0;
    await settle(() => {
      assert.ok(calls < samples.length, 'must not exceed sample budget');
      return samples[calls++] ?? null;
    }, { tries: samples.length, intervalMs: 0 });
    assert.equal(calls, samples.length, 'must establish a fresh stable streak');
  });
}

test('settle treats an empty sample as ready rather than pending', async () => {
  let calls = 0;
  await settle(() => {
    calls++;
    return '';
  }, { tries: 4, intervalMs: 0 });
  assert.equal(calls, 4);
});

test('settle rejects an exhausted budget without sampling', async () => {
  await assert.rejects(settle(() => {
    assert.fail('an exhausted budget must not sample');
  }, { tries: 0, intervalMs: 0 }), {
    message: 'not settled after 0 samples (last: pending)',
  });
});

test('settle propagates a sample error without retrying', async () => {
  const failure = new Error('isolated sample failure');
  let calls = 0;
  await assert.rejects(settle(() => {
    calls++;
    throw failure;
  }, fast), (error: unknown) => error === failure);
  assert.equal(calls, 1);
});

test('settle benchmark records isolated successful polls without timing thresholds', async (t) => {
  const runs = 25;
  const started = performance.now();
  for (let run = 0; run < runs; run++) {
    let calls = 0;
    await settle(() => {
      calls++;
      return 'ready';
    }, { tries: 4, intervalMs: 0 });
    assert.equal(calls, 4);
  }
  t.diagnostic(`${runs} isolated settle runs: ${(performance.now() - started).toFixed(2)} ms (observational)`);
});
