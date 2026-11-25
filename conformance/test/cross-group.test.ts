import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import type { AddressInfo } from 'node:net';
import { after, before, describe, it } from 'node:test';
import { APIClient } from '../../scripts/e2e/client.ts';
import { TestRunner } from '../../scripts/e2e/runner.ts';
import { crossGroupSuite } from '../src/cross-group.ts';
import { beginRecording, endRecording, installRecorder } from '../src/recorder.ts';

// A dependant that shows the write only on its third read, as Node does after a NOTIFY round trip.
let reads = 0;
const server = createServer((req, res) => {
  res.setHeader('content-type', 'application/json');
  if (req.method === 'POST') res.end('{"ok":true}');
  else res.end(JSON.stringify({ value: ++reads >= 3 ? 'new' : 'old' }));
});
const realFetch = globalThis.fetch;
let client: APIClient;

before(async () => {
  await new Promise<void>((done) => server.listen(0, '127.0.0.1', done));
  const origin = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
  installRecorder(origin);
  client = new APIClient(origin);
});
after(() => {
  globalThis.fetch = realFetch;
  server.close();
});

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
});
