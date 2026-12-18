import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { chmodSync, mkdirSync, mkdtempSync, readdirSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { after, describe, it } from 'node:test';
import { discoverCliRuntimes } from '../node-reference/src/security/cli-runtimes.ts';
import { runtimePath } from '../node-reference/src/security/runtime-path.ts';
import { FIXTURE_TOOLS, findExecutable, HOST_TOOLS, pinExecutables, SYSTEM_PATH, wrapperScript } from '../src/executables.ts';

const work = mkdtempSync(join(tmpdir(), 'conformance-executables-'));
after(() => rmSync(work, { recursive: true, force: true }));
const pinned = pinExecutables(work, SYSTEM_PATH, process.execPath);
const present = HOST_TOOLS.filter((name) => findExecutable(name, SYSTEM_PATH));

describe('pinned backend executables', () => {
  it('discovery over the pinned PATH lists the wrappers and the valid fixture entries only', () => {
    // What GET /settings/cli-tools answers in `discovered` (Node's own implementation, home dirs absent).
    // The backend's HOME is an empty <work>/home, so runtimePath's ~/.local/bin etc. add nothing.
    const home = process.env.HOME;
    process.env.HOME = join(work, 'home');
    let found: ReturnType<typeof discoverCliRuntimes>;
    try { found = discoverCliRuntimes(runtimePath(pinned.PATH)); } finally { process.env.HOME = home; }
    const expected = [...new Set(['node', ...present, ...FIXTURE_TOOLS])].sort((a, b) => a.localeCompare(b));
    assert.deepEqual(found.map((t) => t.name), expected);
    for (const t of found) {
      const dir = FIXTURE_TOOLS.includes(t.name) ? 'cli-fixture' : 'bin';
      assert.equal(t.path, join(work, dir, t.name));
    }
    // A wrapper is its own resolvedPath, so host upgrades (python3 -> python3.14) do not show up.
    assert.equal(found.find((t) => t.name === 'node')?.resolvedPath, join(work, 'bin', 'node'), 'the shadowed fixture node is not listed');
    assert.equal(found.find((t) => t.name === 'conformance-link')?.resolvedPath, join(work, 'cli-fixture', 'conformance-tool'));
  });

  it('the fixture keeps every refused entry, so both backends are compared on them', () => {
    const entries = readdirSync(join(work, 'cli-fixture'));
    for (const refused of ['conformance-noexec', 'conformance-dir', 'conformance-dangling', 'conformance-dirlink', 'conformance-loop', '.conformance-hidden', '-conformance-dash', 'conformance bad', 'conformance-é', 'node']) {
      assert.ok(entries.includes(refused), refused);
    }
  });

  it('PATH has a relative, a missing and a repeated entry but no empty one; the login shell reports that PATH', () => {
    const entries = pinned.PATH.split(':');
    assert.ok(entries.includes('conformance-relative'));
    assert.ok(entries.includes(join(work, 'missing')));
    assert.equal(entries.filter((e) => e === join(work, 'cli-fixture')).length, 2);
    assert.ok(!entries.includes(''), 'an empty entry would search the cwd');
    const out = execFileSync(pinned.SHELL, ['-lc', 'ignored'], { env: { PATH: pinned.PATH }, encoding: 'utf8' });
    assert.equal(out, `\nOCTIPUS_LOGIN_PATH=${pinned.PATH}\n`);
  });

  it('a wrapper runs its target with the arguments unchanged', () => {
    const out = execFileSync(join(work, 'bin', 'node'), ['-e', 'console.log(JSON.stringify(process.argv.slice(1)))', "it's", 'a b'], { env: { PATH: pinned.PATH }, encoding: 'utf8' });
    assert.deepEqual(JSON.parse(out), ["it's", 'a b']);
  });

  it('refuses names and wrapper targets that are not plain', () => {
    for (const bad of ['', '../git', 'a/b', '.hidden', '-x', 'a b']) assert.throws(() => findExecutable(bad, '/usr/bin'), /plain command name/);
    for (const bad of ['relative/git', '/usr/bin/git\nrm -rf /']) assert.throws(() => wrapperScript(bad), /absolute path/);
    assert.equal(wrapperScript("/opt/it's/x"), `#!/bin/sh\nexec '/opt/it'\\''s/x' "$@"\n`);
  });

  it('finds the first executable on PATH and skips relative and missing entries', () => {
    assert.equal(findExecutable('node', `relative:${join(work, 'missing')}:${join(work, 'bin')}:${join(work, 'cli-fixture')}`), join(work, 'bin', 'node'));
    assert.equal(findExecutable('conformance-noexec', join(work, 'cli-fixture')), undefined);
    assert.equal(findExecutable('conformance-dir', join(work, 'cli-fixture')), undefined);
    assert.equal(findExecutable('no-such-conformance-tool', pinned.PATH), undefined);
  });

  it('rejects trailing line terminators and control characters in command names', () => {
    for (const suffix of ['\n', '\r', '\r\n', '\u2028', '\u2029', '\0', '\t']) {
      assert.throws(() => findExecutable(`node${suffix}`, pinned.PATH), /plain command name/);
    }
  });

  it('looks past unusable files and preserves the first executable symlink path', () => {
    const root = mkdtempSync(join(work, 'lookup-'));
    const dirs = ['nonexec', 'directory', 'dangling', 'loop', 'valid', 'last'].map((name) => join(root, name));
    for (const dir of dirs) mkdirSync(dir);
    writeFileSync(join(dirs[0], 'probe'), '', { mode: 0o644 });
    mkdirSync(join(dirs[1], 'probe'));
    symlinkSync('absent', join(dirs[2], 'probe'));
    symlinkSync('probe', join(dirs[3], 'probe'));
    symlinkSync(process.execPath, join(dirs[4], 'probe'));
    symlinkSync(process.execPath, join(dirs[5], 'probe'));
    assert.equal(findExecutable('probe', `:${dirs.join(':')}:`), join(dirs[4], 'probe'));
    assert.equal(findExecutable('probe', ''), undefined);
  });

  it('pins only allowlisted tools from an isolated host PATH and ignores unrelated host installs', () => {
    const root = mkdtempSync(join(work, 'host-'));
    const host = join(root, 'host');
    mkdirSync(host);
    symlinkSync(process.execPath, join(host, 'git'));
    symlinkSync(process.execPath, join(host, 'node'));
    const first = pinExecutables(join(root, 'first'), host, process.execPath);
    symlinkSync(process.execPath, join(host, 'unrelated-installed-command'));
    const second = pinExecutables(join(root, 'second'), host, process.execPath);
    for (const pinnedHost of [first, second]) {
      const bin = pinnedHost.PATH.split(':')[0];
      assert.deepEqual(readdirSync(bin).sort(), ['git', 'node']);
      const out = execFileSync(join(bin, 'git'), ['-p', 'JSON.stringify(process.argv.slice(1))', 'probe'], { encoding: 'utf8' });
      assert.deepEqual(JSON.parse(out), ['probe']);
    }
  });

  it('executes a quoted target without expanding shell metacharacters and preserves its status', () => {
    const root = mkdtempSync(join(work, 'quoted-'));
    const target = join(root, "it's $(false); dollar$ `false` target");
    symlinkSync(process.execPath, target);
    const wrapper = join(root, 'wrapper');
    writeFileSync(wrapper, wrapperScript(target));
    chmodSync(wrapper, 0o755);
    const args = ['', 'a b', "it's", '$(false)', '`false`', '*', '\n', 'é'];
    assert.deepEqual(JSON.parse(execFileSync(wrapper, ['-e', 'console.log(JSON.stringify(process.argv.slice(1)))', '--', ...args], { encoding: 'utf8' })), args);
    assert.throws(() => execFileSync(wrapper, ['-e', 'process.exit(23)']), { status: 23 });
    for (const code of [0, 9, 10, 13, 31]) {
      assert.throws(() => wrapperScript(`/absolute/${String.fromCharCode(code)}target`), /absolute path/);
    }
  });
});
