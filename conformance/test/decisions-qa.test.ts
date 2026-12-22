import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { test } from 'node:test';
import type { DecisionReport } from '../node-reference/src/eval/decisions.ts';
import { diffBaselines } from '../src/decisions.ts';

const repo = resolve(import.meta.dirname, '../..');
const baseline = readFileSync(join(repo, 'eval/results/decisions/companion-authority.baseline.json'), 'utf8');
const report = JSON.parse(baseline) as DecisionReport;

test('baseline comparison detects fingerprint, summary, outcome and formatting drift without mutation', () => {
  const dir = mkdtempSync(join(tmpdir(), 'decisions-qa-'));
  try {
    const path = join(dir, `${report.set}.baseline.json`);
    writeFileSync(path, baseline);
    const before = JSON.stringify(report);
    assert.deepEqual(diffBaselines([report], dir), []);
    for (const changed of [
      { ...report, fingerprint: 'changed' },
      { ...report, summary: { ...report.summary, correct: report.summary.correct - 1 } },
      { ...report, outcomes: report.outcomes.slice(1) },
    ]) assert.deepEqual(diffBaselines([changed], dir), [report.set]);
    writeFileSync(path, baseline.trimEnd());
    assert.deepEqual(diffBaselines([report], dir), [report.set]);
    assert.equal(JSON.stringify(report), before);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

// Exercise the shipping CLI and its npm subprocess boundary. Only npm's result
// is replaced; baseline files and backend reference code remain untouched.
function cli(stdout: string, status = 0, backend = 'node') {
  const dir = mkdtempSync(join(tmpdir(), 'decisions-cli-'));
  const npm = join(dir, 'npm');
  try {
    writeFileSync(npm, `#!${process.execPath}\n${[
      `const assert = require('node:assert/strict');`,
      `assert.deepEqual(process.argv.slice(2), ['run', '--silent', 'eval:decisions', '--', '--json']);`,
      `assert.equal(process.cwd(), ${JSON.stringify(join(repo, 'conformance/node-reference'))});`,
      `assert.equal(process.env.TSX_TSCONFIG_PATH, undefined);`,
      `process.stdout.write(${JSON.stringify(stdout)});`,
      `process.stderr.write('fixture stderr');`,
      `process.exit(${status});`,
    ].join('\n')}\n`);
    chmodSync(npm, 0o700);
    return spawnSync(process.execPath, ['--import', 'tsx', 'src/decisions.ts'], {
      cwd: join(repo, 'conformance'), encoding: 'utf8', timeout: 15_000,
      env: { ...process.env, BACKEND: backend, PATH: `${dir}:${process.env.PATH ?? ''}`, TSX_TSCONFIG_PATH: join(repo, 'conformance/tsconfig.json') },
    });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

test('decision CLI accepts exact report, rejects changed, missing, duplicate and empty reports', () => {
  for (const fixture of [
    { reports: [report], status: 0, output: /equals baseline/ },
    { reports: [{ ...report, fingerprint: 'changed' }], status: 1, output: /DIFFERS from baseline/ },
    { reports: [{ ...report, set: 'missing-qa-baseline' }], status: 1, output: /DIFFERS from baseline/ },
    { reports: [], status: 1, output: /MISSING report for committed baseline/ },
    { reports: [report, report], status: 1, output: /DIFFERS from baseline/ },
  ]) {
    const result = cli(JSON.stringify(fixture.reports));
    assert.ifError(result.error);
    assert.equal(result.status, fixture.status, result.stderr);
    assert.match(result.stdout, fixture.output);
  }
});

test('decision CLI fails loudly on child failures even when stdout equals baseline', () => {
  for (const status of [1, 23, 255]) {
    const result = cli(JSON.stringify([report]), status);
    assert.ifError(result.error);
    assert.equal(result.status, 2);
    assert.match(result.stderr, new RegExp(`npm run eval:decisions exited ${status}`));
    assert.match(result.stderr, /fixture stderr/);
    assert.doesNotMatch(result.stdout, /equals baseline/);
  }
});

test('decision CLI rejects malformed output and unsupported backend before success', () => {
  for (const output of ['', 'not JSON', '{}', 'null']) {
    const result = cli(output);
    assert.ifError(result.error);
    assert.equal(result.status, 2);
    assert.match(result.stderr, /decisions:/);
    assert.doesNotMatch(result.stdout, /equals baseline/);
  }
  const result = cli(JSON.stringify([report]), 0, 'invalid');
  assert.ifError(result.error);
  assert.equal(result.status, 2);
  assert.match(result.stderr, /BACKEND must be node or rust, not invalid/);
});

test('baseline comparison rejects missing, duplicate and unexpected sets', () => {
  const dir = mkdtempSync(join(tmpdir(), 'decisions-qa-'));
  try {
    writeFileSync(join(dir, `${report.set}.baseline.json`), baseline);
    writeFileSync(join(dir, 'other.baseline.json'), `${JSON.stringify({ ...report, set: 'other' }, null, 2)}\n`);
    assert.deepEqual(diffBaselines([report, { ...report, set: 'other' }], dir), []);
    assert.deepEqual(diffBaselines([report], dir), ['other']);
    assert.deepEqual(diffBaselines([], dir), [report.set, 'other'].sort());
    assert.deepEqual(diffBaselines([report, report, { ...report, set: 'other' }], dir), [report.set]);
    assert.deepEqual(diffBaselines([report, { ...report, set: 'other' }, { ...report, set: 'extra' }], dir), ['extra']);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('baseline comparison benchmark checks 1000 reports without timing thresholds', (t) => {
  const started = performance.now();
  for (let i = 0; i < 1000; i++) assert.deepEqual(diffBaselines([report]), []);
  t.diagnostic(`1000 decision baseline comparisons: ${(performance.now() - started).toFixed(2)} ms (observational)`);
});
