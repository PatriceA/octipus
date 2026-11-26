import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { it } from 'node:test';
import { compareDirs } from '../src/compare.ts';
import { normalize, normalizeTables } from '../src/normalize.ts';

const NOW = 1_795_644_000_000;

// Exercise the saved-recording boundary, including JSON serialization and the
// directory comparator used by the live Node/Rust conformance command.
function compareRecordings(expected: unknown, actual: unknown) {
  const root = mkdtempSync(join(tmpdir(), 'notes-recording-'));
  try {
    const baseline = join(root, 'baseline');
    const run = join(root, 'run');
    mkdirSync(baseline);
    mkdirSync(run);
    writeFileSync(join(baseline, 'notes.json'), JSON.stringify(expected));
    writeFileSync(join(run, 'notes.json'), JSON.stringify(actual));
    const messages: string[] = [];
    const failed = compareDirs(baseline, run, (message) => messages.push(message));
    return { failed, messages: messages.join('\n') };
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
}

for (const key of ['sortOrder', 'sort_order']) {
  it(`saved notes recordings reject ${key} drift at both former magnitude thresholds`, (t) => {
    t.mock.method(Date, 'now', () => NOW);
    const recording = (order: number) => ({
      http: normalize({ response: { tasks: [{ [key]: order }] } }, { replace: [] }),
      db: normalizeTables({ tasks: [{ title: 'linked task', [key]: order }] }, { replace: [] }).tables,
    });
    for (const [before, after] of [[1e12, 2e12], [-1e12, -2e12]]) {
      const result = compareRecordings(recording(before), recording(after));
      assert.equal(result.failed, 1);
      assert.ok(result.messages.includes(`$.http.response.tasks[0].${key}`));
      assert.ok(result.messages.includes(`$.db.tasks[0].${key}`));
    }
    assert.equal(compareRecordings(recording(-NOW), recording(-NOW + 60_000)).failed, 0);
  });
}

it('saved notes recordings preserve anchor identity across HTTP and DB snapshots', () => {
  const recording = (anchor: string, target: string) => {
    const ids = new Map<string, string>();
    const http = normalize({ response: { body: `line ^todo-${anchor}`, tasks: [{ noteAnchor: anchor }] } }, { replace: [], ids });
    const db = normalizeTables({ notes: [{ body: `line ^todo-${anchor}` }], tasks: [{ noteAnchor: target }] }, { replace: [] }, ids).tables;
    return { http, db };
  };
  const baseline = recording('aaaaaaaa', 'aaaaaaaa');
  assert.equal(compareRecordings(baseline, recording('bbbbbbbb', 'bbbbbbbb')).failed, 0);
  const broken = compareRecordings(baseline, recording('bbbbbbbb', 'cccccccc'));
  assert.equal(broken.failed, 1);
  assert.ok(broken.messages.includes('$.db.tasks[0].noteAnchor'));
  assert.ok(!broken.messages.includes('$.http'));
});
