import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

// Exercise the real docker adapter in a child, with an isolated executable that
// records argv. It cannot reach the host daemon or remove another lane's data.
function run(source: string, lane: string, rows = '', id = '', fail = '') {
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
if (args[0] === process.env.QA_FAIL) { process.stderr.write('injected docker failure'); process.exit(41); }
if (args[0] === 'ps') process.stdout.write(process.env.QA_ROWS);
if (args[0] === 'run') process.stdout.write((process.env.QA_ID || 'c0ffee123456') + '\\n');
if (args[0] === 'port') process.stdout.write('127.0.0.1:54321\\n');
if (args[0] === 'exec') process.stdout.write('1\\n');
`, { mode: 0o755 });
    const script = join(root, 'check.mts');
    writeFileSync(script, `import { removeStrayContainers, startDatabase } from ${JSON.stringify(new URL('../src/db.ts', import.meta.url).href)};\n${source}`);
    const result = spawnSync(process.execPath, [fileURLToPath(new URL('../node_modules/tsx/dist/cli.mjs', import.meta.url)), '--tsconfig', fileURLToPath(new URL('../../tsconfig.json', import.meta.url)), script], {
      env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, OCTIPUS_LANE_ID: lane, QA_LOG: log, QA_ROWS: rows, QA_ID: id, QA_FAIL: fail },
      encoding: 'utf8', timeout: 10000,
    });
    assert.equal(result.status, 0, `${result.error ?? ''}\n${result.stderr}`);
    return readFileSync(log, 'utf8').trim().split('\n').map((line) => JSON.parse(line) as string[]);
  } finally { rmSync(root, { recursive: true, force: true }); }
}

const name = (args: string[]) => args[args.indexOf('--name') + 1];

test('database start carries lane ownership and stop removes only the container it launched', () => {
  const calls = run("const db = await startDatabase('octipus-conformance-node-123'); db.stop();", 'qa-lane', '', 'abc123abc123');
  const launch = calls.find((args) => args[0] === 'run');
  assert.ok(launch);
  const labels = launch.flatMap((arg, i) => arg === '--label' ? [launch[i + 1]] : []);
  assert.deepEqual(labels, ['octipus-conformance=owned', 'octipus.lane=qa-lane']);
  assert.equal(name(launch), 'octipus-conformance-node-qa-lane-123');
  // After launch, port/exec/teardown address the launched id only, never the shared name.
  const after = calls.slice(calls.indexOf(launch) + 1);
  assert.ok(after.every((args) => !args.includes(name(launch))), JSON.stringify(after));
  assert.deepEqual(calls.at(-1), ['rm', '-f', '-v', 'abc123abc123']);
});

test('identical base names in two lanes (same pid, separate pid namespaces) never touch each other', () => {
  const src = "const db = await startDatabase('octipus-cmp-node-42'); db.stop();";
  const a = run(src, 'lane-a', '', 'aaaaaaaaaaaa');
  const b = run(src, 'lane-b', '', 'bbbbbbbbbbbb');
  const launchA = a.find((args) => args[0] === 'run');
  const launchB = b.find((args) => args[0] === 'run');
  assert.ok(launchA && launchB);
  assert.notEqual(name(launchA), name(launchB));
  // Lane B's startup leftover removal and teardown name nothing of lane A's.
  const removedByB = b.filter((args) => args[0] === 'rm').flatMap((args) => args.slice(3));
  assert.deepEqual(removedByB, [name(launchB), 'bbbbbbbbbbbb']);
  assert.ok(!removedByB.includes(name(launchA)) && !removedByB.includes('aaaaaaaaaaaa'));
  // The pid stays last, so the own-lane sweep still recognises a live run.
  assert.match(name(launchB), /-42$/);
});

test('a launch without a container id fails and removes nothing by name', () => {
  const root = run("try { await startDatabase('octipus-x-node-7'); process.exit(1); } catch (e) { if (!/no container id/.test((e as Error).message)) throw e; }", 'l', '', 'not-an-id');
  assert.deepEqual(root.filter((args) => args[0] === 'rm'), [['rm', '-f', '-v', 'octipus-x-node-l-7']]);
});

test('unscoped database launch omits an empty lane label and keeps the given name', () => {
  const calls = run("const db = await startDatabase('octipus-conformance-node-123'); db.stop();", '');
  const launch = calls.find((args) => args[0] === 'run');
  assert.equal(launch?.some((arg) => arg.startsWith('octipus.lane=')), false);
  assert.equal(launch && name(launch), 'octipus-conformance-node-123');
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


test('port discovery failure reaps the launched id before propagating the error', () => {
  const calls = run("try { await startDatabase('octipus-cmp-node-42'); throw new Error('expected failure'); } catch (e) { if (!String(e).includes('injected docker failure')) throw e; }", 'mine', '', 'abcdef123456', 'port');
  assert.deepEqual(calls.map((args) => args[0]), ['rm', 'run', 'port', 'rm']);
  assert.deepEqual(calls.at(-1), ['rm', '-f', '-v', 'abcdef123456']);
});

test('failed launch propagates without guessing an id or starting readiness probes', () => {
  const calls = run("try { await startDatabase('octipus-cmp-node-42'); throw new Error('expected failure'); } catch (e) { if (!String(e).includes('injected docker failure')) throw e; }", 'mine', '', '', 'run');
  assert.deepEqual(calls.map((args) => args[0]), ['rm', 'run']);
});

test('full-length docker id remains intact in database handles and teardown', () => {
  const id = 'a'.repeat(64);
  const calls = run("const db = await startDatabase('octipus-cmp-node-42'); if (db.container !== 'a'.repeat(64) || db.psql[2] !== db.container) throw new Error('container handle drift'); db.stop();", 'mine', '', id);
  assert.deepEqual(calls.at(-1), ['rm', '-f', '-v', id]);
});

test('teardown failure reports owned name and id without deleting a replacement by name', () => {
  const calls = run("let diagnostic = ''; process.stderr.write = (chunk) => { diagnostic += chunk; return true; }; const db = await startDatabase('octipus-cmp-node-42'); db.stop(); if (!diagnostic.includes('could not remove octipus-cmp-node-mine-42 (abcdef123456)') || !diagnostic.includes('injected docker failure')) throw new Error('missing cleanup diagnostic');", 'mine', '', 'abcdef123456', 'rm');
  assert.deepEqual(calls.filter((args) => args[0] === 'rm'), [
    ['rm', '-f', '-v', 'octipus-cmp-node-mine-42'],
    ['rm', '-f', '-v', 'abcdef123456'],
  ]);
});
