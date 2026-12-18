/**
 * Smoke tests for the `octi` launcher.
 *
 * These sat dead through the whole Node migration: the file imported
 * `bun:test` and used `Bun.spawn`, and `bin/` was not in vitest's globs, so
 * nothing ran them — which is how `bin/octi.cmd` kept demanding bun, and how
 * `octi start` could change shape with no test noticing.
 *
 * The bash dispatcher is driven directly with an isolated $HOME, so the
 * destructive paths (PID files, log files) cannot touch a real install. Only
 * the commands that do NOT start processes are exercised.
 */
import { execFileSync, spawn } from 'node:child_process';
import { once } from 'node:events';
import { chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { build } from 'esbuild';
import { describe, expect, test, vi } from 'vitest';

const BIN_DIR = dirname(fileURLToPath(import.meta.url));
const BIN_BASH = join(BIN_DIR, 'octi');

function runBash(args: string[], env: Record<string, string | undefined> = {}, script = BIN_BASH): { stdout: string; code: number } {
  const home = mkdtempSync(join(tmpdir(), 'octi-cli-test-'));
  try {
    const stdout = execFileSync('bash', [script, ...args], {
      env: { ...process.env, API_PORT: '1', WEB_PORT: '2', OCTIPUS_INSIDE_PID: '', HOME: home, NO_COLOR: '1', ...env },
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    return { stdout, code: 0 };
  } catch (err) {
    const e = err as { stdout?: string; stderr?: string; status?: number };
    return { stdout: `${e.stdout ?? ''}${e.stderr ?? ''}`, code: e.status ?? 1 };
  }
}

function isolatedBashProject(envFile: string): { root: string; script: string } {
  const root = mkdtempSync(join(tmpdir(), 'octi-cli-project-'));
  const bin = join(root, 'bin');
  mkdirSync(bin);
  const script = join(bin, 'octi');
  copyFileSync(BIN_BASH, script);
  writeFileSync(join(root, '.env'), envFile);
  return { root, script };
}

/** Strip the ANSI the banner and log helpers emit unconditionally. */
const plain = (s: string): string => s.replace(/\[[0-9;]*m/g, '');

describe('octi help', () => {
  const help = plain(runBash(['help']).stdout);

  test('exits 0 and prints usage', () => {
    expect(runBash(['help']).code).toBe(0);
    expect(help).toContain('Usage:');
  });

  test('start is described as backend-first, not "backend + web UI"', () => {
    // The whole point of the change: a terminal user should not have to opt
    // out of a browser.
    expect(help).toMatch(/start \[client\]\s+Start the backend/);
    expect(help).not.toContain('backend + web UI');
    expect(help).not.toContain('--backend-only');
  });

  test('lists the clients you can attach', () => {
    for (const client of ['tui', 'open', 'desktop', 'edit']) {
      expect(help).toMatch(new RegExp(`^\\s+${client}\\b`, 'm'));
    }
  });

  test('says the client names double as start targets', () => {
    expect(help).toContain('octi start tui');
  });
});

/**
 * `start` and `recovery` are the backend binary's (`octipus`, which bin/octi
 * runs from rust/target/release or PATH); these drive it through the launcher
 * and need it built.
 */
const BACKEND_BUILT = existsSync(join(BIN_DIR, '../rust/target/release/octipus'))
  || (process.env.PATH ?? '').split(':').some((dir) => dir && existsSync(join(dir, 'octipus')));

describe.skipIf(!BACKEND_BUILT)('octi start argument parsing', () => {
  test('rejects an unknown target instead of silently starting', () => {
    const r = runBash(['start', 'bogus']);
    expect(r.code).toBe(1);
    expect(plain(r.stdout)).toContain('Unknown target: bogus');
  });

  test('names the targets it does accept', () => {
    expect(plain(runBash(['start', 'bogus']).stdout)).toContain('tui, web, desktop');
  });
});

describe('octi unknown command', () => {
  test('exits 1 and shows help', () => {
    const r = runBash(['definitely-not-a-command']);
    expect(r.code).toBe(1);
    expect(plain(r.stdout)).toContain('Unknown command');
  });
});

describe('launcher scripts are on the current runtime', () => {
  // The Node migration never reached the Windows launcher: it checked for bun
  // and ran `bun run start`, so `octi start` on Windows could not work at all.
  // Neither script is executed by CI on the other platform, so the only thing
  // that catches this is reading them.
  const scripts = ['octi', 'octi.cmd', 'octi.mjs'];

  for (const name of scripts) {
    test(`${name} does not invoke bun`, () => {
      const source = readFileSync(join(BIN_DIR, name), 'utf8');
      expect(source).not.toMatch(/\bbun\b(?!dle)/);
    });
  }

  test('neither launcher clears a Next.js build directory', () => {
    // The web app is built by Vite into web/dist; `.next` has not existed
    // since the migration, so clearing it cleared nothing.
    for (const name of ['octi', 'octi.cmd']) {
      expect(readFileSync(join(BIN_DIR, name), 'utf8')).not.toContain('.next');
    }
  });

  test('dispatchers do not assume external PostgreSQL is on localhost:5432', () => {
    expect(readFileSync(join(BIN_DIR, 'octi'), 'utf8')).not.toContain('check_service "localhost" "5432"');
    expect(readFileSync(join(BIN_DIR, 'octi.cmd'), 'utf8')).not.toContain('call :check_port 5432');
  });
});

describe('launcher project configuration', () => {
  test.skipIf(process.platform === 'win32')('forwards backend arguments and exit status from the checkout', () => {
    const { root, script } = isolatedBashProject('');
    const backend = join(root, 'backend executable');
    writeFileSync(backend, '#!/bin/sh\nprintf "%s\\n" "$PWD" "$@"\nexit 23\n', { mode: 0o755 });

    const result = runBash(['plugins', 'validate', 'package with spaces'], { OCTIPUS_BIN: backend }, script);
    expect(result.code).toBe(23);
    // The launcher executes from its own checkout, regardless of the caller's cwd.
    expect(plain(result.stdout).trim().split('\n')).toEqual([root, 'plugin', 'validate', 'package with spaces']);
  });

  // Windows has no executable bit and will not run an extensionless file, so
  // the symlink this asserts on is a POSIX-only shape. The dispatcher itself
  // is covered on both platforms by the cases above.
  test.skipIf(process.platform === 'win32')('compiled dispatcher resolves a custom install through its executable symlink', async () => {
    const root = mkdtempSync(join(tmpdir(), 'octi-cli-link-'));
    const app = join(root, 'custom-app');
    const dist = join(app, 'dist');
    const pathDir = join(root, 'path');
    const cwd = join(root, 'elsewhere');
    mkdirSync(dist, { recursive: true });
    mkdirSync(join(app, 'bin'));
    mkdirSync(pathDir);
    mkdirSync(cwd);
    writeFileSync(join(app, 'package.json'), '{"version":"9.8.7"}\n');
    const executable = join(dist, 'octi');
    await build({
      entryPoints: [join(BIN_DIR, 'octi.ts')],
      outfile: executable,
      bundle: true,
      platform: 'node',
      target: 'node24',
      format: 'esm',
      banner: { js: '#!/usr/bin/env node' },
      logLevel: 'silent',
    });
    chmodSync(executable, 0o755);
    const link = join(pathDir, 'octi');
    symlinkSync(executable, link);
    const stdout = execFileSync(link, ['version'], {
      cwd,
      env: { ...process.env, HOME: root },
      encoding: 'utf8',
    });
    expect(stdout).toContain('Octipus v9.8.7');
  });
});

describe('octi recovery', () => {
  test.skipIf(!BACKEND_BUILT)('explains recovery mode and that the token comes with the first start', () => {
    const { stdout, code } = runBash(['recovery'], { OCTIPUS_RECOVERY_TOKEN: undefined });
    const out = plain(stdout);
    expect(code).toBe(0);
    expect(out).toContain('No supervisor is running');
    expect(out).toContain('/api/recovery');
    expect(out).toContain('No token yet');
  });

  test('is listed in help', () => {
    expect(plain(runBash(['help']).stdout)).toMatch(/^\s+recovery\b/m);
  });
});

describe('octi tui / octi edit', () => {
  // No npm or tsx CLI in front of the client: each was a process and about 0.3 s before the first frame.
  test.skipIf(process.platform === 'win32').each([
    ['tui', 'src/tui-pi/index.ts'],
    ['edit', 'src/tui-editor/index.ts'],
  ])('octi %s runs the client with Node from the project, pinned to the directory it was run from', (command, entry) => {
    const { root, script } = isolatedBashProject('API_PORT=4123\n');
    const fakes = join(root, 'fake-bin');
    mkdirSync(fakes);
    writeFileSync(join(fakes, 'curl'), '#!/bin/sh\nexit 0\n');
    writeFileSync(join(fakes, 'node'), '#!/bin/sh\necho "cwd=$PWD"\necho "port=$API_PORT"\nfor a in "$@"; do echo "arg=$a"; done\n');
    writeFileSync(join(fakes, 'npm'), '#!/bin/sh\necho npm-was-run\nexit 9\n');
    for (const name of ['curl', 'node', 'npm']) chmodSync(join(fakes, name), 0o755);
    const here = mkdtempSync(join(tmpdir(), 'octi-cli-cwd-'));
    const out = execFileSync('bash', [script, command, '--session', 'abc'], {
      cwd: here, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'],
      env: { ...process.env, PATH: `${fakes}:${process.env.PATH}`, HOME: here, NO_COLOR: '1', API_PORT: '4123', OCTIPUS_INSIDE_PID: '' },
    });
    expect(out).not.toContain('npm-was-run');
    const args = out.split('\n').filter(line => line.startsWith('arg=')).map(line => line.slice(4));
    expect(args).toEqual(['--import', 'tsx', '--import', './scripts/md-loader.mjs', entry, '--project', here, '--session', 'abc']);
    expect(out).toContain(`cwd=${root}`);
    expect(out).toContain('port=4123');
  });
});
