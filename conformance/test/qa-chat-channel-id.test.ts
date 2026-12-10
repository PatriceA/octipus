import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { performance } from 'node:perf_hooks';
import { describe, it } from 'node:test';
import { compareDirs } from '../src/compare.ts';
import { normalize, normalizeTables } from '../src/normalize.ts';

const API = '11111111-1111-4111-8111-111111111111';
const CHAT = '22222222-2222-4222-8222-222222222222';
const MESSAGE = '33333333-3333-4333-8333-333333333333';
const ctx = () => ({ replace: [], ids: new Map<string, string>() });
const raw = (channel: string) => ({
  sessions: [
    { id: API, channel_id: 'api', channel_type: 'api', title: 'API session' },
    { id: CHAT, channel_id: channel, channel_type: 'webchat', title: 'Chat session' },
  ],
  messages: [{ id: MESSAGE, session_id: CHAT, content: 'hello' }],
});

describe('QA: digit-free webchat channel ids', () => {
  it('labels hex-only ids and digit-bearing variants with stable, distinct references', () => {
    const channels = [...'abcdef'].map((c) => `chat-${c.repeat(8)}`);
    for (let i = 0; i < 8; i++) channels.push(`chat-${'a'.repeat(i)}0${'f'.repeat(7 - i)}`);
    for (const channel of [...channels, 'chat-abcdefab']) {
      assert.deepEqual(normalize({ channelId: channel, channel_id: channel, parentId: 'chat-fedcbafe' }, ctx()),
        { channelId: '<id:1>', channel_id: '<id:1>', parentId: '<id:2>' }, channel);
    }
  });

  it('preserves malformed digit-free lookalikes, named ids, and values outside id keys', () => {
    for (const channel of ['', 'chat-', 'chat-abcdefa', 'chat-abcdefabc', 'chat-abcdefag', 'chat-ABCDEFAB',
      'CHAT-abcdefab', 'xchat-abcdefab', 'chat-abcdefabx', ' chat-abcdefab', 'chat-abcdefab ', 'chat-abc_defa', 'filesystem', 'fake-model']) {
      assert.deepEqual(normalize({ channel_id: channel }, ctx()), { channel_id: channel });
    }
    assert.deepEqual(normalize({ channel_id: null, channelId: 7, description: 'chat-abcdefab', name: 'chat-abcdefab' }, ctx()),
      { channelId: 7, channel_id: null, description: 'chat-abcdefab', name: 'chat-abcdefab' });
  });

  it('canonicalizes session rows and message references across hex draws and physical row orders', () => {
    const expected = normalizeTables(raw('chat-55122d47'), ctx()).tables;
    for (const channel of ['chat-aaaaaaaa', 'chat-ffffffff', 'chat-abcdefab', 'chat-00000000']) {
      for (const reverse of [false, true]) {
        const input = raw(channel);
        if (reverse) input.sessions.reverse();
        const before = structuredClone(input);
        input.sessions.forEach(Object.freeze);
        Object.freeze(input.sessions);
        assert.deepEqual(normalizeTables(input, ctx()).tables, expected);
        assert.deepEqual(input, before, 'normalization must not mutate rows');
      }
    }
    const sessions = expected.sessions as Array<{ channel_id: string; id: string }>;
    assert.match(sessions[0].channel_id, /^<id:\d+>$/);
    assert.equal(sessions[1].channel_id, 'api');
    assert.equal((expected.messages[0] as { session_id: string }).session_id, sessions[0].id);
  });

  it('retains existing labels across later snapshots without leaking state between runs', () => {
    const series = (channel: string) => {
      const input = raw(channel);
      const first = normalizeTables(input, ctx());
      const saved = [...first.ids];
      input.sessions.reverse();
      const second = normalizeTables(input, ctx(), first.ids);
      assert.deepEqual([...first.ids], saved, 'known labels must remain unchanged');
      assert.deepEqual(second.tables, first.tables);
      return second.tables;
    };
    assert.deepEqual(series('chat-abcdefab'), series('chat-55122d47'));
    assert.deepEqual(normalizeTables({ sessions: [], messages: [] }, ctx()).tables, { messages: [], sessions: [] });
  });

  it('keeps missing rows, changed content, named channels, and wrong references visible', () => {
    const expected = normalizeTables(raw('chat-abcdefab'), ctx()).tables;
    const wrongRef = raw('chat-fedcbafe');
    wrongRef.messages[0].session_id = API;
    const changed = raw('chat-fedcbafe');
    changed.messages[0].content = 'changed';
    const missing = raw('chat-fedcbafe');
    missing.sessions.pop();
    for (const input of [wrongRef, changed, missing, raw('filesystem')]) {
      assert.notDeepEqual(normalizeTables(input, ctx()).tables, expected);
    }
  });

  it('compares recording files and session digests equally while detecting semantic changes', () => {
    const root = mkdtempSync(join(tmpdir(), 'qa-chat-id-'));
    try {
      const recording = (channel: string, content = 'hello') => {
        const input = raw(channel);
        input.messages[0].content = content;
        const tables = normalizeTables(input, ctx()).tables;
        return { db: Object.fromEntries(Object.entries(tables).map(([name, rows]) => [name, {
          count: rows.length, sha: createHash('sha256').update(JSON.stringify(rows)).digest('hex').slice(0, 16), rows,
        }])) };
      };
      for (const name of ['node', 'rust']) mkdirSync(join(root, name));
      writeFileSync(join(root, 'node', '18-chat.json'), JSON.stringify(recording('chat-55122d47')));
      writeFileSync(join(root, 'rust', '18-chat.json'), JSON.stringify(recording('chat-abcdefab')));
      assert.equal(compareDirs(join(root, 'node'), join(root, 'rust'), () => {}), 0);
      writeFileSync(join(root, 'rust', '18-chat.json'), JSON.stringify(recording('chat-abcdefab', 'changed')));
      assert.equal(compareDirs(join(root, 'node'), join(root, 'rust'), () => {}), 1);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  it('benchmarks 1000 isolated session snapshot normalizations without a timing threshold', (t) => {
    const start = performance.now();
    const expected = normalizeTables(raw('chat-55122d47'), ctx()).tables;
    for (let i = 0; i < 1000; i++) {
      assert.deepEqual(normalizeTables(raw(i % 2 ? 'chat-abcdefab' : 'chat-fedcbafe'), ctx()).tables, expected);
    }
    t.diagnostic(`1000 isolated session snapshots: ${(performance.now() - start).toFixed(2)} ms (observational)`);
  });
});
