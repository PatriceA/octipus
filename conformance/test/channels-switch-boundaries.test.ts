import assert from 'node:assert/strict';
import { performance } from 'node:perf_hooks';
import { test } from 'node:test';
import { startDeliveryQueue } from '../node-reference/src/channels/delivery-queue.ts';
import { externalChannelsEnabled } from '../node-reference/src/channels/interface.ts';

// Node's test runner isolates this file in its own process. Restore the exact
// inherited value after each case so no case depends on another's environment.
function withSwitch(value: string | undefined, run: () => void): void {
  const previous = process.env.OCTIPUS_CHANNELS;
  try {
    if (value === undefined) delete process.env.OCTIPUS_CHANNELS;
    else process.env.OCTIPUS_CHANNELS = value;
    run();
  } finally {
    if (previous === undefined) delete process.env.OCTIPUS_CHANNELS;
    else process.env.OCTIPUS_CHANNELS = previous;
  }
}

test('only the complete off token disables external channels', () => {
  for (const value of ['off', 'OFF', 'Off', ' off ', '\tOFF\r\n']) {
    withSwitch(value, () => assert.equal(externalChannelsEnabled(), false, JSON.stringify(value)));
  }
  for (const value of [undefined, '', ' ', 'on', 'false', '0', 'off-on', 'offset', 'off\u0001', 'o ff']) {
    withSwitch(value, () => assert.equal(externalChannelsEnabled(), true, JSON.stringify(value)));
  }
});

test('switch changes take effect without restarting or reimporting the module', () => {
  withSwitch('on', () => {
    assert.equal(externalChannelsEnabled(), true);
    withSwitch(' OFF ', () => assert.equal(externalChannelsEnabled(), false));
    assert.equal(externalChannelsEnabled(), true);
    withSwitch(undefined, () => assert.equal(externalChannelsEnabled(), true));
  });
});

test('environment isolation survives a failed assertion callback', () => {
  withSwitch('on', () => {
    const failure = new Error('test callback failed');
    assert.throws(() => withSwitch('off', () => { throw failure; }), (error) => error === failure);
    assert.equal(process.env.OCTIPUS_CHANNELS, 'on');
    assert.equal(externalChannelsEnabled(), true);
  });
});

test('disabled delivery queue creates no timer and its stop remains idempotent', (t) => {
  const timer = t.mock.method(globalThis, 'setInterval', () => {
    throw new Error('disabled delivery queue scheduled a retry');
  });
  withSwitch(' OFF ', () => {
    for (const interval of [0, 1, 30_000]) {
      const stop = startDeliveryQueue(interval);
      stop();
      stop();
    }
  });
  assert.equal(timer.mock.callCount(), 0);
});

test('benchmark repeated channel ownership checks without a timing threshold', (t) => {
  const start = performance.now();
  for (let i = 0; i < 1000; i++) {
    withSwitch(i % 2 === 0 ? 'off' : 'on', () => {
      assert.equal(externalChannelsEnabled(), i % 2 !== 0);
    });
  }
  t.diagnostic(`1000 isolated channel ownership checks: ${(performance.now() - start).toFixed(2)} ms`);
});
