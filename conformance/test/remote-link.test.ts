import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { describe, it } from 'node:test';
import { compareDirs, diff } from '../src/compare.ts';
import { canonicalWsFrames, normalize } from '../src/normalize.ts';

function peer(port: number, id: string, visitor: string) {
  const origin = `http://127.0.0.1:${port}`;
  const replace: Array<[string, string]> = [
    [origin, '<fed-host>'],
    [`127.0.0.1:${port}`, '<fed-host-addr>'],
    [id, '<fed-host-id>'],
    [id.slice(0, 12), '<fed-host-badge>'],
    [id.slice(0, 8), '<fed-host-fp8>'],
    [`@${visitor}`, '@<fed-visitor-fp8>'],
    [`[B:${visitor}wxyz]`, '[B:<fed-visitor-badge>]'],
  ];
  const value = {
    link: `${origin}/join/invite#octipus=${id}`,
    hostInstanceId: id,
    hostBadge: `[B:${id.slice(0, 12)}]`,
    hostUrl: `ws://127.0.0.1:${port}/federation`,
    memberHandle: `~conformance-user@${visitor}`,
    presenceUsername: `conformance-user [B:${visitor}wxyz]`,
    state: 'down',
  };
  return { replace, value };
}

describe('remote-link normalization boundaries', () => {
  it('normalizes overlapping peer literals before generic host substitutions', () => {
    const a = peer(43111, 'aaaaaaaa1111bbbb2222cccc3333dddd4444', 'abcd1234');
    const b = peer(43222, 'eeeeeeee5555ffff6666aaaa7777bbbb8888', 'efab5678');
    const generic: Array<[string, string]> = [['127.0.0.1', '<local>']];
    const left = normalize(a.value, { replace: [...a.replace, ...generic] });
    const right = normalize(b.value, { replace: [...b.replace, ...generic] });
    assert.deepEqual(left, right);
    assert.deepEqual(left, {
      link: '<fed-host>/join/invite#octipus=<fed-host-id>',
      hostInstanceId: '<fed-host-id>',
      hostBadge: '[B:<fed-host-badge>]',
      hostUrl: 'ws://<fed-host-addr>/federation',
      memberHandle: '~conformance-user@<fed-visitor-fp8>',
      presenceUsername: 'conformance-user [B:<fed-visitor-badge>]',
      state: 'down',
    });
  });

  it('keeps link state, role, invalid state types and unrelated hosts observable', () => {
    const { value, replace } = peer(43111, 'aaaaaaaa1111bbbb2222cccc3333dddd4444', 'abcd1234');
    const reference = normalize({ ...value, role: 'editor' }, { replace });
    for (const change of [{ state: 'up' }, { state: null }, { state: 0 }, { role: 'viewer' }, { hostUrl: 'ws://other.invalid/federation' },
      { presenceUsername: 'other-user [B:abcd1234wxyz]' }, { presenceUsername: 'conformance-user [B:abcd1234wxyq]' }]) {
      assert.ok(diff(reference, normalize({ ...value, role: 'editor', ...change }, { replace })).length > 0);
    }
  });

  it('does not reuse peer substitutions across independent contexts or mutate input', () => {
    const a = peer(43111, 'aaaaaaaa1111bbbb2222cccc3333dddd4444', 'abcd1234');
    const b = peer(43222, 'eeeeeeee5555ffff6666aaaa7777bbbb8888', 'efab5678');
    const before = structuredClone(a.value);
    normalize(a.value, { replace: a.replace });
    assert.deepEqual(a.value, before);
    assert.notDeepEqual(normalize(a.value, { replace: b.replace }), normalize(a.value, { replace: a.replace }));
  });

  it('preserves duplicate events and order within remote.event while removing heartbeat noise', () => {
    const ack = { dir: 'in', data: { type: 'remote.event', event: { type: 'pong' } } };
    const shutdown = { dir: 'in', data: { type: 'remote.event', event: { type: 'error', code: 'SERVER_SHUTDOWN' } } };
    const pong = { dir: 'in', data: { type: 'pong' } };
    assert.deepEqual(canonicalWsFrames([ack, pong, shutdown, shutdown]), [ack, shutdown, shutdown]);
    assert.ok(diff(canonicalWsFrames([ack, shutdown]), canonicalWsFrames([shutdown, ack])).length > 0);
    assert.ok(diff(canonicalWsFrames([ack, shutdown]), canonicalWsFrames([ack, shutdown, shutdown])).length > 0);
  });

  it('benchmarks 1000 isolated peer normalizations without flaky timing thresholds', (t) => {
    const { value, replace } = peer(43111, 'aaaaaaaa1111bbbb2222cccc3333dddd4444', 'abcd1234');
    const expected = normalize(value, { replace });
    const start = performance.now();
    for (let i = 0; i < 1000; i++) assert.deepEqual(normalize(value, { replace }), expected);
    t.diagnostic(`1000 peer normalizations: ${(performance.now() - start).toFixed(2)} ms (observational)`);
  });
});

describe('remote-link recording integration', () => {
  const recording = JSON.parse(readFileSync(new URL('../baseline/41-remote-link.json', import.meta.url), 'utf8'));

  it('records the forwarded space.subscribe: wrapped subscribed, then exactly one wrapped space.presence', () => {
    const joinCall = recording.http.find((call: { method: string; path: string }) => call.method === 'POST' && call.path === '/api/remote-spaces/join');
    const { id, spaceId } = joinCall.response.remoteSpace;
    const frames = recording.ws[0].frames;
    const inbound = frames.filter((frame: { dir: string; data: { type: string } }) => frame.dir === 'in' && frame.data.type.startsWith('remote.'));
    assert.deepEqual(inbound.map((frame: { data: unknown }) => frame.data), [
      { type: 'remote.event', remoteSpaceId: id, event: { type: 'subscribed', resources: [`space:${spaceId}`] } },
      {
        type: 'remote.event',
        remoteSpaceId: id,
        event: {
          type: 'event',
          event: {
            id: '<id:4>', source: 'rooms', timestamp: '<time>', type: 'space.presence',
            payload: { spaceId, members: [{ userId: '<uuid:5>', username: 'conformance-user [B:<fed-visitor-badge>]' }] },
          },
        },
      },
    ]);
    assert.deepEqual(frames.filter((frame: { dir: string; data: { type: string } }) => frame.dir === 'out' && frame.data.type === 'remote.frame').map((frame: { data: unknown }) => frame.data), [
      { type: 'remote.frame', remoteSpaceId: id, frame: { type: 'space.subscribe' } },
    ]);
    assert.ok(frames.some((frame: { dir: string; data: { code?: number } }) => frame.dir === 'close' && frame.data.code === 1000));
  });

  it('records successful join, wrapped pong acknowledgement, shutdown, link down and visiting cleanup', () => {
    assert.equal(recording.scenario, 'remote-link');
    assert.equal(recording.crash, null);
    assert.deepEqual(recording.unmatched, []);
    assert.equal(recording.tests.length, 6);
    assert.ok(recording.tests.every((test: { passed: boolean; error: unknown }) => test.passed && test.error === null));
    const joinCall = recording.http.find((call: { method: string; path: string }) => call.method === 'POST' && call.path === '/api/remote-spaces/join');
    assert.equal(joinCall.status, 201);
    const id = joinCall.response.remoteSpace.id;
    const inbound = recording.ws[1].frames.filter((frame: { dir: string; data: { type: string } }) => frame.dir === 'in' && frame.data.type.startsWith('remote.'));
    assert.deepEqual(inbound.map((frame: { data: unknown }) => frame.data), [
      { type: 'remote.event', remoteSpaceId: id, event: { type: 'pong', serverTime: '<time>' } },
      { type: 'remote.event', remoteSpaceId: id, event: { type: 'error', code: 'SERVER_SHUTDOWN', message: 'Server shutting down' } },
      { type: 'remote.link', remoteSpaceId: id, state: 'down' },
    ]);
    const forwarded = recording.ws[1].frames.filter((frame: { dir: string; data: { type: string } }) => frame.dir === 'out' && frame.data.type === 'remote.frame');
    assert.deepEqual(forwarded.map((frame: { data: unknown }) => frame.data), [
      { type: 'remote.frame', remoteSpaceId: id, frame: { type: 'ping' } },
    ]);
    const cleanup = recording.http.at(-1);
    assert.equal(cleanup.status, 200);
    assert.deepEqual(cleanup.request.settings, { 'federation.mode': 'off', 'federation.lanCidrs': [] });
  });

  it('directory comparison rejects malformed, duplicate and reordered link-close traffic', () => {
    const root = mkdtempSync(join(tmpdir(), 'remote-link-close-qa-'));
    try {
      for (const dir of ['baseline', 'run']) mkdirSync(join(root, dir));
      const path = (dir: string) => join(root, dir, '41-remote-link.json');
      const reference = { scenario: recording.scenario, ws: recording.ws };
      const before = JSON.stringify(reference);
      writeFileSync(path('baseline'), before);
      writeFileSync(path('run'), before);
      assert.equal(compareDirs(join(root, 'baseline'), join(root, 'run'), () => {}), 0);
      for (const kind of ['up', 'missing-state', 'null-state', 'outbound', 'duplicate-link', 'duplicate-shutdown', 'reordered']) {
        const changed = structuredClone(reference);
        const frames = changed.ws[1].frames;
        const linkIndex = frames.findIndex((frame: { data: { type: string } }) => frame.data.type === 'remote.link');
        const shutdownIndex = frames.findIndex((frame: { data: { event?: { code?: string } } }) => frame.data.event?.code === 'SERVER_SHUTDOWN');
        assert.ok(linkIndex > shutdownIndex && shutdownIndex >= 0, 'fixture must contain shutdown followed by link down');
        const link = frames[linkIndex];
        if (kind === 'up') link.data.state = 'up';
        if (kind === 'missing-state') delete link.data.state;
        if (kind === 'null-state') link.data.state = null;
        if (kind === 'outbound') link.dir = 'out';
        if (kind === 'duplicate-link') frames.splice(linkIndex, 0, structuredClone(link));
        if (kind === 'duplicate-shutdown') frames.splice(shutdownIndex, 0, structuredClone(frames[shutdownIndex]));
        if (kind === 'reordered') [frames[shutdownIndex], frames[linkIndex]] = [frames[linkIndex], frames[shutdownIndex]];
        writeFileSync(path('run'), JSON.stringify(changed));
        assert.equal(compareDirs(join(root, 'baseline'), join(root, 'run'), () => {}), 1, kind);
      }
      assert.equal(JSON.stringify(reference), before, 'mutations must stay isolated from the reference');
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  it('directory comparison rejects missing remote.link and changed shutdown payload', () => {
    const root = mkdtempSync(join(tmpdir(), 'remote-link-qa-'));
    try {
      for (const dir of ['baseline', 'run']) mkdirSync(join(root, dir));
      const path = (dir: string) => join(root, dir, '41-remote-link.json');
      const reference = { scenario: recording.scenario, ws: recording.ws };
      writeFileSync(path('baseline'), JSON.stringify(reference));
      writeFileSync(path('run'), JSON.stringify(reference));
      assert.equal(compareDirs(join(root, 'baseline'), join(root, 'run'), () => {}), 0);
      type Frame = { dir: string; data: { type: string; remoteSpaceId?: string; event?: { type?: string; code?: string; event?: { payload: { spaceId: string; members: Array<Record<string, unknown>> } } } } };
      const presenceOf = (frames: Frame[]) => (frames.find((frame) => frame.data.event?.event !== undefined) as Frame).data.event?.event?.payload as { spaceId: string; members: Array<Record<string, unknown>> };
      for (const kind of ['missing-presence', 'presence-error', 'presence-wrong-space', 'presence-member-name', 'presence-extra-member', 'presence-where', 'missing-subscribed']) {
        const changed = structuredClone(reference);
        const frames = changed.ws[0].frames as Frame[];
        if (kind === 'missing-presence') changed.ws[0].frames = frames.filter((frame) => frame.data.event?.event === undefined);
        if (kind === 'presence-error') (frames.find((frame) => frame.data.event?.event !== undefined) as Frame).data.event = { type: 'error', code: 'FORBIDDEN' };
        if (kind === 'presence-wrong-space') presenceOf(frames).spaceId = '<uuid:999>';
        if (kind === 'presence-member-name') presenceOf(frames).members[0].username = 'conformance-user [B:<fed-host-badge>]';
        if (kind === 'presence-extra-member') presenceOf(frames).members.push({ userId: '<uuid:6>', username: 'fed_host_admin' });
        if (kind === 'presence-where') presenceOf(frames).members[0].where = { kind: 'room', id: '<uuid:7>' };
        if (kind === 'missing-subscribed') changed.ws[0].frames = frames.filter((frame) => frame.data.event?.type !== 'subscribed');
        writeFileSync(path('run'), JSON.stringify(changed));
        assert.equal(compareDirs(join(root, 'baseline'), join(root, 'run'), () => {}), 1, kind);
      }
      for (const kind of ['missing-link', 'wrong-space', 'wrong-error']) {
        const changed = structuredClone(reference);
        const frames = changed.ws[1].frames;
        if (kind === 'missing-link') changed.ws[1].frames = frames.filter((frame: { data: { type: string } }) => frame.data.type !== 'remote.link');
        if (kind === 'wrong-space') frames.find((frame: { data: { type: string } }) => frame.data.type === 'remote.link').data.remoteSpaceId = '<uuid:999>';
        if (kind === 'wrong-error') frames.find((frame: { data: { event?: { code?: string } } }) => frame.data.event?.code === 'SERVER_SHUTDOWN').data.event.code = 'OTHER';
        writeFileSync(path('run'), JSON.stringify(changed));
        assert.equal(compareDirs(join(root, 'baseline'), join(root, 'run'), () => {}), 1, kind);
      }
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });
});
