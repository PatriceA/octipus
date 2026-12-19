// Known issues #59, #62, #63 (shared Node/Rust harness): seed diagnostics without values, Biome schemas on the
// installed CLI, a slow database under cross-lane load, and work dirs whose length the target name cannot change.
import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { PSQL_ENV, redactSql, seedSql } from '../src/db.ts';

const HERE = fileURLToPath(new URL('..', import.meta.url));
const TSX = join(HERE, 'node_modules/tsx/dist/cli.mjs');

test('#62 both Biome schemas name the installed CLI version', () => {
  const installed = (JSON.parse(readFileSync(join(HERE, '../node_modules/@biomejs/biome/package.json'), 'utf8')) as { version: string }).version;
  for (const file of ['../biome.json', 'biome.json']) {
    const schema = (JSON.parse(readFileSync(join(HERE, file), 'utf8')) as { $schema: string }).$schema;
    assert.equal(schema, `https://biomejs.dev/schemas/${installed}/schema.json`, file);
  }
});

// psql's real output for the two ways a vault seed fails (captured from pgvector/pgvector:pg18): a key that exists
// already, and a statement error whose LINE echo carries a ciphertext.
const SECRET = 's3cr3t-cipher';
const FAILURES = [
  [`ERROR:  duplicate key value violates unique constraint "vault_pkey"\nDETAIL:  Key (id)=(2c2c2c2c-2c2c-4c2c-8c2c-2c2c2c2c2c2c) already exists.`, 'duplicate key value violates unique constraint "vault_pkey"', '2c2c2c2c'],
  [`ERROR:  column "nope" of relation "vault" does not exist\nLINE 1: INSERT INTO vault (id, nope) VALUES ('x', '${SECRET}')\n                               ^`, 'column "nope" of relation "vault" does not exist', SECRET],
  [`ERROR:  null value in column "scope" of relation "vault" violates not-null constraint\nDETAIL:  Failing row contains (2c2c, system, null, ${SECRET}).`, 'violates not-null constraint', SECRET],
] as const;

test('#59 a failing seed names psql\'s cause and the statement, never a value', () => {
  const root = mkdtempSync(join(tmpdir(), 'oconf-seed-'));
  const saved = process.env[PSQL_ENV];
  try {
    for (const [stderr, cause, value] of FAILURES) {
      const psql = join(root, 'psql');
      writeFileSync(psql, `#!/bin/sh\ncat >&2 <<'EOF'\n${stderr}\nEOF\nexit 1\n`, { mode: 0o755 });
      process.env[PSQL_ENV] = JSON.stringify([psql]);
      const sql = `INSERT INTO vault (id, user_id, encrypted_value)\n  VALUES ('2c2c2c2c-2c2c-4c2c-8c2c-2c2c2c2c2c2c', 'system', '${SECRET}')`;
      const err = (() => { try { seedSql(sql); } catch (e) { return e as Error; } assert.fail('seed did not throw'); })();
      assert.match(err.message, /^seed SQL failed \(psql 1\): INSERT INTO vault \(id, user_id, encrypted_value\)\n/);
      assert.ok(err.message.includes(cause), err.message);
      assert.ok(!err.message.includes(value) && !err.message.includes(SECRET), err.message);
      assert.equal(err.cause, undefined);
    }
    // A psql that cannot start at all still names why.
    process.env[PSQL_ENV] = JSON.stringify([join(root, 'missing-psql')]);
    assert.throws(() => seedSql(`SELECT '${SECRET}'`), (e: Error) => e.message.startsWith('seed SQL failed (psql ENOENT): SELECT \'…\'') && !e.message.includes(SECRET));
  } finally {
    if (saved === undefined) delete process.env[PSQL_ENV]; else process.env[PSQL_ENV] = saved;
    rmSync(root, { recursive: true, force: true });
  }
});

test('#59 redactSql masks literals, keys and rows, also a literal psql cut off', () => {
  assert.equal(redactSql(`LINE 1: ... VALUES ('a''b', 'cut off`), "LINE 1: ... VALUES ('…', '…'");
  assert.equal(redactSql('DETAIL:  Key (user_id, name)=(u1, k) already exists.'), 'DETAIL:  Key (user_id, name)=(…) already exists.');
  assert.equal(redactSql('ERROR:  relation "vault" does not exist'), 'ERROR:  relation "vault" does not exist');
});

// The real startDatabase against a docker that records argv and answers `exec` (the readiness query) only after
// `ready` attempts, as a container starved by other lanes' gates does.
function slowDatabase(ready: number, readyMs: string) {
  const root = mkdtempSync(join(tmpdir(), 'oconf-pressure-'));
  try {
    const bin = join(root, 'bin');
    mkdirSync(bin);
    const log = join(root, 'docker.jsonl');
    writeFileSync(log, '');
    writeFileSync(join(bin, 'docker'), `#!${process.execPath}
const fs = require('node:fs');
const args = process.argv.slice(2);
fs.appendFileSync(${JSON.stringify(log)}, JSON.stringify(args) + '\\n');
if (args[0] === 'run') process.stdout.write('c0ffee123456\\n');
if (args[0] === 'port') process.stdout.write('127.0.0.1:54321\\n');
if (args[0] === 'exec') {
  const n = fs.readFileSync(${JSON.stringify(log)}, 'utf8').split('\\n').filter((l) => l.startsWith('["exec"')).length;
  if (n <= ${ready}) { process.stderr.write('the database system is starting up'); process.exit(2); }
}
`, { mode: 0o755 });
    const script = join(root, 'check.mts');
    writeFileSync(script, `import { startDatabase } from ${JSON.stringify(new URL('../src/db.ts', import.meta.url).href)};
try { const db = await startDatabase('octipus-conformance-node-7'); console.log(db.url); db.stop(); } catch (e) { console.log('ERR ' + (e as Error).message); }`);
    const result = spawnSync(process.execPath, [TSX, '--tsconfig', join(HERE, 'tsconfig.json'), script], {
      env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, OCTIPUS_LANE_ID: 'qa-pressure', CONFORMANCE_PG_READY_MS: readyMs },
      encoding: 'utf8', timeout: 30_000,
    });
    assert.equal(result.status, 0, `${result.error ?? ''}\n${result.stderr}`);
    return { out: result.stdout.trim(), calls: readFileSync(log, 'utf8').trim().split('\n').map((l) => JSON.parse(l) as string[]) };
  } finally { rmSync(root, { recursive: true, force: true }); }
}

test('#63 a database slow under cross-lane load is waited for, and one that never answers is removed', () => {
  const slow = slowDatabase(4, '10000');
  assert.equal(slow.out, 'postgres://octipus:test@127.0.0.1:54321/octipus_test');
  assert.equal(slow.calls.filter((a) => a[0] === 'exec').length, 5);
  assert.deepEqual(slow.calls.at(-1), ['rm', '-f', '-v', 'c0ffee123456']);

  const dead = slowDatabase(1_000, '1200');
  assert.match(dead.out, /^ERR Postgres in octipus-conformance-node-qa-pressure-7 not ready after 1\.2s: /);
  // Only the launched id is removed, never a name another lane may hold.
  assert.deepEqual(dead.calls.at(-1), ['rm', '-f', '-v', 'c0ffee123456']);
  assert.equal(dead.calls.filter((a) => a[0] === 'rm').length, 2);
});

test('#63 a stack work dir has one length whatever the target name and TMPDIR', () => {
  const fixture = mkdtempSync('/tmp/oconf-wd-');
  try {
    const probe = `import { join } from 'node:path';
      import { tmpdir } from 'node:os';
      import { stackWorkName, WORK_ROOT } from './src/work-root.ts';
      const dir = (label, peer) => join(tmpdir(), stackWorkName(label, peer));
      console.log(JSON.stringify([WORK_ROOT.length, dir('conformance').length, dir('fedhost', true).length]));`;
    const seen = new Set<string>();
    for (const [dir, targetName] of [['a', 'node'], ['b'.repeat(40), 'rust'], ['c', 'a-much-longer-custom-target']] as const) {
      const tmp = join(fixture, dir);
      mkdirSync(tmp);
      seen.add(execFileSync(process.execPath, ['--import', 'tsx', '--input-type=module', '-e', probe], {
        cwd: HERE, encoding: 'utf8', timeout: 10_000, env: { ...process.env, TMPDIR: tmp, CONFORMANCE_TARGET: targetName },
      }).trim());
    }
    // 45 is the baseline's TMPDIR length; `-main` is as long as the baseline's `-node`.
    assert.deepEqual([...seen], [JSON.stringify([45, 45 + '/octipus-conformance-node'.length, 45 + '/octipus-fedhost-peer'.length])]);
  } finally { rmSync(fixture, { recursive: true, force: true }); }
});

test('#61 an agent row appearing during gateway-native is named, none passes silently', async () => {
  const { newAgentsError } = await import('../src/gateway-scenario.ts');
  const describe = (ids: string[]) => JSON.stringify(ids);
  assert.equal(newAgentsError(['a', 'b'], ['a', 'b'], describe), null);
  assert.equal(newAgentsError(['a', 'b'], ['a'], describe), null);
  assert.equal(newAgentsError(['a'], ['a', 'late', 'b2'], describe), 'agent rows appeared during gateway-native: ["late","b2"]');
});
