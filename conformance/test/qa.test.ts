import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { describe, it } from 'node:test';
import { compareDirs, diff } from '../src/compare.ts';
import { startFakeProvider } from '../src/fake-provider.ts';
import { normalize, normalizeRow } from '../src/normalize.ts';
import { SCENARIOS } from '../src/scenarios.ts';

describe('QA: scenario inventory and benchmark', () => {
  it('maps every reference E2E suite exactly once without dropping scenarios', () => {
    const files = readdirSync(new URL('../node-reference/scripts/e2e/tests/', import.meta.url)).filter((file) => file.endsWith('.ts')).map((file) => file.slice(0, -3)).sort();
    const names = SCENARIOS.map((scenario) => scenario.name);
    assert.equal(new Set(names).size, names.length);
    assert.deepEqual(names.filter((name) => !['model-setup', 'mcp-tools', 'notifications-native', 'notifications-tenancy', 'settings-native', 'persona-native', 'notes-native', 'tasks-native', 'skills-native', 'knowledge-native', 'audit-native', 'vault-native', 'gateway-native', 'remote-link', 'shell-native', 'history-native', 'channels-native', 'mcp-native', 'documents-native', 'voice-recording', 'models-recording', 'mail-recording', 'spaces-recording', 'admin-recording', 'remaining-recording', 'agents-recording', 'artifacts-recording', 'settings-leftovers', 'artifact-engines', 'plugins-recording', 'health-native'].includes(name)).sort(), files);
    assert.equal(files.length, 27);
  });

  it('benchmarks normalization and diff of 1000 nested API records', (t) => {
    const input = Array.from({ length: 1000 }, (_, index) => ({ count: index, text: `message ${index}`, data: { ok: true, values: [1, 2, 3] } }));
    const start = performance.now();
    const output = normalize(input, { replace: [] });
    assert.deepEqual(diff(input, output), []);
    t.diagnostic(`normalize + diff: 1000 records, ${(performance.now() - start).toFixed(2)} ms (observational; no timing threshold)`);
  });
});

describe('QA: comparison completeness', () => {
  it('rejects missing baseline scenarios even when another scenario matches', () => {
    const root = mkdtempSync(join(tmpdir(), 'conformance-qa-'));
    try {
      for (const dir of ['baseline', 'run']) mkdirSync(join(root, dir));
      for (const dir of ['baseline', 'run']) writeFileSync(join(root, dir, '00-boot.json'), '{}');
      writeFileSync(join(root, 'baseline', '01-auth.json'), '{}');
      const lines: string[] = [];
      assert.equal(compareDirs(join(root, 'baseline'), join(root, 'run'), (line) => lines.push(line)), 1);
      assert.ok(lines.some((line) => line.includes('01-auth.json') && line.includes('missing')));
      writeFileSync(join(root, 'run', '01-auth.json'), '{}');
      assert.equal(compareDirs(join(root, 'baseline'), join(root, 'run'), () => {}), 0);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  it('rejects an empty baseline rather than accepting an empty boot recording', () => {
    const root = mkdtempSync(join(tmpdir(), 'conformance-qa-'));
    try {
      for (const dir of ['baseline', 'run']) mkdirSync(join(root, dir));
      writeFileSync(join(root, 'run', '00-boot.json'), '{}');
      assert.equal(compareDirs(join(root, 'baseline'), join(root, 'run'), () => {}), 1);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });
});

describe('QA: normalization preserves data', () => {
  it('preserves own __proto__ keys and their changes, including DB JSON', () => {
    const input = JSON.parse('{"__proto__":{"value":"alpha"},"constructor":"plain"}') as Record<string, unknown>;
    const output = normalize(input, { replace: [] });
    assert.equal(JSON.stringify(output), JSON.stringify(input));
    assert.ok(diff(output, normalize(JSON.parse('{"__proto__":{"value":"beta"},"constructor":"plain"}'), { replace: [] })).length);
    assert.equal(JSON.stringify(normalizeRow('data', input, { replace: [] })), JSON.stringify(input));
    assert.equal(Object.getPrototypeOf(output), Object.prototype);
  });

  it('does not mutate DB rows when dropping concurrent-only JSON paths', () => {
    const row = { context: { activeAgentId: 'agent1', currentTopic: 'data', mode: 'safe' } };
    const original = structuredClone(row);
    assert.deepEqual(normalizeRow('sessions', row, { replace: [], afterConcurrent: true }), { context: { mode: 'safe' } });
    assert.deepEqual(row, original);
    assert.deepEqual(normalizeRow('sessions', row, { replace: [] }), original);
  });
});

describe('QA: provider errors remain visible to scenario runner', () => {
  it('answers LiteLLM liveness probes and records the request', async () => {
    const provider = await startFakeProvider();
    try {
      const response = await fetch(`${provider.url}/v1/health/liveliness`);
      assert.equal(response.status, 200);
      assert.deepEqual(await response.json(), { status: 'ok' });
      assert.equal(provider.unmatched.length, 0);
      assert.deepEqual(provider.log, [{ api: 'health', path: '/v1/health/liveliness', model: '', rule: null }]);
    } finally {
      await provider.close();
    }
  });

  it('serves LiteLLM discovery metadata and records the request', async () => {
    const provider = await startFakeProvider({ models: ['fake-model'], rules: [] });
    try {
      const response = await fetch(`${provider.url}/v1/model/info`);
      assert.equal(response.status, 200);
      assert.deepEqual(await response.json(), { data: [{ model_name: 'fake-model', litellm_params: { model: 'openai/fake-model' } }] });
      assert.equal(provider.unmatched.length, 0);
      assert.deepEqual(provider.log, [{ api: 'models', path: '/v1/model/info', model: '', rule: null }]);
    } finally {
      await provider.close();
    }
  });

  for (const method of ['GET', 'POST', 'DELETE']) {
    it(`records unknown ${method} routes as unmatched`, async () => {
      const provider = await startFakeProvider();
      try {
        const response = await fetch(`${provider.url}/unexpected`, { method, ...(method === 'POST' ? { body: '{}' } : {}) });
        assert.equal(response.status, 404);
        assert.equal(provider.unmatched.length, 1);
        assert.equal(provider.unmatched[0].path, '/unexpected');
        assert.equal(provider.log.length, 1);
      } finally {
        await provider.close();
      }
    });
  }

  it('records invalid JSON and rejects it without consuming a scripted reply', async () => {
    const provider = await startFakeProvider({ rules: [{ times: 1, reply: { text: 'still available' } }] });
    try {
      const response = await fetch(`${provider.url}/v1/chat/completions`, { method: 'POST', body: '{bad' });
      assert.equal(response.status, 400);
      assert.equal(provider.unmatched.length, 1);
      const valid = await fetch(`${provider.url}/v1/chat/completions`, { method: 'POST', body: '{"model":"m","messages":[]}' });
      assert.equal(valid.status, 200);
      assert.match(await valid.text(), /still available/);
    } finally {
      await provider.close();
    }
  });
});
