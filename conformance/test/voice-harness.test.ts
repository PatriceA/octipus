import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import type { AddressInfo } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { compareDirs } from '../src/compare.ts';
import { beginRecording, endRecording, installRecorder, unrecordedFetch } from '../src/recorder.ts';

test('scenario selection remains strict about missing, changed and invalid recordings', () => {
  const root = mkdtempSync(join(tmpdir(), 'voice-compare-'));
  const baseline = join(root, 'baseline');
  const run = join(root, 'run');
  try {
    mkdirSync(baseline);
    mkdirSync(run);
    writeFileSync(join(baseline, '01-earlier.json'), '{"old":true}');
    writeFileSync(join(baseline, '47-voice-recording.json'), '{"voice":true}');
    writeFileSync(join(run, '47-voice-recording.json'), '{"voice":true}');
    assert.equal(compareDirs(baseline, run, () => {}, 40, ['47-voice-recording.json']), 0);
    assert.equal(compareDirs(baseline, run, () => {}), 1);
    assert.equal(compareDirs(baseline, run, () => {}, 40, ['48-missing.json']), 1);
    writeFileSync(join(run, '47-voice-recording.json'), '{"voice":false}');
    assert.equal(compareDirs(baseline, run, () => {}, 40, ['47-voice-recording.json']), 1);
    for (const files of [[], ['../47-voice-recording.json'], ['index.json']]) {
      assert.throws(() => compareDirs(baseline, run, () => {}, 40, files), /invalid scenario recording selection/);
    }
  } finally { rmSync(root, { recursive: true, force: true }); }
});

test('reinstalling the recorder for a fresh backend records once and preserves unrecorded fetch', async () => {
  const fetchBefore = globalThis.fetch;
  const wsBefore = globalThis.WebSocket;
  const servers = [createServer((_req, res) => res.end('{"origin":1}')), createServer((_req, res) => res.end('{"origin":2}'))];
  try {
    for (const server of servers) {
      await new Promise<void>((resolve, reject) => {
        server.once('error', reject);
        server.listen(0, '127.0.0.1', resolve);
      });
    }
    const origins = servers.map((s) => 'http://127.0.0.1:' + (s.address() as AddressInfo).port);
    installRecorder(origins[0]);
    installRecorder(origins[1]);
    const rec = beginRecording();
    await (await fetch(origins[0] + '/old')).text();
    await (await fetch(origins[1] + '/new')).text();
    await (await unrecordedFetch(origins[1] + '/poll')).text();
    assert.equal(rec.http.length, 1);
    assert.equal(rec.http[0].path, '/new');
    assert.deepEqual(rec.http[0].response, { origin: 2 });
  } finally {
    endRecording();
    globalThis.fetch = fetchBefore;
    globalThis.WebSocket = wsBefore;
    await Promise.all(servers.map((server) => new Promise<void>((resolve, reject) => {
      server.closeAllConnections();
      server.close((error) => error ? reject(error) : resolve());
    })));
  }
});
