import assert from 'node:assert/strict';
import { performance } from 'node:perf_hooks';
import { setImmediate } from 'node:timers/promises';
import { describe, it, type TestContext } from 'node:test';
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import { fixtures } from '../node-reference/scripts/e2e/fixtures.ts';
import { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { testGatewayWS } from '../node-reference/scripts/e2e/tests/gateway-ws.ts';
import { GatewayWSClient, type WsFrame } from '../node-reference/scripts/e2e/ws-client.ts';

const cases = [
  'WS connects and completes auth handshake',
  'WS ping/pong round-trip',
  'WS chat.send produces a chat.response event',
];

function harness(t: TestContext, name: string, snapshot: Promise<WsFrame>) {
  const originalToken = fixtures.authToken;
  fixtures.authToken = 'test-only-sentinel';
  t.after(() => { fixtures.authToken = originalToken; });
  const calls: string[] = [];
  const runner = new TestRunner();
  t.mock.method(runner, 'test', async (testName: string, run: () => Promise<void>) => {
    if (testName === name) await run();
  });
  t.mock.method(console, 'log', () => {});
  t.mock.method(GatewayWSClient.prototype, 'connect', async function (this: GatewayWSClient) {
    calls.push('connect');
    this.connectionId = 'test-connection';
    this.userId = 'test-user';
  });
  t.mock.getter(GatewayWSClient.prototype, 'isOpen', () => true);
  t.mock.method(GatewayWSClient.prototype, 'waitFor', async (predicate: (frame: WsFrame) => boolean, timeout: number) => {
    calls.push('wait');
    assert.equal(timeout, 5000);
    const pending = { type: 'permission.pending', requests: [] };
    if (predicate(pending)) {
      // Auth and unrelated events must not release the subscription barrier.
      assert.equal(predicate({ type: 'auth_ok' }), false);
      assert.equal(predicate({ type: 'event' }), false);
      const frame = await snapshot;
      calls.push('snapshot');
      return frame;
    }
    assert.equal(predicate({ type: 'pong' }), true);
    return { type: 'pong', serverTime: '2026-01-01T00:00:00Z' };
  });
  t.mock.method(GatewayWSClient.prototype, 'send', () => { calls.push('send'); });
  t.mock.method(GatewayWSClient.prototype, 'waitForEvent', async () => ({
    type: 'event', event: { payload: { response: 'ok' } },
  }));
  t.mock.method(GatewayWSClient.prototype, 'close', () => { calls.push('close'); });
  const client = {
    request: async () => ({ status: 200, data: { id: 'test-session' } }),
  } as unknown as APIClient;
  return { calls, run: () => testGatewayWS(runner, client) };
}

describe('gateway E2E subscription barrier', { concurrency: false }, () => {
  for (const name of cases) {
    it(`${name}: waits for a delayed empty snapshot before sending or closing`, async (t) => {
      let release!: (frame: WsFrame) => void;
      const snapshot = new Promise<WsFrame>((resolve) => { release = resolve; });
      const h = harness(t, name, snapshot);
      const running = h.run();
      try {
        await setImmediate();
        assert.deepEqual(h.calls, ['connect', 'wait']);
      } finally {
        release({ type: 'permission.pending', requests: [] });
        await running;
      }
      assert.equal(h.calls.at(-1), 'close');
      assert.ok(h.calls.indexOf('snapshot') < h.calls.indexOf('close'));
      if (name !== cases[0]) assert.ok(h.calls.indexOf('snapshot') < h.calls.indexOf('send'));
    });

    it(`${name}: accepts an already buffered snapshot`, async (t) => {
      const h = harness(t, name, Promise.resolve({ type: 'permission.pending', requests: [] }));
      await h.run();
      assert.deepEqual(h.calls.slice(0, 3), ['connect', 'wait', 'snapshot']);
      assert.equal(h.calls.at(-1), 'close');
    });

    it(`${name}: propagates missing-snapshot failure and closes without sending`, async (t) => {
      let fail!: (reason: Error) => void;
      const snapshot = new Promise<WsFrame>((_resolve, reject) => { fail = reject; });
      const h = harness(t, name, snapshot);
      const failed = assert.rejects(h.run(), /snapshot unavailable/);
      await setImmediate();
      fail(new Error('snapshot unavailable'));
      await failed;
      assert.deepEqual(h.calls, ['connect', 'wait', 'close']);
    });
  }

  it('benchmarks 1000 isolated handshakes without a timing threshold', async (t) => {
    const h = harness(t, cases[0], Promise.resolve({ type: 'permission.pending', requests: [] }));
    const start = performance.now();
    for (let i = 0; i < 1000; i++) await h.run();
    t.diagnostic(`1000 mocked subscription handshakes: ${(performance.now() - start).toFixed(2)} ms; harness overhead only`);
    assert.equal(h.calls.filter((call) => call === 'snapshot').length, 1000);
    assert.equal(h.calls.filter((call) => call === 'close').length, 1000);
  });
});
