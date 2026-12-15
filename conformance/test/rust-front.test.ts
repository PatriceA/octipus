import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { setTimeout as delay } from 'node:timers/promises';
import { describe, it } from 'node:test';

const helper = fileURLToPath(new URL('../scripts/start-rust-front.sh', import.meta.url));

interface Ready {
  pid: number;
  host: string;
  port: string;
  upstream?: string;
  marker: string;
  args: string[];
}

// Members killed together are reaped by init asynchronously; allow that, nothing longer.
async function groupGone(pgid: number) {
  const deadline = performance.now() + 2000;
  for (;;) {
    try { process.kill(-pgid, 0); }
    catch (error) { if ((error as NodeJS.ErrnoException).code === 'ESRCH') return; throw error; }
    assert.ok(performance.now() < deadline, 'a process of the group survived');
    await delay(20);
  }
}

// Execute the real supervisor with disposable child executables. No database,
// model, production environment file, or built Rust binary is needed.
function fixture(binary = true, lifeline = false, { resist = false, embedded = false, exitMs = 5000 } = {}) {
  const root = mkdtempSync(join(tmpdir(), 'rust front lifecycle '));
  const childSource = (role: string) => `#!/usr/bin/env node
const fs = require('node:fs');
const path = require('node:path');
const role = ${JSON.stringify(role)};
process.on('SIGTERM', () => {
  fs.writeFileSync(path.join(process.cwd(), role + (${resist} ? '.ignored' : '.stopped')), 'SIGTERM');
  if (!${resist}) process.exit(0);
});
process.on('SIGUSR1', () => process.exit(role === 'node' ? 17 : 23));
process.on('SIGUSR2', () => process.exit(0));
fs.writeFileSync(path.join(process.cwd(), role + '.pending'), JSON.stringify({
  pid: process.pid, host: process.env.API_HOST, port: process.env.API_PORT,
  upstream: process.env.OCTIPUS_UPSTREAM_URL, marker: process.env.QA_MARKER,
  args: process.argv.slice(2)
}));
fs.renameSync(path.join(process.cwd(), role + '.pending'), path.join(process.cwd(), role + '.ready'));
setInterval(() => {}, 1000);
`;
  for (const [role, relative] of [['node', 'node_modules/.bin/tsx'], ...(binary ? [['front', 'rust/target/release/octipus']] : [])]) {
    const path = join(root, relative);
    mkdirSync(dirname(path), { recursive: true });
    writeFileSync(path, childSource(role), { mode: 0o755 });
  }
  const child = spawn('bash', [helper], {
    cwd: root,
    detached: true,
    env: { ...process.env, API_HOST: '0.0.0.0', API_PORT: '1', QA_MARKER: 'isolated-test', ...(embedded ? { STORAGE_MODE: 'embedded', DATA_DIR: root } : {}) },
    stdio: lifeline ? ['ignore', 'pipe', 'pipe', 'pipe'] : ['ignore', 'pipe', 'pipe'],
  });
  let output = '';
  child.stdout?.on('data', (data) => { output += data; });
  child.stderr?.on('data', (data) => { output += data; });
  const exited = new Promise<number | null>((resolve, reject) => {
    child.once('error', reject);
    child.once('close', (code) => resolve(code));
  });
  async function waitFor(name: string) {
    const deadline = performance.now() + 5000;
    while (!existsSync(join(root, name))) {
      assert.equal(child.exitCode, null, output);
      assert.ok(performance.now() < deadline, `Timed out waiting for ${name}: ${output}`);
      await delay(10);
    }
  }
  return {
    root, child, waitFor,
    exited: Promise.race([
      exited,
      delay(exitMs, undefined, { ref: false }).then(() => { throw new Error(`Supervisor did not exit: ${output}`); }),
    ]),
    output: () => output,
    ready: (role: string) => JSON.parse(readFileSync(join(root, `${role}.ready`), 'utf8')) as Ready,
    async close() {
      // Also kill grandchildren if an assertion fails before normal shutdown.
      if (child.pid) {
        try { process.kill(-child.pid, 'SIGKILL'); }
        catch (error) { if ((error as NodeJS.ErrnoException).code !== 'ESRCH') throw error; }
      }
      await exited;
      rmSync(root, { recursive: true, force: true });
    },
  };
}

describe('Rust-front start helper lifecycle', () => {
  it('fails loudly before starting Node when release binary is missing', { timeout: 10000 }, async () => {
    const f = fixture(false);
    try {
      assert.equal(await f.exited, 1);
      assert.match(f.output(), /missing; run: cargo build --release --bin octipus/);
      assert.equal(existsSync(join(f.root, 'node.ready')), false);
    } finally { await f.close(); }
  });

  for (const [failed, survivor, status] of [['node', 'front', 17], ['front', 'node', 23]] as const) {
    it(`preserves ${failed} failure status and stops ${survivor}`, { timeout: 10000 }, async () => {
      const f = fixture();
      try {
        await Promise.all([f.waitFor('node.ready'), f.waitFor('front.ready')]);
        const node = f.ready('node');
        const front = f.ready('front');
        assert.equal(node.host, '127.0.0.1');
        assert.ok(Number(node.port) > 1 && Number(node.port) <= 65535);
        assert.equal(front.port, '1');
        assert.equal(front.host, '0.0.0.0');
        assert.equal(front.upstream, `http://127.0.0.1:${node.port}`);
        assert.equal(node.marker, 'isolated-test');
        assert.equal(front.marker, 'isolated-test');
        assert.deepEqual(front.args, ['serve']);
        assert.deepEqual(node.args, ['--import', join(f.root, 'scripts/md-loader.mjs'), join(f.root, 'src/index.ts')]);
        process.kill(f.ready(failed).pid, 'SIGUSR1');
        assert.equal(await f.exited, status);
        assert.equal(readFileSync(join(f.root, `${survivor}.stopped`), 'utf8'), 'SIGTERM');
        assert.match(f.output(), new RegExp(`exited with status ${status}`));
      } finally { await f.close(); }
    });
  }

  for (const [signal, status] of [['SIGTERM', 143], ['SIGINT', 130]] as const) {
    it(`${signal} stops both children and returns ${status}`, { timeout: 10000 }, async () => {
      const f = fixture();
      try {
        await Promise.all([f.waitFor('node.ready'), f.waitFor('front.ready')]);
        f.child.kill(signal);
        assert.equal(await f.exited, status);
        for (const role of ['node', 'front']) {
          assert.equal(readFileSync(join(f.root, `${role}.stopped`), 'utf8'), 'SIGTERM');
        }
      } finally { await f.close(); }
    });
  }

  it('stops both children when the runner dies without stopping it (5d990e53)', { timeout: 15000 }, async () => {
    const f = fixture(true, true);
    try {
      await Promise.all([f.waitFor('node.ready'), f.waitFor('front.ready')]);
      // What a killed runner leaves: its lifeline and log pipes closed, no signal sent.
      for (const fd of [3, 1, 2]) (f.child.stdio[fd] as NodeJS.ReadableStream & { destroy(): void }).destroy();
      await f.exited;
      for (const role of ['node', 'front']) {
        assert.equal(readFileSync(join(f.root, `${role}.stopped`), 'utf8'), 'SIGTERM');
        assert.throws(() => process.kill(f.ready(role).pid, 0), { code: 'ESRCH' });
      }
      await groupGone(f.child.pid as number);
    } finally { await f.close(); }
  });

  it('stops the front when the lifeline closes during embedded startup (5d990e53)', { timeout: 15000 }, async () => {
    // The fake front never writes postgres.json, so the script stays in its embedded wait loop.
    const f = fixture(true, true, { embedded: true });
    try {
      await f.waitFor('front.ready');
      for (const fd of [3, 1, 2]) (f.child.stdio[fd] as NodeJS.ReadableStream & { destroy(): void }).destroy();
      await f.exited;
      assert.equal(readFileSync(join(f.root, 'front.stopped'), 'utf8'), 'SIGTERM');
      assert.throws(() => process.kill(f.ready('front').pid, 0), { code: 'ESRCH' });
      assert.equal(existsSync(join(f.root, 'node.ready')), false, 'Node started after cancellation');
      await groupGone(f.child.pid as number);
    } finally { await f.close(); }
  });

  for (const [signal, status] of [['SIGUSR1', 23], ['SIGUSR2', 0]] as const) {
    it(`preserves embedded front exit ${status} before database readiness (5d990e53)`, { timeout: 10000 }, async () => {
      const f = fixture(true, true, { embedded: true });
      try {
        // No postgres.json exists: Node must never start on this branch.
        await f.waitFor('front.ready');
        process.kill(f.ready('front').pid, signal);
        assert.equal(await f.exited, status);
        assert.equal(existsSync(join(f.root, 'node.ready')), false);
        assert.throws(() => process.kill(f.ready('front').pid, 0), { code: 'ESRCH' });
        await groupGone(f.child.pid as number);
      } finally { await f.close(); }
    });
  }

  it('escalates normal cancellation when children ignore SIGTERM (5d990e53)', { timeout: 30000 }, async () => {
    // Without a lifeline, stop() itself must enforce shutdown of both children.
    const f = fixture(true, false, { resist: true, exitMs: 20000 });
    try {
      await Promise.all([f.waitFor('node.ready'), f.waitFor('front.ready')]);
      f.child.kill('SIGTERM');
      assert.equal(await f.exited, 143);
      for (const role of ['node', 'front']) {
        assert.equal(readFileSync(join(f.root, `${role}.ignored`), 'utf8'), 'SIGTERM');
        assert.throws(() => process.kill(f.ready(role).pid, 0), { code: 'ESRCH' });
      }
      await groupGone(f.child.pid as number);
    } finally { await f.close(); }
  });

  it('kills SIGTERM-resistant children when the lifeline closes (5d990e53)', { timeout: 30000 }, async () => {
    // The watcher's SIGTERM is ignored; its group SIGKILL 10 s later ends children and script.
    const f = fixture(true, true, { resist: true, exitMs: 20000 });
    try {
      await Promise.all([f.waitFor('node.ready'), f.waitFor('front.ready')]);
      for (const fd of [3, 1, 2]) (f.child.stdio[fd] as NodeJS.ReadableStream & { destroy(): void }).destroy();
      await f.exited;
      await groupGone(f.child.pid as number);
      for (const role of ['node', 'front']) {
        assert.equal(readFileSync(join(f.root, `${role}.ignored`), 'utf8'), 'SIGTERM');
        assert.throws(() => process.kill(f.ready(role).pid, 0), { code: 'ESRCH' });
      }
    } finally { await f.close(); }
  });

  it('cancels only the front whose lifeline closed (5d990e53)', { timeout: 20000 }, async () => {
    const cancelled = fixture(true, true);
    const sibling = fixture(true, true);
    try {
      await Promise.all([
        cancelled.waitFor('node.ready'), cancelled.waitFor('front.ready'),
        sibling.waitFor('node.ready'), sibling.waitFor('front.ready'),
      ]);
      // Separate runs own separate lifelines and process groups.
      assert.notEqual(cancelled.child.pid, sibling.child.pid);
      for (const fd of [3, 1, 2]) {
        (cancelled.child.stdio[fd] as NodeJS.ReadableStream & { destroy(): void }).destroy();
      }
      await cancelled.exited;
      for (const role of ['node', 'front']) {
        assert.equal(readFileSync(join(cancelled.root, `${role}.stopped`), 'utf8'), 'SIGTERM');
        assert.throws(() => process.kill(cancelled.ready(role).pid, 0), { code: 'ESRCH' });
        assert.doesNotThrow(() => process.kill(sibling.ready(role).pid, 0));
        assert.equal(existsSync(join(sibling.root, `${role}.stopped`)), false);
      }
      assert.equal(sibling.child.exitCode, null);
      // Prove the sibling still owns its children and can stop them normally.
      sibling.child.kill('SIGTERM');
      assert.equal(await sibling.exited, 143);
      for (const role of ['node', 'front']) {
        assert.equal(readFileSync(join(sibling.root, `${role}.stopped`), 'utf8'), 'SIGTERM');
        assert.throws(() => process.kill(sibling.ready(role).pid, 0), { code: 'ESRCH' });
      }
    } finally { await Promise.all([cancelled.close(), sibling.close()]); }
  });

  it('stops the surviving child after a clean exit too', { timeout: 10000 }, async () => {
    const f = fixture();
    try {
      await Promise.all([f.waitFor('node.ready'), f.waitFor('front.ready')]);
      process.kill(f.ready('node').pid, 'SIGUSR2');
      assert.equal(await f.exited, 0);
      assert.equal(readFileSync(join(f.root, 'front.stopped'), 'utf8'), 'SIGTERM');
    } finally { await f.close(); }
  });
});
