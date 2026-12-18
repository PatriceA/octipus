import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import type { AddressInfo } from 'node:net';
import { after, afterEach, before, beforeEach, describe, it } from 'node:test';
import { APIClient } from '../node-reference/scripts/e2e/client.ts';
import { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { crossGroupSuite } from '../src/cross-group.ts';
import { beginRecording, endRecording, installRecorder, unrecorded } from '../src/recorder.ts';

// A dependant that shows the write only on its third read, as Node does after a NOTIFY round trip.
let reads = 0;
const server = createServer((req, res) => {
  res.setHeader('content-type', 'application/json');
  if (req.url === '/unavailable') { res.statusCode = 503; res.end('{"value":"new"}'); }
  else if (req.method === 'POST') res.end('{"ok":true}');
  else res.end(JSON.stringify({ value: ++reads >= 3 ? 'new' : 'old' }));
});
const realFetch = globalThis.fetch;
const realWebSocket = globalThis.WebSocket;
let client: APIClient;

before(async () => {
  await new Promise<void>((done) => server.listen(0, '127.0.0.1', done));
  const origin = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
  installRecorder(origin);
  client = new APIClient(origin);
});
after(() => {
  globalThis.fetch = realFetch;
  globalThis.WebSocket = realWebSocket;
  server.close();
});
beforeEach(() => { reads = 0; });
afterEach(() => { endRecording(); });

const shows = (expected: string) => (status: number, data: unknown) => status === 200 && (data as { value?: string }).value === expected;

describe('cross-group template', () => {
  it('polls unrecorded and records the write and one final read', async () => {
    reads = 0;
    const rec = beginRecording();
    const runner = new TestRunner();
    await crossGroupSuite({
      name: 'eventual', write: { method: 'POST', path: '/w', body: { v: 'new' }, expectStatus: 200 },
      read: { method: 'GET', path: '/r' }, observed: shows('new'), intervalMs: 1,
    })(runner, client);
    endRecording();
    assert.deepEqual(runner.results.map((r) => r.passed), [true]);
    assert.deepEqual(rec.http.map((p) => `${p.method} ${p.path} ${JSON.stringify(p.response)}`), ['POST /w {"ok":true}', 'GET /r {"value":"new"}']);
    assert.ok(reads >= 3);
  });

  it('fails when the dependant never observes the write', async () => {
    const runner = new TestRunner();
    await crossGroupSuite({
      name: 'never', write: { method: 'POST', path: '/w', expectStatus: 200 },
      read: { method: 'GET', path: '/r' }, observed: shows('other'), timeoutMs: 20, intervalMs: 1,
    })(runner, client);
    assert.equal(runner.results[0].passed, false);
    assert.match(runner.results[0].error ?? '', /did not observe the write within 20 ms/);
  });

  it('fails on an unexpected write status without reading', async () => {
    const before = reads;
    const runner = new TestRunner();
    await crossGroupSuite({
      name: 'refused', write: { method: 'POST', path: '/w', expectStatus: 201 },
      read: { method: 'GET', path: '/r' }, observed: shows('new'),
    })(runner, client);
    assert.match(runner.results[0].error ?? '', /expected 201, got 200/);
    assert.equal(reads, before);
  });

  it('restores recording after a polling predicate throws', async () => {
    const rec = beginRecording();
    const runner = new TestRunner();
    await crossGroupSuite({
      name: 'predicate failure', write: { method: 'POST', path: '/w', expectStatus: 200 },
      read: { method: 'GET', path: '/r' }, observed: () => { throw new Error('predicate failed'); },
    })(runner, client);
    assert.equal(runner.results[0].passed, false);
    assert.equal(runner.results[0].error, 'predicate failed');
    await client.request('POST', '/after');
    assert.deepEqual(rec.http.map((p) => p.path), ['/w', '/after']);
  });

  it('checks the final recorded response even when a poll observed the write', async () => {
    const rec = beginRecording();
    const runner = new TestRunner();
    await crossGroupSuite({
      name: 'regressed', write: { method: 'POST', path: '/w', expectStatus: 200 },
      read: { method: 'GET', path: '/r' }, observed: () => reads === 1,
    })(runner, client);
    assert.equal(runner.results[0].passed, false);
    assert.match(runner.results[0].error ?? '', /did not observe the write/);
    assert.equal(reads, 2);
    assert.deepEqual(rec.http.map((p) => p.path), ['/w', '/r']);
  });

  it('rejects an error response even when its body contains the expected value', async () => {
    const rec = beginRecording();
    const runner = new TestRunner();
    await crossGroupSuite({
      name: 'read unavailable', write: { method: 'POST', path: '/w', expectStatus: 200 },
      read: { method: 'GET', path: '/unavailable' }, observed: shows('new'), timeoutMs: 0,
    })(runner, client);
    assert.equal(runner.results[0].passed, false);
    assert.match(runner.results[0].error ?? '', /503/);
    assert.deepEqual(rec.http.map((p) => [p.path, p.status]), [['/w', 200], ['/unavailable', 503]]);
    await client.request('POST', '/after');
    assert.equal(rec.http.at(-1)?.path, '/after');
  });

  it('retains final read evidence and restores recording when the final predicate throws', async () => {
    const rec = beginRecording();
    const runner = new TestRunner();
    let observations = 0;
    await crossGroupSuite({
      name: 'final predicate failure', write: { method: 'POST', path: '/w', expectStatus: 200 },
      read: { method: 'GET', path: '/r' },
      observed: () => { if (++observations === 2) throw new Error('final predicate failed'); return true; },
    })(runner, client);
    assert.equal(runner.results[0].passed, false);
    assert.equal(runner.results[0].error, 'final predicate failed');
    assert.equal(observations, 2);
    await client.request('POST', '/after');
    assert.deepEqual(rec.http.map((p) => p.path), ['/w', '/r', '/after']);
  });

  it('zero timeout makes one poll and one recorded read without sleeping', async () => {
    const runner = new TestRunner();
    await crossGroupSuite({
      name: 'zero', write: { method: 'POST', path: '/w', expectStatus: 200 },
      read: { method: 'GET', path: '/r' }, observed: shows('other'), timeoutMs: 0,
    })(runner, client);
    assert.equal(reads, 2);
    assert.match(runner.results[0].error ?? '', /within 0 ms/);
  });

  it('accepts timing boundaries and records an immediately visible write', async () => {
    const rec = beginRecording();
    const runner = new TestRunner();
    await crossGroupSuite({
      name: 'boundaries', write: { method: 'POST', path: '/w', expectStatus: 200 },
      read: { method: 'GET', path: '/r' }, observed: () => true,
      timeoutMs: 2 ** 31 - 1, intervalMs: 0,
    })(runner, client);
    assert.equal(runner.results[0].passed, true);
    assert.deepEqual(rec.http.map((p) => p.path), ['/w', '/r']);
  });

  it('nested pauses restore recording after a rejected operation', async () => {
    const rec = beginRecording();
    await assert.rejects(unrecorded(async () => {
      await unrecorded(async () => { await client.request('POST', '/inner'); });
      await client.request('POST', '/outer');
      throw new Error('poll transport failed');
    }), /poll transport failed/);
    await client.request('POST', '/after');
    assert.deepEqual(rec.http.map((p) => p.path), ['/after']);
  });

  it('benchmarks 1000 recorder pauses without timing thresholds', async (t) => {
    const rec = beginRecording();
    const start = performance.now();
    for (let i = 0; i < 1000; i++) assert.equal(await unrecorded(async () => i), i);
    t.diagnostic(`1000 recorder pauses: ${(performance.now() - start).toFixed(2)} ms (observational)`);
    await client.request('POST', '/after');
    assert.equal(rec.http.length, 1);
  });

  for (const field of ['timeoutMs', 'intervalMs'] as const) {
    for (const value of [-1, Number.NaN, Number.POSITIVE_INFINITY, 2 ** 31]) {
      it(`rejects invalid ${field}=${value} before writing`, async () => {
        const rec = beginRecording();
        const runner = new TestRunner();
        await crossGroupSuite({
          name: 'invalid timing', write: { method: 'POST', path: '/w', expectStatus: 200 },
          read: { method: 'GET', path: '/r' }, observed: () => true, [field]: value,
        })(runner, client);
        assert.equal(runner.results[0].passed, false);
        assert.match(runner.results[0].error ?? '', new RegExp(field));
        assert.equal(rec.http.length, 0);
      });
    }
  }
});
