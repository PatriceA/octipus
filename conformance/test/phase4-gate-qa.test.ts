import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { performance } from 'node:perf_hooks';
import { test } from 'node:test';
import { type NativeRegistry, httpOperations } from '../src/coverage.ts';

type Api = { paths: Record<string, Record<string, { tags: string[] }>> };
const root = resolve(import.meta.dirname, '../..');
// The handoff records the proxy table at the gate commit. Read contract and
// registry from that commit so later approved native flips do not rewrite history.
const GATE = '7942b88f15b61f15c20a69411bcfdd9ef1bccf0f';
function atGate(path: string): string {
  try {
    return execFileSync('git', ['show', `${GATE}:${path}`], { cwd: root, encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 });
  } catch (error) {
    throw new Error(`cannot read ${path} at gate commit ${GATE}: ${(error as Error).message}`);
  }
}
const api: Api = JSON.parse(atGate('contract/openapi.json'));
const registry: NativeRegistry = JSON.parse(atGate('rust/crates/octipus-api/native-routes.json'));
const live: NativeRegistry = JSON.parse(readFileSync(resolve(root, 'rust/crates/octipus-api/native-routes.json'), 'utf8'));
const handoff = readFileSync(resolve(root, 'docs/handoffs/05b0b511.md'), 'utf8');
const shape = (path: string) => path.replace(/\{[^}]+\}/g, '{}');

// Match complete route templates. A native filesystem/shell tool execution
// must not turn every toolId into a native operation in the proxy inventory.
function inventory(reg: NativeRegistry, contract: Api = api) {
  const native = new Set(reg.routes.map((r) => `${r.method.toUpperCase()} ${shape(r.path)}`));
  return httpOperations(contract).map((op) => {
    const [method, path] = op.split(' ');
    const tag: string = contract.paths[path][method.toLowerCase()].tags[0];
    return { op, tag, native: native.has(`${method} ${shape(path)}`) };
  });
}

function documented(text: string) {
  // owners holds one entry per table row of a group (continuation rows included); undefined = row without owner.
  const groups = new Map<string, { native: number; total: number; owner?: string; owners: (string | undefined)[] }>();
  const counts = (value: string) => [...value.matchAll(/`?([a-z_][\w.-]*)`? (\d+)/g)];
  const full = text.split('### Fully native (15 groups)')[1]?.split('### Partly native')[0] ?? '';
  for (const [, tag, n] of counts(full)) groups.set(tag, { native: Number(n), total: Number(n), owners: [] });
  const partial = text.split('### Partly native (10 groups)')[1]?.split('### Fully proxied')[0] ?? '';
  let last: string | undefined;
  for (const row of partial.split('\n')) {
    const owner = row.split('|').at(-2)?.match(/`([a-f0-9]{8})`/)?.[1];
    if (/^\| +\| +\|/.test(row)) {
      // Continuation row: further proxied ops of the group above, with their own owner.
      assert.ok(last, `continuation row without a group: ${row}`);
      groups.get(last)?.owners.push(owner);
      continue;
    }
    const match = row.match(/^\| ([\w.-]+) \| (\d+)\/(\d+) \|/);
    if (!match) continue;
    last = match[1];
    groups.set(last, { native: Number(match[2]), total: Number(match[3]), owner, owners: [owner] });
  }
  const deferred = text.split('### Fully proxied, explicitly deferred')[1]?.split('## Gate record')[0] ?? '';
  for (const row of deferred.split('\n')) {
    const owner = row.match(/`([a-f0-9]{8})`/)?.[1];
    if (!owner) continue;
    for (const [, tag, n] of counts(row.split('|')[1] ?? row)) {
      assert.ok(!groups.has(tag), `duplicate documented group: ${tag}`);
      groups.set(tag, { native: 0, total: Number(n), owner, owners: [owner] });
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
    return value.native < value.total && (doc.owners.length === 0 || doc.owners.some((o) => !o)) ? [`${tag}: missing owner`] : [];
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

test('continuation rows carry their own deferred owner', () => {
  const continuation = '| | | exchange export/install/preview/registry, 7 proposals ops | `2f82d1dd` 4h |';
  assert.ok(handoff.includes(continuation));
  assert.deepEqual(documented(handoff).get('skills')?.owners, ['c9764a53', '2f82d1dd']);
  const stripped = handoff.replace(continuation, '| | | exchange export/install/preview/registry, 7 proposals ops | missing |');
  assert.deepEqual(mismatches(stripped), ['skills: missing owner']);
});

test('live registry keeps every gate-native operation native', () => {
  const now = new Set(inventory(live).filter((op) => op.native).map((op) => op.op));
  assert.deepEqual(inventory(registry).filter((op) => op.native && !now.has(op.op)).map((op) => op.op), []);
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
