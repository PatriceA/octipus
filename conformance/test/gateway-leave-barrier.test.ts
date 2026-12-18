import assert from 'node:assert/strict';
import { performance } from 'node:perf_hooks';
import { describe, it, type TestContext } from 'node:test';
import * as Y from 'yjs';
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { GatewayWSClient, type WsFrame } from '../node-reference/scripts/e2e/ws-client.ts';
import { testGatewayNative } from '../src/gateway-scenario.ts';

const scenario = 'live document: join, update, awareness, save, proposals, status, leave, close';

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: Error) => void;
  const promise = new Promise<T>((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}

/** Exercise the real scenario; fake only its socket/HTTP transports. No timers or shared server. */
function harness(t: TestContext) {
  const doc = new Y.Doc();
  doc.getText('body').insert(0, '# Gateway plan\n\nfirst line\n');
  const sync = { type: 'doc.sync', epoch: 'test-epoch', readOnly: false, state: Buffer.from(Y.encodeStateAsUpdate(doc)).toString('base64') };
  doc.destroy();
  const queues: WsFrame[][] = [
    [
      { type: 'permission.pending' }, { type: 'doc.error', code: 'NOT_FOUND' },
      { type: 'error', code: 'INVALID_MESSAGE' }, { type: 'doc.error', code: 'NOT_JOINED' },
      sync, { type: 'doc.error', code: 'STALE_EPOCH' }, sync,
      { type: 'doc.saved', revisionId: 'revision' }, { type: 'doc.proposals', pending: 0 },
      { type: 'doc.status', readOnly: true }, { type: 'doc.status', readOnly: false },
      { type: 'doc.closed', reason: 'archived' }, { type: 'pong' },
    ],
    [
      { type: 'permission.pending' }, sync, { type: 'doc.awareness', update: 'cursor' },
      { type: 'doc.update', epoch: 'test-epoch' }, { type: 'doc.saved' },
      { type: 'doc.proposals' }, { type: 'doc.status', readOnly: true },
      { type: 'doc.status', readOnly: false }, { type: 'pong' }, { type: 'pong' }, { type: 'pong' },
    ],
  ];
  const sockets: GatewayWSClient[] = [];
  const sent: { socket: number; type: string }[] = [];
  const closed: number[] = [];
  const http: string[] = [];
  const reached = deferred<void>();
  const pong = deferred<WsFrame>();
  let leaveSeen = false;
  let barrierSeen = false;
  const runner = new TestRunner();
  t.mock.method(runner, 'test', async (name: string, run: () => Promise<void>) => {
    if (name === scenario) await run();
  });
  t.mock.method(GatewayWSClient.prototype, 'connect', async function (this: GatewayWSClient) {
    sockets.push(this);
  });
  t.mock.method(GatewayWSClient.prototype, 'send', function (this: GatewayWSClient, frame: WsFrame) {
    sent.push({ socket: sockets.indexOf(this), type: frame.type });
    if (frame.type === 'doc.leave') leaveSeen = true;
  });
  t.mock.method(GatewayWSClient.prototype, 'waitFor', async function (
    this: GatewayWSClient, predicate: (frame: WsFrame) => boolean, timeout: number,
  ) {
    assert.ok(timeout === 5000 || timeout === 10000);
    const socket = sockets.indexOf(this);
    const next = queues[socket].shift();
    assert.ok(next, `unexpected wait on socket ${socket}`);
    assert.ok(predicate(next), `unexpected frame ${JSON.stringify(next)} on socket ${socket}`);
    if (socket === 1 && leaveSeen && !barrierSeen && next.type === 'pong') {
      barrierSeen = true;
      // An unrelated frame must not release the leave barrier.
      assert.equal(predicate({ type: 'doc.awareness', update: 'unrelated' }), false);
      reached.resolve();
      return await pong.promise;
    }
    return next;
  });
  t.mock.method(GatewayWSClient.prototype, 'close', function (this: GatewayWSClient) {
    closed.push(sockets.indexOf(this));
  });
  t.mock.method(globalThis, 'fetch', async (url: string, init: RequestInit) => {
    http.push(`${init.method} ${url}`);
    return new Response('{}', { status: 200 });
  });
  return {
    sent, closed, http, queues, pong,
    reached: reached.promise,
    run: () => testGatewayNative(runner, {} as APIClient),
    awarenessCount: () => sent.filter((frame) => frame.type === 'doc.awareness').length,
  };
}

describe('document leave ordering in gateway conformance', { concurrency: false }, () => {
  it('holds cross-socket awareness and deletion until the leaving socket replies', async (t) => {
    const h = harness(t);
    const running = h.run();
    await Promise.race([h.reached, running.then(() => assert.fail('leave barrier not reached'))]);
    assert.equal(h.awarenessCount(), 1, 'only the first cursor update may have been sent');
    assert.deepEqual(h.sent.slice(-2), [{ socket: 1, type: 'doc.leave' }, { socket: 1, type: 'ping' }]);
    assert.ok(h.http.every((request) => !request.startsWith('DELETE ')));
    assert.deepEqual(h.closed, []);
    h.pong.resolve({ type: 'pong' });
    await running;
    assert.equal(h.awarenessCount(), 2);
    assert.ok(h.http.some((request) => request.startsWith('DELETE ')));
    assert.deepEqual(h.closed, [0, 1]);
    assert.ok(h.queues.every((queue) => queue.length === 0));
  });

  it('propagates a missing-pong error without sending the second cursor or deleting the note', async (t) => {
    const h = harness(t);
    const running = h.run();
    const rejected = assert.rejects(running, { message: 'test pong timeout' });
    await Promise.race([h.reached, running]);
    h.pong.reject(new Error('test pong timeout'));
    await rejected;
    assert.equal(h.awarenessCount(), 1);
    assert.ok(h.http.every((request) => !request.startsWith('DELETE ')));
  });

  it('accepts an already buffered pong and records scenario latency without a flaky threshold', async (t) => {
    const h = harness(t);
    h.pong.resolve({ type: 'pong' });
    const started = performance.now();
    await h.run();
    t.diagnostic(`mock document flow: ${(performance.now() - started).toFixed(3)} ms`);
    assert.equal(h.awarenessCount(), 2);
    assert.deepEqual(h.closed, [0, 1]);
    assert.ok(h.queues.every((queue) => queue.length === 0));
  });
});
