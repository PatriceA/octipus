import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { copyFileSync, existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { describe, it } from 'node:test';

// Run the real helper in an isolated checkout with an observable npm executable.
// No registry, Docker daemon, shared dependencies or application secrets needed.
function fixture() {
  const root = mkdtempSync(join(tmpdir(), 'lane setup '));
  const repo = join(root, 'checkout with spaces');
  const bin = join(root, 'bin');
  mkdirSync(join(repo, 'conformance/scripts'), { recursive: true });
  mkdirSync(join(repo, 'mcp-server'));
  mkdirSync(bin);
  copyFileSync(new URL('../scripts/lane-setup.sh', import.meta.url), join(repo, 'conformance/scripts/lane-setup.sh'));
  const log = join(root, 'npm.jsonl');
  writeFileSync(join(bin, 'npm'), `#!${process.execPath}
const fs = require('node:fs');
const path = require('node:path');
const pkg = process.cwd() === process.env.QA_REPO ? 'root' : path.basename(process.cwd());
const args = process.argv.slice(2);
fs.appendFileSync(process.env.QA_LOG, JSON.stringify({ pkg, args }) + '\\n');
const fail = process.env.QA_FAIL === pkg + ':' + args.join(' ');
// A failing step leaves partial output, as an interrupted npm ci or tsc does.
if (args[0] === 'ci') {
  fs.rmSync('node_modules', { recursive: true, force: true });
  fs.mkdirSync('node_modules/partial', { recursive: true });
  if (fail) process.exit(37);
  fs.writeFileSync('node_modules/.package-lock.json', '{}');
}
if (args.join(' ') === 'run build') {
  fs.mkdirSync('dist', { recursive: true });
  fs.writeFileSync('dist/index.js', fail ? 'partial' : 'built');
}
if (fail) process.exit(37);
`, { mode: 0o755 });
  return {
    root, repo,
    run(args = ['--own-root'], fail = '') {
      return spawnSync('bash', [join(repo, 'conformance/scripts/lane-setup.sh'), ...args], {
        cwd: root,
        env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, QA_REPO: repo, QA_LOG: log, QA_FAIL: fail },
        encoding: 'utf8', timeout: 10000,
      });
    },
    calls: () => existsSync(log) ? readFileSync(log, 'utf8').trim().split('\n').map((line) => JSON.parse(line) as { pkg: string; args: string[] }) : [],
    close: () => rmSync(root, { recursive: true, force: true }),
  };
}

describe('lane setup helper', () => {
  it('prepares an empty checkout from another cwd, then performs no npm work on repeat', () => {
    const f = fixture();
    try {
      assert.equal(f.run().status, 0);
      assert.deepEqual(f.calls(), [
        { pkg: 'root', args: ['ci'] },
        { pkg: 'conformance', args: ['ci', '--ignore-scripts'] },
        { pkg: 'mcp-server', args: ['ci', '--ignore-scripts'] },
        { pkg: 'mcp-server', args: ['run', 'build'] },
      ]);
      assert.equal(readFileSync(join(f.repo, 'mcp-server/dist/index.js'), 'utf8'), 'built');
      assert.equal(f.run().status, 0);
      assert.equal(f.calls().length, 4);
    } finally { f.close(); }
  });

  it('privatizes only the root link and leaves shared dependency contents intact', () => {
    const f = fixture();
    try {
      const shared = join(f.root, 'shared node_modules');
      mkdirSync(shared);
      writeFileSync(join(shared, 'owner-marker'), 'untouched');
      symlinkSync(shared, join(f.repo, 'node_modules'));
      assert.equal(f.run().status, 0);
      assert.equal(lstatSync(join(f.repo, 'node_modules')).isSymbolicLink(), false);
      assert.equal(readFileSync(join(shared, 'owner-marker'), 'utf8'), 'untouched');
    } finally { f.close(); }
  });

  it('leaves the root link alone without --own-root', () => {
    const f = fixture();
    try {
      const shared = join(f.root, 'shared');
      mkdirSync(shared);
      symlinkSync(shared, join(f.repo, 'node_modules'));
      assert.equal(f.run([]).status, 0);
      assert.equal(lstatSync(join(f.repo, 'node_modules')).isSymbolicLink(), true);
      assert.equal(f.calls().some(({ pkg }) => pkg === 'root'), false);
    } finally { f.close(); }
  });

  it('replaces a dangling root link without creating its missing target', () => {
    const f = fixture();
    try {
      const missing = join(f.root, 'missing shared dependencies');
      symlinkSync(missing, join(f.repo, 'node_modules'));
      assert.equal(f.run().status, 0);
      assert.equal(lstatSync(join(f.repo, 'node_modules')).isSymbolicLink(), false);
      assert.equal(existsSync(missing), false);
    } finally { f.close(); }
  });

  it('rebuilds missing MCP dist without reinstalling completed dependencies', () => {
    const f = fixture();
    try {
      for (const pkg of ['', 'conformance', 'mcp-server']) {
        mkdirSync(join(f.repo, pkg, 'node_modules'));
        writeFileSync(join(f.repo, pkg, 'node_modules/.package-lock.json'), '{}');
      }
      assert.equal(f.run().status, 0);
      assert.deepEqual(f.calls(), [{ pkg: 'mcp-server', args: ['run', 'build'] }]);
      assert.equal(f.run().status, 0);
      assert.equal(f.calls().length, 1);
    } finally { f.close(); }
  });

  it('rebuilds a dist from before completion markers, clearing stale files first', () => {
    const f = fixture();
    try {
      for (const pkg of ['', 'conformance', 'mcp-server']) {
        mkdirSync(join(f.repo, pkg, 'node_modules'), { recursive: true });
        writeFileSync(join(f.repo, pkg, 'node_modules/.package-lock.json'), '{}');
      }
      mkdirSync(join(f.repo, 'mcp-server/dist'));
      writeFileSync(join(f.repo, 'mcp-server/dist/index.js'), 'partial');
      writeFileSync(join(f.repo, 'mcp-server/dist/stale.js'), 'stale');
      assert.equal(f.run().status, 0);
      assert.deepEqual(f.calls(), [{ pkg: 'mcp-server', args: ['run', 'build'] }]);
      assert.equal(existsSync(join(f.repo, 'mcp-server/dist/stale.js')), false);
      assert.ok(existsSync(join(f.repo, 'mcp-server/dist/.lane-setup-complete')));
    } finally { f.close(); }
  });

  for (const failure of ['root:ci', 'conformance:ci --ignore-scripts', 'mcp-server:ci --ignore-scripts', 'mcp-server:run build']) {
    it(`propagates ${failure} failure and retries missing output on the next invocation`, () => {
      const f = fixture();
      try {
        const shared = join(f.root, 'shared');
        mkdirSync(shared);
        symlinkSync(shared, join(f.repo, 'node_modules'));
        assert.equal(f.run(['--own-root'], failure).status, 37);
        const last = f.calls().at(-1);
        assert.equal(`${last?.pkg}:${last?.args.join(' ')}`, failure);
        assert.equal(f.run().status, 0);
        // The partial output of the failed step was redone, not taken as complete.
        const redone = f.calls().slice(f.calls().findIndex(({ pkg, args }) => `${pkg}:${args.join(' ')}` === failure) + 1);
        assert.ok(redone.some(({ pkg, args }) => `${pkg}:${args.join(' ')}` === failure), JSON.stringify(redone));
        for (const pkg of ['', 'conformance', 'mcp-server']) assert.ok(existsSync(join(f.repo, pkg, 'node_modules/.package-lock.json')));
        assert.equal(readFileSync(join(f.repo, 'mcp-server/dist/index.js'), 'utf8'), 'built');
        assert.ok(lstatSync(shared).isDirectory());
      } finally { f.close(); }
    });
  }
});
