import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, rmSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { test } from 'node:test';

test('work root keeps the recorded length under short and long TMPDIRs and cleans up on exit', () => {
  const fixture = mkdtempSync('/tmp/oconf-qa-');
  try {
    const probe = `
      import assert from 'node:assert/strict';
      import { statSync } from 'node:fs';
      import { tmpdir } from 'node:os';
      import { WORK_ROOT } from './src/work-root.ts';
      assert.equal(tmpdir(), WORK_ROOT);
      assert.ok(statSync(WORK_ROOT).isDirectory());
      console.log(WORK_ROOT);
    `;
    for (const [name, length, retainsParent] of [
      ['short', 30, true],
      ['boundary', 31, false],
      ['long', 60, false],
    ] as const) {
      const tmp = join(fixture, name.padEnd(length - fixture.length - 1, 'x'));
      mkdirSync(tmp);
      const root = execFileSync(process.execPath, ['--import', 'tsx', '--input-type=module', '-e', probe], {
        cwd: new URL('../', import.meta.url),
        encoding: 'utf8',
        env: { ...process.env, TMPDIR: tmp },
        timeout: 10_000,
      }).trim();
      assert.equal(root.length, 45, name);
      assert.equal(dirname(dirname(root)), retainsParent ? tmp : '/tmp', name);
      assert.equal(existsSync(dirname(root)), false, name);
      assert.ok(existsSync(tmp), name);
    }
  } finally {
    rmSync(fixture, { recursive: true, force: true });
  }
});
