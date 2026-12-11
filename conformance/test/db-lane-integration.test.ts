import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

// Exercise the real docker adapter in a child, with an isolated executable that
// records argv. It cannot reach the host daemon or remove another lane's data.
function run(source: string, lane: string, rows = '') {
  const root = mkdtempSync(join(tmpdir(), 'db lane adapter '));
  try {
    const bin = join(root, 'bin');
    const log = join(root, 'docker.jsonl');
    mkdirSync(bin);
    writeFileSync(log, '');
    writeFileSync(join(bin, 'docker'), `#!${process.execPath}
const fs = require('node:fs');
const args = process.argv.slice(2);
fs.appendFileSync(process.env.QA_LOG, JSON.stringify(args) + '\\n');
if (args[0] === 'ps') process.stdout.write(process.env.QA_ROWS);
if (args[0] === 'port') process.stdout.write('127.0.0.1:54321\\n');
if (args[0] === 'exec') process.stdout.write('1\\n');
`, { mode: 0o755 });
    const script = join(root, 'check.mts');
    writeFileSync(script, `import { removeStrayContainers, startDatabase } from ${JSON.stringify(new URL('../src/db.ts', import.meta.url).href)};\n${source}`);
    const result = spawnSync(process.execPath, [fileURLToPath(new URL('../node_modules/tsx/dist/cli.mjs', import.meta.url)), '--tsconfig', fileURLToPath(new URL('../../tsconfig.json', import.meta.url)), script], {
      env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, OCTIPUS_LANE_ID: lane, QA_LOG: log, QA_ROWS: rows },
      encoding: 'utf8', timeout: 10000,
    });
    assert.equal(result.status, 0, `${result.error ?? ''}\n${result.stderr}`);
    return readFileSync(log, 'utf8').trim().split('\n').map((line) => JSON.parse(line) as string[]);
  } finally { rmSync(root, { recursive: true, force: true }); }
}

test('database start carries lane ownership and stop removes only its named database', () => {
  const calls = run("const db = await startDatabase('octipus-conformance-node-123'); db.stop();", 'qa-lane');
  const launch = calls.find((args) => args[0] === 'run');
  assert.ok(launch);
  const labels = launch.flatMap((arg, i) => arg === '--label' ? [launch[i + 1]] : []);
  assert.deepEqual(labels, ['octipus-conformance=owned', 'octipus.lane=qa-lane']);
  assert.deepEqual(calls.at(-1), ['rm', '-f', '-v', 'octipus-conformance-node-123']);
});

test('unscoped database launch omits an empty lane label', () => {
  const calls = run("const db = await startDatabase('octipus-conformance-node-123'); db.stop();", '');
  assert.equal(calls.find((args) => args[0] === 'run')?.some((arg) => arg.startsWith('octipus.lane=')), false);
});

test('sweep passes only dead owned ids to docker, preserving foreign and live databases', () => {
  const calls = run('removeStrayContainers((pid) => pid === 300);', 'mine', [
    'foreign-id octipus-conformance-node-100 theirs',
    'dead-id octipus-conformance-node-200 mine',
    'live-id octipus-conformance-node-300 mine',
  ].join('\n'));
  assert.deepEqual(calls, [
    ['ps', '-a', '--filter', 'label=octipus-conformance', '--format', '{{.ID}} {{.Names}} {{.Label "octipus.lane"}}'],
    ['rm', '-f', '-v', 'dead-id'],
  ]);
});

test('sweep never calls removal when inventory contains only another lane', () => {
  const calls = run("removeStrayContainers(() => { throw new Error('foreign pid probe'); });", 'mine', 'foreign-id legacy theirs');
  assert.equal(calls.length, 1);
  assert.equal(calls[0][0], 'ps');
});
