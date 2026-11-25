import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { test } from 'node:test';
import { httpOpsByTag } from '../src/coverage.ts';

const root = resolve(import.meta.dirname, '../..');
const audit = readFileSync(resolve(root, 'docs/plans/rust-port-consistency.md'), 'utf8');
const table = audit.split('## 3. Per-tag table')[1].split('## 4.')[0];
const rows = table.split('\n').filter((line) => line.startsWith('| `')).map((line) => line.split('|').slice(1, -1).map((cell) => cell.trim()));
const contract = JSON.parse(readFileSync(resolve(root, 'contract/openapi.json'), 'utf8'));

test('consistency audit covers each contract tag exactly once with matching operation counts', () => {
  const tags = httpOpsByTag(contract);
  assert.equal(rows.length, 75);
  assert.equal(new Set(rows.map(([tag]) => tag)).size, rows.length);
  assert.deepEqual(rows.map(([tag]) => tag.slice(1, -1)).sort(), [...tags.keys()].sort());
  for (const [tag, count] of rows) assert.equal(Number(count), tags.get(tag.slice(1, -1))?.length, tag);
});

test('every audit row names side effects, verdict and resolvable file:line evidence', () => {
  for (const row of rows) {
    assert.equal(row.length, 8, row[0]);
    for (const cell of row) assert.ok(cell.length, row[0]);
    assert.match(row[6], /NATIVE-SAFE|MOVE-WITH-|NEEDS-NODE-SWITCH/, row[0]);
    const refs = [...row[7].matchAll(/([\w./-]+\.ts):(\d+)/g)];
    assert.ok(refs.length, `${row[0]} lacks file:line evidence`);
    for (const [, file, line] of refs) {
      const path = file.includes('/') || file === 'index.ts' ? `src/${file}` : `src/api/routes/${file}`;
      const lines = readFileSync(resolve(root, path), 'utf8').split('\n');
      assert.ok(Number(line) > 0 && Number(line) <= lines.length, `${path}:${line}`);
      assert.ok(lines[Number(line) - 1].trim(), `${path}:${line} points to a blank line`);
    }
  }
});

test('Phase 2 split verdicts and scheduler decision remain explicit', () => {
  const phase2 = audit.split('## 4.')[1].split('## 5.')[0];
  for (const group of ['settings', 'persona', 'notes', 'tasks + recurring-tasks', 'skills', 'knowledge read', 'audit', 'vault']) {
    assert.ok(phase2.includes(`| ${group} (`), group);
  }
  assert.match(phase2, /MOVE-WITH-4e\+3j/);
  assert.match(phase2, /Task writes: MOVE-WITH-3j/);
  assert.match(phase2, /reload-mounted/);
  assert.match(phase2, /telephony secret writes/);
  assert.match(audit, /\*\*No\.\*\* Node has no environment or config switch/);
  const plan = readFileSync(resolve(root, 'docs/plans/rust-port-plan.md'), 'utf8');
  assert.match(plan.split('## 8. Decisions')[1].split('## 9.')[0], /\*\*D8 Node background-workers switch: goes upstream\*\*/);
});
