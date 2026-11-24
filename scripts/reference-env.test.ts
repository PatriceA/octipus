import { spawnSync } from 'node:child_process';
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { afterEach, describe, expect, it } from 'vitest';

const referenceCommand = JSON.parse(readFileSync(new URL('../package.json', import.meta.url), 'utf8')).scripts['test:reference'] as string;
const scratch: string[] = [];

afterEach(() => {
  for (const path of scratch.splice(0)) rmSync(path, { recursive: true, force: true });
});

// Execute the shipped command against a disposable executable. No real user
// configuration or credentials enter the subprocess, and no suite is retried.
function runReference(extraEnv: Record<string, string> = {}, args: string[] = []) {
  const dir = mkdtempSync(join(tmpdir(), 'reference-env-'));
  scratch.push(dir);
  const executable = join(dir, 'vitest');
  writeFileSync(executable, `#!${process.execPath}
console.log(JSON.stringify({
  locale: process.env.LC_ALL,
  temp: process.env.TMPDIR,
  git: process.env.GIT_CONFIG_GLOBAL ?? null,
  gh: process.env.GH_CONFIG_DIR ?? null,
  args: process.argv.slice(2)
}));
process.exit(Number(process.env.REFERENCE_TEST_EXIT || 0));
`);
  chmodSync(executable, 0o700);
  return spawnSync('/bin/sh', ['-c', `${referenceCommand} "$@"`, 'reference-env-test', ...args], {
    cwd: dir,
    env: { PATH: `${dir}:${dirname(process.execPath)}:/usr/bin:/bin`, ...extraEnv },
    encoding: 'utf8',
    timeout: 5000,
  });
}

describe.skipIf(process.platform === 'win32')('root reference-suite environment', () => {
  it('runs with absent optional environment settings', () => {
    const result = runReference();
    expect(result.error).toBeUndefined();
    expect(result.status).toBe(0);
    expect(JSON.parse(result.stdout)).toMatchObject({ locale: 'C', temp: '/tmp', git: null, gh: null });
  });

  it('removes injected config and overrides locale and overlong temporary roots', () => {
    const result = runReference({
      LC_ALL: 'de_DE.utf8',
      TMPDIR: `/tmp/${'long-run-root'.repeat(30)}`,
      GIT_CONFIG_GLOBAL: '/unread-test-git-config',
      GH_CONFIG_DIR: '/unread-test-gh-config',
    }, ['scenario with spaces', '--reporter=json']);
    expect(result.error).toBeUndefined();
    expect(result.status).toBe(0);
    expect(JSON.parse(result.stdout)).toEqual({
      locale: 'C', temp: '/tmp', git: null, gh: null,
      args: ['run', 'scenario with spaces', '--reporter=json'],
    });
  });

  it.each([1, 23, 255])('propagates runner exit %i without retrying', (exitCode) => {
    const result = runReference({ REFERENCE_TEST_EXIT: String(exitCode) });
    expect(result.error).toBeUndefined();
    expect(result.status).toBe(exitCode);
    // Each executable invocation emits one JSON line, including on failure.
    // A shell-level retry would preserve the exit code but emit extra lines.
    const executions = result.stdout.trim().split('\n');
    expect(executions).toHaveLength(1);
    expect(JSON.parse(executions[0])).toMatchObject({ args: ['run'] });
  });
});
