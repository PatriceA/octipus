import assert from 'node:assert/strict';
import { once } from 'node:events';
import { readFileSync } from 'node:fs';
import { performance } from 'node:perf_hooks';
import { describe, it } from 'node:test';
import { WebSocketServer } from 'ws';
import { GatewayWSClient, type WsFrame } from '../node-reference/scripts/e2e/ws-client.ts';
import { diff } from '../src/compare.ts';
import { canonicalWsFrames, normalize } from '../src/normalize.ts';
import { checkPresenceIdentity } from '../src/remote-link-scenario.ts';

type Frame = { dir: string; data: Record<string, unknown> };
const baseline = JSON.parse(readFileSync(new URL('../baseline/41-remote-link.json', import.meta.url), 'utf8')) as {
  ws: Array<{ frames: Frame[] }>;
};
const stream = baseline.ws[0];
const wrapped = stream.frames.filter((f) => f.dir === 'in' && f.data.type === 'remote.event');
const ack = wrapped[0].data;
const presence = wrapped[1].data;

describe('QA: federated presence identity and lifecycle', () => {
  it('detects changed wrapper, subscription, member identity, close and event order', () => {
    const reference = { ws: [stream] };
    const changes: Array<[string, (value: typeof reference) => void]> = [
      ['ACK pointer', (v) => { v.ws[0].frames.find((f) => f.data.type === 'remote.event')!.data.remoteSpaceId = '<uuid:999>'; }],
      ['presence pointer', (v) => { v.ws[0].frames.filter((f) => f.data.type === 'remote.event')[1].data.remoteSpaceId = '<uuid:999>'; }],
      ['host member id', (v) => { const body = v.ws[0].frames.filter((f) => f.data.type === 'remote.event')[1].data.event as { event: { payload: { members: Array<{ userId: unknown }> } } }; body.event.payload.members[0].userId = '<uuid:999>'; }],
      ['missing member id', (v) => { const body = v.ws[0].frames.filter((f) => f.data.type === 'remote.event')[1].data.event as { event: { payload: { members: Array<{ userId?: unknown }> } } }; delete body.event.payload.members[0].userId; }],
      ['empty subscription', (v) => { const body = v.ws[0].frames.find((f) => f.data.type === 'remote.event')!.data.event as { resources: string[] }; body.resources = []; }],
      ['foreign subscription', (v) => { const body = v.ws[0].frames.find((f) => f.data.type === 'remote.event')!.data.event as { resources: string[] }; body.resources = ['space:<uuid:999>']; }],
      ['abnormal close', (v) => { v.ws[0].frames.find((f) => f.dir === 'close')!.data.code = 1006; }],
      ['missing close', (v) => { v.ws[0].frames = v.ws[0].frames.filter((f) => f.dir !== 'close'); }],
      ['event order', (v) => { const frames = v.ws[0].frames; const indexes = frames.flatMap((f, i) => f.data.type === 'remote.event' ? [i] : []); [frames[indexes[0]], frames[indexes[1]]] = [frames[indexes[1]], frames[indexes[0]]]; }],
      ['duplicate presence', (v) => { v.ws[0].frames.push(structuredClone(wrapped[1])); }],
    ];
    for (const [label, change] of changes) {
      const altered = structuredClone(reference);
      change(altered);
      assert.ok(diff(reference, altered).length, label);
    }
    assert.equal(diff(reference, structuredClone(reference)).length, 0);
  });

  it('replaces only identified bracketed badge literal; preserves malformed and unknown data', () => {
    const badge = '[B:abcdefghijkl]';
    const replace: Array<[string, string]> = [[badge, '[B:<fed-visitor-badge>]']];
    const reference = normalize({ username: `conformance-user ${badge}` }, { replace });
    for (const username of [
      'conformance-user [B:abcdefghijkm]',
      'conformance-user [B:abcdefghijk]',
      'conformance-user [B:abcdefghijklm]',
      'conformance-user [B:ABCDEFGHIJKL]',
      'other-user [B:abcdefghijkl]',
      'conformance-user abcdefghijkl',
      '', null, 0,
    ]) {
      assert.ok(diff(reference, normalize({ username }, { replace })).length, String(username));
    }
    const error = { type: 'remote.event', event: { type: 'error', code: 'FORBIDDEN', detail: 'keep-this' } };
    assert.deepEqual(normalize(error, { replace }), error);
  });

  it('checks raw presence identity against the host member list before normalization masks it', () => {
    const expected = { userId: '11111111-2222-4333-8444-555555555555', instanceId: 'abcd2345efghijklmnopqrstuv', handleName: 'conformance-user' };
    const member = { userId: expected.userId, username: 'conformance-user [B:abcd2345efgh]' };
    assert.equal(checkPresenceIdentity([member], expected), '[B:abcd2345efgh]');
    for (const [label, members] of [
      ['raw member uuid', [{ ...member, userId: '11111111-2222-4333-8444-555555555556' }]],
      ['host admin uuid', [{ ...member, userId: '99999999-2222-4333-8444-555555555555' }]],
      ['badge suffix', [{ ...member, username: 'conformance-user [B:abcd2345efgx]' }]],
      ['short badge', [{ ...member, username: 'conformance-user [B:abcd2345]' }]],
      ['handle name', [{ ...member, username: 'other-user [B:abcd2345efgh]' }]],
      ['place', [{ ...member, where: { kind: 'room' } }]],
      ['extra member', [member, { userId: '99999999-2222-4333-8444-555555555555', username: 'fed_host_admin' }]],
      ['no member', []],
    ] as const) {
      assert.throws(() => checkPresenceIdentity(members as never, expected), /^Error: presence members/, label);
    }
    // Both mutations survive as different raw values but normalize identically: only the raw check catches them.
    const masked = (userId: string, badge: string) => normalize({ userId, username: `conformance-user ${badge}` }, { replace: [[badge, '[B:<fed-visitor-badge>]']] });
    assert.deepEqual(masked(expected.userId, '[B:abcd2345efgh]'), masked('99999999-2222-4333-8444-555555555555', '[B:abcd2345efgx]'));
  });

  it('benchmarks 1000 isolated presence comparisons without a timing threshold', (t) => {
    const original = JSON.stringify(stream);
    const start = performance.now();
    for (let i = 0; i < 1000; i++) {
      const copy = structuredClone(stream);
      assert.deepEqual(canonicalWsFrames(copy.frames), canonicalWsFrames(stream.frames));
      assert.equal(diff(stream, copy).length, 0);
    }
    t.diagnostic(`1000 isolated presence comparisons: ${(performance.now() - start).toFixed(2)} ms (observational)`);
    assert.equal(JSON.stringify(stream), original);
  });

  for (const mode of ['buffered-presence', 'closed-before-presence'] as const) {
    it(`real gateway client lifecycle: ${mode}`, { timeout: 5000 }, async () => {
      const server = new WebSocketServer({ host: '127.0.0.1', port: 0 });
      let client: GatewayWSClient | undefined;
      try {
        await once(server, 'listening');
        const address = server.address();
        assert.ok(address && typeof address !== 'string');
        let closeObserved: Promise<unknown[]> | undefined;
        server.on('connection', (socket) => {
          closeObserved = once(socket, 'close');
          socket.on('message', (raw) => {
            const frame = JSON.parse(raw.toString()) as WsFrame;
            if (frame.type === 'auth') socket.send(JSON.stringify({ type: 'auth_ok', connectionId: 'qa-connection', userId: 'qa-user' }));
            if (frame.type !== 'remote.frame') return;
            assert.deepEqual(frame, { type: 'remote.frame', remoteSpaceId: ack.remoteSpaceId, frame: { type: 'space.subscribe', spaceId: 'qa-host-space' } });
            socket.send(JSON.stringify(ack));
            if (mode === 'closed-before-presence') {
              socket.close(1000, 'no presence fixture');
            } else {
              socket.send(JSON.stringify(presence));
              socket.send(JSON.stringify({ type: 'qa.barrier' }));
            }
          });
        });
        // Synthetic credential used solely by this isolated local protocol fixture.
        client = new GatewayWSClient({ url: `ws://127.0.0.1:${address.port}`, token: 'qa-fixture', skipAutoSubscribe: true });
        await client.connect();
        client.send({ type: 'remote.frame', remoteSpaceId: ack.remoteSpaceId, frame: { type: 'space.subscribe', spaceId: 'qa-host-space' } });
        const remote = (f: WsFrame) => f.type === 'remote.event';
        assert.deepEqual(await client.waitFor(remote, 1000), ack);
        if (mode === 'closed-before-presence') {
          await assert.rejects(client.waitFor(remote, 1000), /^Error: WS closed while waiting$/);
        } else {
          // Barrier proves presence is already buffered; no sleeps or timing masks.
          await client.waitFor((f) => f.type === 'qa.barrier', 1000);
          assert.deepEqual(await client.waitFor(remote, 1000), presence);
          const closed = assert.rejects(client.waitFor(remote, 1000), /^Error: WS closed while waiting$/);
          client.close();
          await closed;
        }
        assert.ok(closeObserved);
        const [code] = await closeObserved;
        assert.equal(code, 1000);
        assert.equal(client.isOpen, false);
        assert.throws(() => client!.send({ type: 'ping' }), /^Error: WS is not open$/);
      } finally {
        client?.close();
        for (const socket of server.clients) socket.terminate();
        await new Promise<void>((resolve, reject) => server.close((err) => err ? reject(err) : resolve()));
      }
    });
  }
});
