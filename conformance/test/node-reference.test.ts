import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { copyFileSync, existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, readlinkSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { describe, it } from 'node:test';

// Run the real helper against a throwaway git checkout with an observable npm executable.
// No registry, shared dependencies or network needed.
function fixture() {
  const root = mkdtempSync(join(tmpdir(), 'node reference '));
  const repo = join(root, 'checkout with spaces');
  const bin = join(root, 'bin');
  const git = (...args: string[]) => execFileSync('git', ['-c', 'user.name=qa', '-c', 'user.email=qa@example.invalid', '-C', repo, ...args], { encoding: 'utf8' }).trim();
  mkdirSync(join(repo, 'conformance/scripts'), { recursive: true });
  mkdirSync(join(repo, 'mcp-server'));
  mkdirSync(bin);
  copyFileSync(new URL('../scripts/node-reference.sh', import.meta.url), join(repo, 'conformance/scripts/node-reference.sh'));
  writeFileSync(join(repo, 'package-lock.json'), '{"v":1}');
  writeFileSync(join(repo, 'mcp-server/package-lock.json'), '{"mcp":1}');
  writeFileSync(join(repo, '.gitignore'), '/conformance/node-reference\nnode_modules\n');
  execFileSync('git', ['init', '-q', repo]);
  git('add', '.');
  git('commit', '-qm', 'one');
  const first = git('rev-parse', 'HEAD');
  writeFileSync(join(repo, 'mcp-server/package-lock.json'), '{"mcp":2}');
  git('commit', '-qam', 'two');
  const head = git('rev-parse', 'HEAD');
  const log = join(root, 'npm.jsonl');
  writeFileSync(join(bin, 'npm'), `#!${process.execPath}
const fs = require('node:fs');
const path = require('node:path');
const pkg = path.basename(process.cwd()) === 'mcp-server' ? 'mcp-server' : 'root';
const args = process.argv.slice(2);
fs.appendFileSync(process.env.QA_LOG, JSON.stringify({ pkg, args, cwd: process.cwd() }) + '\\n');
const fail = process.env.QA_FAIL === pkg + ':' + args.join(' ');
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
  const ref = join(repo, 'conformance/node-reference');
  return {
    root, repo, ref, first, head,
    run(env: Record<string, string> = {}, fail = '') {
      return spawnSync('bash', [join(repo, 'conformance/scripts/node-reference.sh')], {
        cwd: root,
        env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, QA_LOG: log, QA_FAIL: fail, OCTIPUS_NODE_REFERENCE: '', OCTIPUS_NODE_REFERENCE_REF: head, ...env },
        encoding: 'utf8', timeout: 20000,
      });
    },
    calls: () => existsSync(log) ? readFileSync(log, 'utf8').trim().split('\n').map((line) => JSON.parse(line) as { pkg: string; args: string[] }).map(({ pkg, args }) => `${pkg}:${args.join(' ')}`) : [],
    refHead: (at = ref) => execFileSync('git', ['-C', at, 'rev-parse', 'HEAD'], { encoding: 'utf8' }).trim(),
    close: () => {
      spawnSync('git', ['-C', repo, 'worktree', 'prune']);
      rmSync(root, { recursive: true, force: true });
    },
  };
}

const FULL = ['root:ci --ignore-scripts', 'mcp-server:ci --ignore-scripts', 'mcp-server:run build'];

describe('Node reference helper', () => {
  it('checks out the pinned commit, installs, builds, prints the path, then does nothing on repeat', () => {
    const f = fixture();
    try {
      const r = f.run({ OCTIPUS_NODE_REFERENCE_REF: f.first });
      assert.equal(r.status, 0, r.stderr);
      assert.equal(r.stdout, `${f.ref}\n`);
      assert.equal(f.refHead(), f.first);
      assert.equal(readFileSync(join(f.ref, 'mcp-server/package-lock.json'), 'utf8'), '{"mcp":1}');
      assert.deepEqual(f.calls(), FULL);
      assert.equal(readFileSync(join(f.ref, 'mcp-server/dist/index.js'), 'utf8'), 'built');
      assert.equal(f.run({ OCTIPUS_NODE_REFERENCE_REF: f.first }).status, 0);
      assert.deepEqual(f.calls(), FULL);
    } finally { f.close(); }
  });

  it('moves to another commit and rebuilds dist without reinstalling completed dependencies', () => {
    const f = fixture();
    try {
      assert.equal(f.run({ OCTIPUS_NODE_REFERENCE_REF: f.first }).status, 0);
      writeFileSync(join(f.ref, 'mcp-server/dist/stale.js'), 'stale');
      assert.equal(f.run({ OCTIPUS_NODE_REFERENCE_REF: f.head }).status, 0);
      assert.equal(f.refHead(), f.head);
      assert.deepEqual(f.calls(), [...FULL, 'mcp-server:run build']);
      assert.equal(existsSync(join(f.ref, 'mcp-server/dist/stale.js')), false);
    } finally { f.close(); }
  });

  it('links node_modules to the shared install only where the lockfile matches', () => {
    const f = fixture();
    try {
      const shared = join(f.root, 'shared checkout');
      for (const [dir, lock] of [['', '{"v":1}'], ['mcp-server', '{"mcp":0}']]) {
        mkdirSync(join(shared, dir, 'node_modules'), { recursive: true });
        writeFileSync(join(shared, dir, 'node_modules/.package-lock.json'), '{}');
        writeFileSync(join(shared, dir, 'package-lock.json'), lock);
      }
      symlinkSync(join(shared, 'node_modules'), join(f.repo, 'node_modules'));
      assert.equal(f.run().status, 0);
      assert.equal(readlinkSync(join(f.ref, 'node_modules')), join(shared, 'node_modules'));
      assert.equal(lstatSync(join(f.ref, 'mcp-server/node_modules')).isSymbolicLink(), false);
      assert.deepEqual(f.calls(), ['mcp-server:ci --ignore-scripts', 'mcp-server:run build']);
    } finally { f.close(); }
  });

  it('honours OCTIPUS_NODE_REFERENCE and links the default path to it', () => {
    const f = fixture();
    try {
      const elsewhere = join(f.root, 'reference elsewhere');
      const r = f.run({ OCTIPUS_NODE_REFERENCE: elsewhere });
      assert.equal(r.status, 0, r.stderr);
      assert.equal(r.stdout, `${elsewhere}\n`);
      assert.equal(f.refHead(elsewhere), f.head);
      assert.equal(readlinkSync(f.ref), elsewhere);
    } finally { f.close(); }
  });

  for (const failure of FULL) {
    it(`propagates ${failure} failure and redoes it on the next invocation`, () => {
      const f = fixture();
      try {
        assert.equal(f.run({}, failure).status, 37);
        assert.equal(f.calls().at(-1), failure);
        assert.equal(f.run().status, 0);
        assert.equal(f.calls().filter((c) => c === failure).length, 2);
        assert.equal(readFileSync(join(f.ref, 'mcp-server/dist/index.js'), 'utf8'), 'built');
      } finally { f.close(); }
    });
  }
});
