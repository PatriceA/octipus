/**
 * Rust-made security artifacts verify in the Node backend's own code
 * (plan item 2a-1). The opposite direction, Node fixtures in Rust, is
 * rust/crates/octipus-security/tests/fixtures.rs.
 *
 * The example binary rust/crates/octipus-security/examples/security_artifacts.rs
 * prints vault rows, password hashes, a password-encrypted payload, artifact
 * tokens, a session token with its cookies and an API token. Each is checked
 * here with the function Node uses in production.
 */
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHmac, hkdfSync } from 'node:crypto';
import { fileURLToPath } from 'node:url';
import { before, describe, it } from 'node:test';
import { applyContractEnv, CONTRACT_ENV } from '../node-reference/contract/scripts/lib.ts';

const ARTIFACT_TOKEN_SECRET = 'rust-artifact-settings-secret-0123';
const manifest = fileURLToPath(new URL('../../rust/Cargo.toml', import.meta.url));

interface VaultCase {
  row: { scope: 'user' | 'system' | 'workspace' | 'space'; userId: string; workspaceId: string | null };
  plaintext: string;
  columns: { encryptedValue: string; encryptionIv: string; encryptionAuthTag: string; keyVersion: number };
}
interface Artifacts {
  vault: VaultCase[];
  passwordHashes: Array<{ password: string; hash: string }>;
  passwordEncryption: { password: string; plaintext: string; data: { ciphertext: string; iv: string; authTag: string; salt: string } };
  artifactTokens: { aid: string; jwtSecretPath: string; jwtSecretPathNoSlid: string; settingsSecretPath: string; expired: string };
  session: Record<'token' | 'cacheKey' | 'setCookieHttp' | 'setCookieHttps' | 'setCookieNoMaxAge' | 'clearCookieHttp' | 'clearCookieHttps', string>;
  apiToken: { plaintext: string; sha256: string };
  apiShapes: Array<{ value: string; valid: boolean }>;
  protocols: Array<{ value: string; https: boolean }>;
  base64: Array<{ value: string; bytes: number[] }>;
  totp: {
    record: { secret: string; backupCodes: string[] };
    column: string;
    codes: Array<{ epoch: number; code: string }>;
    uri: string;
  };
}

// The child keeps the ambient environment (cargo, rustup); this process
// then runs the backend modules on the contract environment only.
const rust = JSON.parse(
  execFileSync('cargo', ['run', '--quiet', '--manifest-path', manifest, '-p', 'octipus-security', '--example', 'security_artifacts'], {
    env: { ...process.env, ...CONTRACT_ENV, ARTIFACT_TOKEN_SECRET },
    encoding: 'utf8',
    maxBuffer: 16 * 1024 * 1024,
  }),
) as Artifacts;
applyContractEnv();

const crypto = await import('../node-reference/src/utils/crypto.ts');
const vault = await import('../node-reference/src/security/vault.ts');
const { verifyArtifactToken, _resetArtifactTokenKey } = await import('../node-reference/src/core/artifacts/token.ts');
const { sessionCookie, clearSessionCookie, requestIsHttps } = await import('../node-reference/src/api/session-cookie.ts');
const { hashToken, looksLikeApiToken } = await import('../node-reference/src/security/api-tokens.ts');

describe('Rust security artifacts verify in Node', () => {
  before(async () => {
    await vault.initializeVault();
  });

  it('decrypts every Rust vault row with decryptRow at key version 2', () => {
    assert.equal(rust.vault.length, 7);
    for (const c of rust.vault) {
      assert.equal(c.columns.keyVersion, 2);
      assert.deepEqual(vault.decryptRow({ ...c.row, ...c.columns }), { plaintext: c.plaintext.trim(), needsReencrypt: false });
    }
  });

  it('recovers Rust vault rows with mislabelled versions and preserves space identity', () => {
    for (const c of rust.vault) {
      for (const keyVersion of [-1, 0, 1, 2, 3, 2147483647]) {
        assert.deepEqual(vault.decryptRow({ ...c.row, ...c.columns, keyVersion }), {
          plaintext: c.plaintext.trim(), needsReencrypt: keyVersion !== 2,
        });
      }
      if (c.row.scope === 'space') {
        assert.deepEqual(vault.decryptRow({ ...c.row, ...c.columns, userId: 'another-owner' }), {
          plaintext: c.plaintext.trim(), needsReencrypt: false,
        });
        assert.throws(() => vault.decryptRow({ ...c.row, ...c.columns, workspaceId: null }));
      }
    }
  });

  it('refuses a Rust vault row under another owner or space, or when tampered', () => {
    const other = '00000000-0000-4000-8000-0000000000ff';
    for (const c of rust.vault) {
      const moved = c.row.scope === 'space' ? { ...c.row, workspaceId: other } : { ...c.row, userId: other };
      assert.throws(() => vault.decryptRow({ ...moved, ...c.columns }), /all known key versions/);
      const tag = Buffer.from(c.columns.encryptionAuthTag, 'base64');
      tag[0] ^= 1;
      assert.throws(() => vault.decryptRow({ ...c.row, ...c.columns, encryptionAuthTag: tag.toString('base64') }), /all known key versions/);
    }
  });

  it('verifies Rust Argon2id hashes with verifyPassword', async () => {
    for (const { password, hash } of rust.passwordHashes) {
      assert.match(hash, /^\$argon2id\$v=19\$m=65536,t=3,p=1\$[A-Za-z0-9+/]{22}\$[A-Za-z0-9+/]{43}$/);
      assert.equal(await crypto.verifyPassword(password, hash), true);
      assert.equal(await crypto.verifyPassword(`${password}x`, hash), false);
    }
  });

  it('decrypts the Rust password-encrypted payload with decryptWithPassword', async () => {
    const { password, plaintext, data } = rust.passwordEncryption;
    assert.equal(await crypto.decryptWithPassword(data, password), plaintext);
    await assert.rejects(crypto.decryptWithPassword(data, 'wrong'));
  });

  it('verifies Rust artifact tokens with verifyArtifactToken (JWT_SECRET path)', () => {
    _resetArtifactTokenKey();
    const { aid } = rust.artifactTokens;
    const full = verifyArtifactToken(rust.artifactTokens.jwtSecretPath, { aid });
    assert.deepEqual(full, {
      aid, wid: '00000000-0000-4000-8000-000000000002', scope: 'view', iat: 1767225600, exp: 4102444800, slid: 'share-link-1', aud: `artifact:${aid}`,
    });
    assert.ok(verifyArtifactToken(rust.artifactTokens.jwtSecretPathNoSlid, { aid }));
    assert.equal(verifyArtifactToken(rust.artifactTokens.jwtSecretPath, { aid: 'other' }), null);
    assert.equal(verifyArtifactToken(rust.artifactTokens.expired, { aid }), null);
    // Signed with the settings secret, so not valid under the JWT_SECRET key.
    assert.equal(verifyArtifactToken(rust.artifactTokens.settingsSecretPath, { aid }), null);
  });

  it('signs with the settings secret exactly as getSigningKey keys it', () => {
    // The settings service is not running here; this is its key branch:
    // Buffer.from(tokenSecret, 'utf8') as the HMAC-SHA256 key.
    const [h, p, s] = rust.artifactTokens.settingsSecretPath.split('.');
    assert.equal(createHmac('sha256', Buffer.from(ARTIFACT_TOKEN_SECRET, 'utf8')).update(`${h}.${p}`).digest('base64url'), s);
  });

  it('confirms Node header and claim edge semantics used by the Rust boundary tests', () => {
    _resetArtifactTokenKey();
    const key = Buffer.from(hkdfSync('sha256', Buffer.from(CONTRACT_ENV.JWT_SECRET), 'octipus-artifact-token-v1', 'artifact', 32));
    const { aid } = rust.artifactTokens;
    const body = { aid, aud: `artifact:${aid}`, scope: 'view', iat: 4102444800, exp: 4102444800, wid: { unknown: true }, extension: [1, 'two'] };
    const sign = (header: string, payload: unknown) => {
      const data = `${Buffer.from(header).toString('base64url')}.${Buffer.from(JSON.stringify(payload)).toString('base64url')}`;
      return `${data}.${createHmac('sha256', key).update(data).digest('base64url')}`;
    };
    for (const header of ['{"alg":"none"}', 'not JSON', '']) {
      const token = sign(header, body);
      assert.deepEqual(verifyArtifactToken(token, { aid }), body);
      assert.equal(verifyArtifactToken(`${token.slice(0, token.lastIndexOf('.'))}.`, { aid }), null);
    }
    for (const [field, value] of [['aid', 'other'], ['aud', 'artifact:other'], ['scope', 'edit'], ['iat', '1'], ['exp', '4102444800']] as const) {
      assert.equal(verifyArtifactToken(sign('header', { ...body, [field]: value }), { aid }), null);
    }
    for (const field of ['aid', 'aud', 'scope', 'iat', 'exp']) {
      const missing: Record<string, unknown> = { ...body };
      delete missing[field];
      assert.equal(verifyArtifactToken(sign('header', missing), { aid }), null);
    }
  });

  it('produces the cookies and kv keys Node produces for the same token', () => {
    const { token } = rust.session;
    assert.match(token, /^[0-9a-f]{64}$/);
    const http = new Request('http://localhost/');
    const https = new Request('https://localhost/');
    assert.equal(rust.session.cacheKey, `session:${crypto.sha256(token)}`);
    assert.equal(rust.session.setCookieHttp, sessionCookie(token, http, { maxAge: 604800 }));
    assert.equal(rust.session.setCookieHttps, sessionCookie(token, https, { maxAge: 604800 }));
    assert.equal(rust.session.setCookieNoMaxAge, sessionCookie(token, http));
    assert.equal(rust.session.clearCookieHttp, clearSessionCookie(http));
    assert.equal(rust.session.clearCookieHttps, clearSessionCookie(https));
  });

  it('issues API tokens Node recognises and hashes identically', () => {
    assert.equal(rust.apiToken.plaintext.length, 48);
    assert.equal(looksLikeApiToken(rust.apiToken.plaintext), true);
    assert.equal(rust.apiToken.sha256, hashToken(rust.apiToken.plaintext));
  });

  it('matches Node API-token recognition at trailing line-terminator boundaries', () => {
    for (const { value, valid } of rust.apiShapes) {
      assert.equal(valid, looksLikeApiToken(value), JSON.stringify(value));
    }
  });

  it('matches Node forwarded-proto trimming for Latin-1 whitespace', () => {
    for (const { value, https } of rust.protocols) {
      const request = new Request('http://localhost/', { headers: { 'x-forwarded-proto': value } });
      assert.equal(https, requestIsHttps(request), JSON.stringify(value));
    }
  });

  it('decodes non-ASCII base64 input to the bytes Buffer.from produces', () => {
    assert.ok(rust.base64.length > 0);
    for (const { value, bytes } of rust.base64) {
      assert.deepEqual(bytes, [...Buffer.from(value, 'base64')], JSON.stringify(value));
    }
  });

  it('decrypts a Rust TOTP record and checks its codes and enrollment URI in Node', async () => {
    const { generateSync, generateURI, verify } = await import('otplib');
    const { record, column, codes, uri } = rust.totp;
    const key = crypto.deriveDek(Buffer.from(CONTRACT_ENV.MASTER_KEY), 'totp', 'global');
    const [iv, authTag, ciphertext] = column.split(':');
    assert.deepEqual(JSON.parse(crypto.decrypt({ iv, authTag, ciphertext }, key)), record);
    assert.equal(record.backupCodes.length, 10);
    for (const code of record.backupCodes) assert.match(code, /^[A-Z0-9]{8}$/);
    for (const { epoch, code } of codes) {
      assert.equal(code, generateSync({ secret: record.secret, epoch }));
      assert.equal((await verify({ token: code, secret: record.secret, epoch, epochTolerance: 30 })).valid, true);
    }
    assert.equal(uri, generateURI({ issuer: 'Octipus QA', label: 'qa+🔐@example.test', secret: record.secret }));
    const tag = Buffer.from(authTag, 'base64');
    tag[0] ^= 1;
    assert.throws(() => crypto.decrypt({ iv, authTag: tag.toString('base64'), ciphertext }, key));
  });
});
