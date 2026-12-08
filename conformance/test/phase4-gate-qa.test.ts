import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { performance } from 'node:perf_hooks';
import { test } from 'node:test';
import { type NativeRegistry, httpOperations } from '../src/coverage.ts';

const root = resolve(import.meta.dirname, '../..');
const api: { paths: Record<string, Record<string, { tags: string[] }>> } = JSON.parse(readFileSync(resolve(root, 'contract/openapi.json'), 'utf8'));
const registry: NativeRegistry = JSON.parse(readFileSync(resolve(root, 'rust/crates/octipus-api/native-routes.json'), 'utf8'));
const handoff = readFileSync(resolve(root, 'docs/handoffs/05b0b511.md'), 'utf8');
const shape = (path: string) => path.replace(/\{[^}]+\}/g, '{}');

// Match complete route templates. A native filesystem/shell tool execution
// must not turn every toolId into a native operation in the proxy inventory.
function inventory(reg: NativeRegistry) {
  const native = new Set(reg.routes.map((r) => `${r.method.toUpperCase()} ${shape(r.path)}`));
  return httpOperations(api).map((op) => {
    const [method, path] = op.split(' ');
    const tag: string = api.paths[path][method.toLowerCase()].tags[0];
    return { op, tag, native: native.has(`${method} ${shape(path)}`) };
  });
}

function documented(text: string) {
  const groups = new Map<string, { native: number; total: number; owner?: string }>();
  const counts = (value: string) => [...value.matchAll(/`?([a-z_][\w.-]*)`? (\d+)/g)];
  const full = text.split('### Fully native (15 groups)')[1]?.split('### Partly native')[0] ?? '';
  for (const [, tag, n] of counts(full)) groups.set(tag, { native: Number(n), total: Number(n) });
  const partial = text.split('### Partly native (10 groups)')[1]?.split('### Fully proxied')[0] ?? '';
  for (const row of partial.split('\n')) {
    const match = row.match(/^\| ([\w.-]+) \| (\d+)\/(\d+) \|/);
    if (!match) continue;
    const owner = row.split('|').at(-2)?.match(/`([a-f0-9]{8})`/)?.[1];
    groups.set(match[1], { native: Number(match[2]), total: Number(match[3]), owner });
  }
  const deferred = text.split('### Fully proxied, explicitly deferred')[1]?.split('## Gate record')[0] ?? '';
  for (const row of deferred.split('\n')) {
    const owner = row.match(/`([a-f0-9]{8})`/)?.[1];
    if (!owner) continue;
    for (const [, tag, n] of counts(row.split('|')[1] ?? row)) {
      assert.ok(!groups.has(tag), `duplicate documented group: ${tag}`);
      groups.set(tag, { native: 0, total: Number(n), owner });
    }
  }
  return groups;
}

function mismatches(text: string, reg = registry) {
  const docs = documented(text);
  const actual = new Map<string, { native: number; total: number }>();
  for (const op of inventory(reg)) {
    const group = actual.get(op.tag) ?? { native: 0, total: 0 };
    group.total++;
    if (op.native) group.native++;
    actual.set(op.tag, group);
  }
  return [...actual].flatMap(([tag, value]) => {
    const doc = docs.get(tag);
    if (!doc) return [`${tag}: undocumented`];
    if (value.native !== doc.native || value.total !== doc.total) return [`${tag}: count mismatch`];
    return value.native < value.total && !doc.owner ? [`${tag}: missing owner`] : [];
  }).concat([...docs.keys()].filter((tag) => !actual.has(tag)).map((tag) => `${tag}: unknown group`));
}

test('Phase 4 proxy handoff accounts for every contract operation and deferred owner', () => {
  const ops = inventory(registry);
  assert.equal(ops.length, 797);
  assert.equal(new Set(ops.map((op) => op.op)).size, ops.length);
  assert.equal(ops.filter((op) => op.native).length, 175);
  assert.equal(ops.filter((op) => !op.native).length, 622);
  assert.deepEqual(mismatches(handoff), []);
});

test('gate inventory detects removed routes, missing owners and unknown documented groups', () => {
  const reg = structuredClone(registry);
  reg.routes = reg.routes.filter((r) => r.path !== '/api/settings/batch');
  assert.ok(mismatches(handoff, reg).includes('settings: count mismatch'));
  assert.ok(mismatches(handoff.replace('| channels 8 | `f3d28736`', '| channels 8 | missing')).includes('channels: undocumented'));
  assert.ok(mismatches(handoff.replace('companion 19,', 'invented 1, companion 19,')).includes('invented: unknown group'));
  assert.ok(mismatches(handoff.replaceAll('| `2f82d1dd` 4h |', '| missing |')).includes('vault: missing owner'));
});

test('tool execution specializations leave generic execution and other methods proxied', () => {
  const ops = inventory(registry);
  const execute = ops.find((op) => op.op === 'POST /api/tools/{toolId}/tools/{toolName}/execute');
  assert.ok(execute);
  assert.equal(execute.native, false);
  assert.equal(ops.find((op) => op.op === 'GET /api/settings')?.native, true);
  assert.equal(ops.find((op) => op.op === 'POST /api/notes/{id}/todos')?.native, false);
});

test('vault configuration and knowledge ingestion retain explicit deferred ownership', () => {
  const ops = inventory(registry);
  for (const op of [
    'PUT /api/vault/{id}/login', 'PUT /api/vault/{id}/api-connection', 'POST /api/vault/{id}/api-certificate',
    'POST /api/knowledge/index', 'POST /api/knowledge/cleanup', 'DELETE /api/knowledge/{id}',
  ]) assert.equal(ops.find((entry) => entry.op === op)?.native, false, op);
  assert.equal(documented(handoff).get('vault')?.owner, '2f82d1dd');
  assert.equal(documented(handoff).get('knowledge')?.owner, '2f82d1dd');
});

test('benchmarks complete proxy inventory and owner reconciliation without timing thresholds', (t) => {
  const before = JSON.stringify(registry);
  const started = performance.now();
  for (let i = 0; i < 100; i++) assert.deepEqual(mismatches(handoff), []);
  assert.equal(JSON.stringify(registry), before);
  t.diagnostic(`100 reconciliations of 797 operations: ${(performance.now() - started).toFixed(2)} ms (observational)`);
});
