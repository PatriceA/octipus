import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readdirSync, readFileSync } from 'node:fs';
import { join, relative } from 'node:path';
import { performance } from 'node:perf_hooks';
import { expect, it } from 'vitest';
import { CONTRACT_DIR, REPO_ROOT } from '../scripts/lib';

function snapshot(): Record<string, string> {
  const paths = ['README.md', 'counts.json', 'openapi.json', 'ws-messages.schema.json', 'mcp-tools.json', 'db-schema.sql',
    ...readdirSync(join(CONTRACT_DIR, 'fixtures'), { recursive: true, withFileTypes: true })
      .filter((entry) => entry.isFile())
      .map((entry) => relative(CONTRACT_DIR, join(entry.parentPath, entry.name))).sort()];
  return Object.fromEntries(paths.map((path) => [path, createHash('sha256').update(readFileSync(join(CONTRACT_DIR, path))).digest('hex')]));
}

it('captures the real Node interfaces and migrated database twice with identical bytes', () => {
  const before = snapshot();
  for (let index = 0; index < 2; index++) {
    const start = performance.now();
    const run = spawnSync('npm', ['run', 'contract:capture'], {
      cwd: REPO_ROOT,
      encoding: 'utf8',
      timeout: 120_000,
      maxBuffer: 16 * 1024 * 1024,
    });
    expect(run.error, run.stderr).toBeUndefined();
    expect(run.status, `${run.stdout}\n${run.stderr}`).toBe(0);
    const captured = snapshot();
    expect(captured).toEqual(before);
    // Diagnostic benchmark only: no timing threshold that varies with host load.
    console.log(`capture ${index + 1}: exit ${run.status}, ${Object.keys(captured).length} SHA-256 hashes unchanged, ${(performance.now() - start).toFixed(0)} ms`);
  }
}, 250_000);

it('ignores conflicting ambient configuration', () => {
  const before = snapshot();
  // Pre-fix, GATEWAY_MAX_FRAME_BYTES=10 failed config validation and aborted the capture.
  const run = spawnSync('npm', ['run', 'contract:capture', '--', 'openapi', 'ws', 'mcp', 'fixtures'], {
    cwd: REPO_ROOT,
    encoding: 'utf8',
    timeout: 120_000,
    maxBuffer: 16 * 1024 * 1024,
    env: { ...process.env, GATEWAY_MAX_FRAME_BYTES: '10', MASTER_KEY: 'ambient-master-key-not-the-fixture-one', FEDERATION_MODE: 'off', MAX_UPLOAD_SIZE: '1', TZ: 'Pacific/Kiritimati', NODE_ENV: 'production' },
  });
  expect(run.error, run.stderr).toBeUndefined();
  expect(run.status, `${run.stdout}\n${run.stderr}`).toBe(0);
  expect(snapshot()).toEqual(before);
}, 150_000);

it('decrypts every vault fixture using Node vault code and rejects tampered ciphertext and wrong owner', () => {
  // A separate process isolates config and crypto globals from the test worker.
  const code = `
    import assert from 'node:assert/strict';
    import { readFileSync } from 'node:fs';
    import { applyContractEnv } from './contract/scripts/lib.ts';
    applyContractEnv();
    const vault = await import('./src/security/vault.ts');
    await vault.initializeVault();
    const fixture = JSON.parse(readFileSync('./contract/fixtures/vault.json', 'utf8'));
    for (const c of Object.values(fixture.cases)) {
      const row = { ...c.inputs.row, ...c.outputs };
      const result = vault.decryptRow(row);
      assert.equal(result.plaintext, c.inputs.plaintext.trim());
      assert.equal(result.needsReencrypt, row.keyVersion !== 2);
      const tag = Buffer.from(row.encryptionAuthTag, 'base64');
      tag[0] ^= 1;
      assert.throws(() => vault.decryptRow({ ...row, encryptionAuthTag: tag.toString('base64') }), /Decryption failed across all known key versions/);
    }
    const c = fixture.cases['v2-user'];
    assert.throws(() => vault.decryptRow({ ...c.inputs.row, ...c.outputs, userId: 'wrong-owner' }), /Decryption failed across all known key versions/);
    console.log('7 fixtures decrypted; 7 tampered tags and wrong owner rejected');
    process.exit(0);
  `;
  const run = spawnSync(process.execPath, ['--import', 'tsx', '--import', './scripts/md-loader.mjs', '--input-type=module', '-e', code], {
    cwd: REPO_ROOT,
    encoding: 'utf8',
    timeout: 30_000,
  });
  expect(run.error, run.stderr).toBeUndefined();
  expect(run.status, `${run.stdout}\n${run.stderr}`).toBe(0);
  expect(run.stdout).toContain('7 fixtures decrypted; 7 tampered tags and wrong owner rejected');
});
