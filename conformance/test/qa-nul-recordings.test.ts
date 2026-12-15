import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { performance } from 'node:perf_hooks';
import { describe, it } from 'node:test';
import { diff } from '../src/compare.ts';

interface Http {
  method: string;
  path: string;
  status: number;
  request: unknown;
  response: { error?: string; code?: string };
}
interface Recording { crash: unknown; http: Http[]; tests: Array<{ passed: boolean }> }
function recording(name: string): Recording {
  return JSON.parse(readFileSync(new URL(`../baseline/${name}.json`, import.meta.url), 'utf8')) as Recording;
}
const isNul = (h: Http) => h.path.includes('%00') || JSON.stringify(h.request).includes('\\u0000');

describe('QA: native vault and tool-execute NUL recordings', () => {
  it('retains all five vault NUL locations and their recorded Node errors', () => {
    const b = recording('39-vault-native');
    assert.equal(b.crash, null);
    assert.ok(b.tests.every((t) => t.passed));
    const requests = b.http.filter(isNul);
    assert.equal(requests.length, 5);
    assert.deepEqual(requests.map((h) => [h.method, h.path]), [
      ['GET', '/api/vault?workspaceId=%00'],
      ['POST', '/api/vault'],
      ['POST', '/api/vault'],
      ['PATCH', '/api/vault/%00'],
      ['DELETE', '/api/vault/a%00b'],
    ]);
    for (const h of requests) {
      assert.equal(h.status, 500);
      assert.deepEqual(h.response, { error: 'Internal server error' });
    }
    assert.ok(JSON.stringify(requests[1].request).includes('conf_vault_nul\\u0000'));
    assert.ok(JSON.stringify(requests[2].request).includes('a\\u0000b'));
  });

  it('separates invalid arguments from encoded-NUL function lookup responses', () => {
    const b = recording('42-shell-native');
    assert.equal(b.crash, null);
    assert.ok(b.tests.every((t) => t.passed));
    const requests = b.http.filter(isNul);
    assert.equal(requests.length, 5);
    for (const tool of ['shell', 'filesystem']) {
      const encoded = requests.find((h) => h.path.includes(`/tools/${tool}/`) && h.path.includes('%00'));
      assert.ok(encoded);
      assert.equal(encoded.status, 200);
      assert.ok(encoded.response.error?.includes('\u0000'));
      assert.ok(encoded.response.error?.endsWith("' not found"));
      const invalid = requests.filter((h) => h.path.includes(`/tools/${tool}/`) && !h.path.includes('%00'));
      assert.equal(invalid.length, tool === 'shell' ? 2 : 1);
      for (const h of invalid) {
        assert.equal(h.status, 400);
        assert.equal(h.response.code, 'tool_execution_failed');
        assert.ok(h.response.error?.startsWith('Tool execution failed:'));
      }
    }
  });

  it('detects missing requests, altered statuses and lost NUL payloads in isolated comparisons', (t) => {
    const requests = recording('42-shell-native').http.filter(isNul);
    const original = JSON.stringify(requests);
    const start = performance.now();
    for (let i = 0; i < 1000; i++) {
      const changed = structuredClone(requests);
      assert.deepEqual(diff(requests, changed), []);
      changed[i % changed.length].status = 418;
      assert.ok(diff(requests, changed).length > 0);
    }
    assert.ok(diff(requests, requests.slice(1)).length > 0);
    assert.ok(diff(requests, JSON.parse(original.replaceAll('\\u0000', ''))).length > 0);
    assert.equal(JSON.stringify(requests), original);
    t.diagnostic(`1000 isolated NUL recording comparisons: ${(performance.now() - start).toFixed(2)} ms (observational)`);
  });
});
