import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, readdirSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { after, describe, it } from 'node:test';
import { discoverCliRuntimes } from '../../src/security/cli-runtimes.ts';
import { runtimePath } from '../../src/security/runtime-path.ts';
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
});
