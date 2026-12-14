import assert from 'node:assert/strict';
import { performance } from 'node:perf_hooks';
import { describe, it } from 'node:test';
import { awaitMailSweep } from '../src/mail-scenario.ts';

describe('mail sweep lifecycle wait', () => {
  it('keeps the full quiet window even when the account is already claimed', async (t) => {
    t.mock.timers.enable({ apis: ['Date', 'setTimeout'], now: 1_000 });
    let done = false;
    const wait = awaitMailSweep(() => '1').then(() => { done = true; });
    for (let second = 0; second < 59; second++) {
      t.mock.timers.tick(1000);
      await Promise.resolve();
    }
    assert.equal(done, false);
    t.mock.timers.tick(1000);
    await wait;
    assert.equal(Date.now(), 61_000);
  });

  it('accepts a claim at the timeout boundary after the quiet window', async (t) => {
    t.mock.timers.enable({ apis: ['Date', 'setTimeout'], now: 0 });
    let value = '0';
    const wait = awaitMailSweep(() => value, { minMs: 1000, timeoutMs: 2000 });
    t.mock.timers.tick(1000);
    await Promise.resolve();
    value = '1';
    t.mock.timers.tick(1000);
    await wait;
    assert.equal(Date.now(), 2000);
  });

  for (const value of ['', '0', '-1', 'invalid']) {
    it(`rejects an unclaimed account at the deadline (${JSON.stringify(value)})`, async (t) => {
      t.mock.timers.enable({ apis: ['Date', 'setTimeout'], now: 0 });
      const rejected = assert.rejects(
        awaitMailSweep(() => value, { minMs: 0, timeoutMs: 2000 }),
        { message: `Node's cron mail sweep did not claim the account within 2000 ms (failures: ${value || 'no row'})` },
      );
      t.mock.timers.tick(1000);
      await Promise.resolve();
      t.mock.timers.tick(1000);
      await rejected;
      assert.equal(Date.now(), 2000);
    });
  }

  it('propagates database read errors without retrying', async () => {
    let calls = 0;
    const error = new Error('fixture database read failed');
    await assert.rejects(awaitMailSweep(() => { calls++; throw error; }), (caught) => caught === error);
    assert.equal(calls, 1);
  });

  it('keeps independent immediate waits isolated and benchmarks the fast path', async (t) => {
    let calls = 0;
    const start = performance.now();
    for (let i = 0; i < 1000; i++) {
      await awaitMailSweep(() => { calls++; return '1'; }, { minMs: 0, timeoutMs: 0 });
    }
    assert.equal(calls, 1000);
    t.diagnostic(`1000 isolated settled-account waits: ${(performance.now() - start).toFixed(2)} ms (observational)`);
  });
});
