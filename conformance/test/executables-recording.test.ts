import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { performance } from 'node:perf_hooks';
import { it } from 'node:test';
import { compareDirs, diff } from '../src/compare.ts';
import { FIXTURE_TOOLS, HOST_TOOLS } from '../src/executables.ts';
import { normalize, sortUnorderedArrays } from '../src/normalize.ts';

interface Tool { name: string; path: string; resolvedPath: string }
interface Recording {
  http: Array<{ method: string; path: string; status: number; response: { discovered?: Tool[] } }>;
}
const baseline = JSON.parse(readFileSync(new URL('../baseline/32-settings-native.json', import.meta.url), 'utf8')) as Recording;
const discoveryIndex = baseline.http.findIndex((pair) => Array.isArray(pair.response?.discovered));
assert.ok(discoveryIndex >= 0, 'settings baseline must retain discovery traffic');

function normalized(recording: Recording): unknown {
  return normalize({ ...recording, http: sortUnorderedArrays(recording.http, false) }, { replace: [] });
}

it('settings recording retains boundary tools, shadow precedence and symlink identity', () => {
  const pair = baseline.http[discoveryIndex];
  assert.equal(pair.method, 'GET');
  assert.equal(pair.path, '/api/settings/cli-tools');
  assert.equal(pair.status, 200);
  const tools = pair.response.discovered as Tool[];
  assert.equal(new Set(tools.map((tool) => tool.name)).size, tools.length);
  for (const name of FIXTURE_TOOLS) assert.equal(tools.filter((tool) => tool.name === name).length, 1, name);
  for (const tool of tools) {
    const fixture = FIXTURE_TOOLS.includes(tool.name);
    assert.ok(fixture || tool.name === 'node' || HOST_TOOLS.some((name) => name === tool.name), tool.name);
    assert.equal(tool.path, `<work>/${fixture ? 'cli-fixture' : 'bin'}/${tool.name}`);
    assert.equal(tool.resolvedPath, tool.name === 'conformance-link' ? '<work>/cli-fixture/conformance-tool' : tool.path);
  }
});

it('serialized settings comparison detects discovery field loss, content, order and neighboring response drift', () => {
  const root = mkdtempSync(join(tmpdir(), 'executable-recording-'));
  try {
    const before = join(root, 'baseline');
    const after = join(root, 'run');
    mkdirSync(before);
    mkdirSync(after);
    const name = '32-settings-native.json';
    writeFileSync(join(before, name), JSON.stringify(normalized(baseline)));
    const compare = (recording: Recording) => {
      writeFileSync(join(after, name), JSON.stringify(normalized(recording)));
      const messages: string[] = [];
      return { failed: compareDirs(before, after, (message) => messages.push(message)), messages: messages.join('\n') };
    };
    assert.equal(compare(structuredClone(baseline)).failed, 0);
    const mutations: Array<(pair: Recording['http'][number]) => void> = [
      (pair) => { delete pair.response.discovered; },
      (pair) => { pair.response.discovered = []; },
      (pair) => { pair.response.discovered?.pop(); },
      (pair) => { pair.response.discovered?.push({ name: 'host-leak', path: '/usr/bin/host-leak', resolvedPath: '/usr/bin/host-leak' }); },
      (pair) => { (pair.response.discovered as Tool[])[0].name = 'changed-name'; },
      (pair) => { (pair.response.discovered as Tool[])[0].path = '<work>/cli-fixture/bash'; },
      (pair) => { (pair.response.discovered as Tool[])[0].resolvedPath = '/usr/bin/bash'; },
      (pair) => { pair.response.discovered?.reverse(); },
      (pair) => { pair.status = 500; },
    ];
    for (const [index, mutate] of mutations.entries()) {
      const changed = structuredClone(baseline);
      mutate(changed.http[discoveryIndex]);
      const result = compare(changed);
      assert.equal(result.failed, 1, `mutation ${index}`);
      assert.ok(result.messages.includes(`$.http[${discoveryIndex}].${index === mutations.length - 1 ? 'status' : 'response.discovered'}`), result.messages);
    }
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

it('benchmarks isolated discovery normalization and comparison without timing thresholds', (t) => {
  const pair = baseline.http[discoveryIndex];
  const expected = normalize(pair, { replace: [] });
  const start = performance.now();
  for (let i = 0; i < 1000; i++) {
    assert.deepEqual(diff(expected, normalize(structuredClone(pair), { replace: [] })), []);
  }
  t.diagnostic(`1000 isolated executable discovery normalizations and comparisons: ${(performance.now() - start).toFixed(2)} ms (observational)`);
});
