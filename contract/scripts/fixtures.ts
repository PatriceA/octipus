/**
 * contract/fixtures/ — on-disk and on-wire formats with known plaintext,
 * produced by the backend's own code so a Rust port can assert byte equality.
 *
 * Randomness is made deterministic without touching src/: `crypto.randomBytes`,
 * `crypto.randomInt` and `globalThis.crypto.getRandomValues` are replaced by a
 * SHA-256 counter stream before any backend module loads, and
 * `syncBuiltinESMExports()` pushes the replacement into the ESM named imports
 * (`import { randomBytes } from 'crypto'`). Each fixture reseeds the stream
 * with its own label, so fixtures do not depend on one another's order.
 *
 * Every fixture is a JSON file with `inputs`, `outputs` and `checks`; `checks`
 * are results of running the backend's own verify/decrypt path on `outputs`.
 */
import nodeCrypto, { createHash, createPrivateKey, createPublicKey, sign } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { syncBuiltinESMExports } from 'node:module';
import { join } from 'node:path';
import { applyContractEnv, CONTRACT_ENV, REPO_ROOT, report, writeStable, writeText } from './lib';

// ── Deterministic randomness ────────────────────────────────────────────────

let streamLabel = 'unseeded';
let streamCounter = 0;
function seed(label: string): void {
  streamLabel = label;
  streamCounter = 0;
}
function streamBytes(n: number): Buffer {
  const out = Buffer.alloc(n);
  for (let off = 0; off < n; off += 32) {
    createHash('sha256').update(`${streamLabel}:${streamCounter++}`).digest().copy(out, off);
  }
  return out;
}
const mutableCrypto = nodeCrypto as unknown as Record<string, unknown>;
mutableCrypto.randomBytes = (n: number, cb?: (err: Error | null, buf: Buffer) => void) => {
  const buf = streamBytes(n);
  if (cb) { cb(null, buf); return undefined; }
  return buf;
};
mutableCrypto.randomInt = (a: number, b?: number) => {
  const [min, max] = b === undefined ? [0, a] : [a, b];
  return min + (streamBytes(4).readUInt32BE(0) % (max - min));
};
const fillRandom = <T extends ArrayBufferView>(view: T): T => {
  streamBytes(view.byteLength).copy(Buffer.from(view.buffer, view.byteOffset, view.byteLength));
  return view;
};
Object.defineProperty(globalThis.crypto, 'getRandomValues', { value: fillRandom, configurable: true });
syncBuiltinESMExports();

applyContractEnv();

const { getConfig } = await import('@/config');
const cryptoUtil = await import('@/utils/crypto');
const vault = await import('@/security/vault');
const { sessionCookie, clearSessionCookie } = await import('@/api/session-cookie');
const { signArtifactToken, verifyArtifactToken } = await import('@/core/artifacts/token');
const { generateTokenPlaintext, hashToken, looksLikeApiToken } = await import('@/security/api-tokens');
const { userRepository } = await import('@/db/repositories/user-repository');
const { getTOTPAuth } = await import('@/security/auth/totp');
const otplib = await import('otplib');
const { verifyAuthenticationResponse } = await import('@simplewebauthn/server');
const { isoCBOR, isoBase64URL } = await import('@simplewebauthn/server/helpers');
const { parseManifest } = await import('@/plugins/packages/manifest');

const config = getConfig();
const MASTER_KEY = CONTRACT_ENV.MASTER_KEY;
const USER_ID = '00000000-0000-4000-8000-000000000001';
const SPACE_ID = '00000000-0000-4000-8000-000000000002';
let written = 0;
function fixture(name: string, description: string, body: Record<string, unknown>): void {
  writeStable(`fixtures/${name}.json`, { description, ...body });
  written++;
}

// ── Vault ───────────────────────────────────────────────────────────────────

await vault.initializeVault();
const masterBuf = Buffer.from(MASTER_KEY);
const pbkdf2Key = nodeCrypto.pbkdf2Sync(MASTER_KEY, 'assistant-vault-v1', 100_000, 32, 'sha256');
const legacyKey = createHash('sha256').update(MASTER_KEY).digest();
type Row = { scope: 'system' | 'user' | 'workspace' | 'space'; userId: string; workspaceId: string | null };
const vaultCases: Array<{ name: string; row: Row; plaintext: string }> = [
  { name: 'v2-user', row: { scope: 'user', userId: USER_ID, workspaceId: null }, plaintext: 'sk-contract-user-secret-0001' },
  { name: 'v2-system', row: { scope: 'system', userId: 'system', workspaceId: null }, plaintext: 'system-wide-secret' },
  { name: 'v2-workspace', row: { scope: 'workspace', userId: SPACE_ID, workspaceId: SPACE_ID }, plaintext: '{"json":"value","n":1}' },
  { name: 'v2-space', row: { scope: 'space', userId: USER_ID, workspaceId: SPACE_ID }, plaintext: 'pässwörd ✓ 🔐 unicode' },
  { name: 'v2-user-trimmed', row: { scope: 'user', userId: USER_ID, workspaceId: null }, plaintext: '  padded secret \n' },
];
const vaultOut: Record<string, unknown> = {};
for (const c of vaultCases) {
  seed(`vault:${c.name}`);
  const columns = vault.encryptForRow(c.row, c.plaintext);
  const decrypted = vault.decryptRow({ ...c.row, ...columns });
  vaultOut[c.name] = {
    inputs: { row: c.row, plaintext: c.plaintext },
    derived: { dekHex: vault.dekForRow(c.row, masterBuf).toString('hex') },
    outputs: columns,
    checks: { decryptRow: decrypted },
  };
}
for (const [name, key, keyVersion] of [['v1-pbkdf2', pbkdf2Key, 1], ['v0-sha256', legacyKey, 0]] as const) {
  seed(`vault:${name}`);
  const row: Row = { scope: 'user', userId: USER_ID, workspaceId: null };
  const plaintext = `legacy ${name} secret`;
  const enc = cryptoUtil.encrypt(plaintext, key);
  const columns = { encryptedValue: enc.ciphertext, encryptionIv: enc.iv, encryptionAuthTag: enc.authTag, keyVersion };
  vaultOut[name] = {
    inputs: { row, plaintext, note: 'Legacy rows are no longer written; the ciphertext is made with the same AES-256-GCM helper (src/utils/crypto.ts encrypt) under the legacy key, and decryptRow proves the backend still reads it.' },
    derived: { keyHex: key.toString('hex') },
    outputs: columns,
    checks: { decryptRow: vault.decryptRow({ ...row, ...columns }) },
  };
}
fixture('vault', 'Vault ciphertext (table vault: encrypted_value, encryption_iv, encryption_auth_tag, key_version). AES-256-GCM, 12-byte IV, 16-byte tag, all base64. key_version 2: HKDF-SHA256(ikm=MASTER_KEY bytes, salt="octipus-dek-salt-v2:"+id, info="octipus-vault-dek-v2:"+scope+":"+id, 32) with id = workspace_id for scope space, else user_id. key_version 1: PBKDF2-SHA256(MASTER_KEY, "assistant-vault-v1", 100000, 32). key_version 0: SHA-256(MASTER_KEY). Plaintext is trimmed before encryption.', {
  inputs: { masterKey: MASTER_KEY },
  cases: vaultOut,
});

seed('crypto:password-encryption');
const pwEnc = await cryptoUtil.encryptWithPassword('backup payload ✓', 'contract-backup-password');
fixture('password-encryption', 'encryptWithPassword (src/utils/crypto.ts): scrypt(N=16384, r=8, p=1, 32 bytes) over a 32-byte salt, then AES-256-GCM. All fields base64.', {
  inputs: { plaintext: 'backup payload ✓', password: 'contract-backup-password' },
  outputs: pwEnc,
  checks: { decryptWithPassword: await cryptoUtil.decryptWithPassword(pwEnc, 'contract-backup-password') },
});

// ── Password hash ───────────────────────────────────────────────────────────

const passwords: Record<string, unknown> = {};
for (const pw of ['correct horse battery staple', 'Pässwört-🔐-123']) {
  seed(`password:${pw}`);
  const hash = await cryptoUtil.hashPassword(pw);
  passwords[pw] = {
    outputs: { hash },
    checks: { verifyCorrect: await cryptoUtil.verifyPassword(pw, hash), verifyWrong: await cryptoUtil.verifyPassword(`${pw}x`, hash) },
  };
}
fixture('password-hash', 'hashPassword (src/utils/crypto.ts): Argon2id PHC string, m=65536 t=3 p=1, 16-byte salt, 32-byte tag, unpadded base64 (users.password_hash).', { cases: passwords });

// ── Session ─────────────────────────────────────────────────────────────────

seed('session');
const sessionToken = cryptoUtil.generateToken(32);
const httpReq = new Request('http://localhost:3005/api/auth/login');
const httpsReq = new Request('http://localhost:3005/api/auth/login', { headers: { 'x-forwarded-proto': 'https' } });
fixture('session-cookie', 'Session token (SessionManager.create: generateToken(32) = 32 random bytes as hex) and its cookie (src/api/session-cookie.ts). The server stores the session under kv key "session:" + sha256(token) hex and lists it under "user-sessions:" + userId.', {
  inputs: { token: sessionToken, maxAgeSeconds: 604800 },
  outputs: {
    tokenSha256: cryptoUtil.sha256(sessionToken),
    cacheKey: `session:${cryptoUtil.sha256(sessionToken)}`,
    userSessionsKey: `user-sessions:${USER_ID}`,
    setCookieHttp: sessionCookie(sessionToken, httpReq, { maxAge: 604800 }),
    setCookieHttps: sessionCookie(sessionToken, httpsReq, { maxAge: 604800 }),
    setCookieNoMaxAge: sessionCookie(sessionToken, httpReq),
    clearCookieHttp: clearSessionCookie(httpReq),
    clearCookieHttps: clearSessionCookie(httpsReq),
  },
});

seed('api-token');
const apiToken = generateTokenPlaintext();
fixture('api-token', 'Personal API token (src/security/api-tokens.ts): "octi_" + base64url(random bytes); only sha256 hex of the plaintext is stored.', {
  outputs: { plaintext: apiToken, sha256: hashToken(apiToken) },
  checks: { looksLikeApiToken: looksLikeApiToken(apiToken), length: apiToken.length },
});

// ── JWT-shaped artifact token ───────────────────────────────────────────────

const claims = { aid: '00000000-0000-4000-8000-0000000000a1', wid: SPACE_ID, scope: 'view' as const, iat: 1767225600, exp: 4102444800, slid: 'share-link-1' };
const artifactToken = signArtifactToken(claims);
const [h, p, s] = artifactToken.split('.');
const b64 = (x: string) => JSON.parse(Buffer.from(x, 'base64url').toString('utf8'));
fixture('jwt-artifact-token', 'The only JWT-shaped token the backend signs (src/core/artifacts/token.ts): HS256, header {"alg":"HS256","typ":"AT"}, compact base64url without padding. Key: settings artifacts.tokenSecret when >= 16 chars, else HKDF-SHA256(ikm=JWT_SECRET, salt="octipus-artifact-token-v1", info="artifact", 32). This fixture uses the JWT_SECRET path. Sessions are opaque tokens, not JWTs.', {
  inputs: { jwtSecret: CONTRACT_ENV.JWT_SECRET, claims },
  derived: { keyHex: Buffer.from(nodeCrypto.hkdfSync('sha256', Buffer.from(CONTRACT_ENV.JWT_SECRET), Buffer.from('octipus-artifact-token-v1'), 'artifact', 32)).toString('hex') },
  outputs: { token: artifactToken, header: b64(h), payload: b64(p), signature: s },
  checks: { verify: verifyArtifactToken(artifactToken, { aid: claims.aid }), verifyWrongAid: verifyArtifactToken(artifactToken, { aid: 'other' }) },
});

// ── TOTP ────────────────────────────────────────────────────────────────────

const stubUser = { id: USER_ID, username: 'contract-user', totpSecret: null as string | null, totpEnabled: false };
const repo = userRepository as unknown as Record<string, unknown>;
repo.findById = async (id: string) => (id === USER_ID ? { ...stubUser } : null);
repo.update = async (_id: string, patch: Record<string, unknown>) => Object.assign(stubUser, patch);
seed('totp');
const totp = await getTOTPAuth().generateSecret(USER_ID);
const totpKey = cryptoUtil.deriveDek(masterBuf, 'totp', 'global');
const [tIv, tTag, tCt] = (stubUser.totpSecret as string).split(':');
const epochs = [0, 59, 1111111109, 1767225600];
fixture('totp', 'TOTP enrolment record (src/security/auth/totp.ts). users.totp_secret = iv:authTag:ciphertext (base64 each) of AES-256-GCM over JSON {secret, backupCodes}; key = HKDF DEK(MASTER_KEY, scope "totp", id "global"). Secret is base32 (otplib, SHA-1, 6 digits, 30 s period); codes are verified with a 30 s epoch tolerance; a used backup code is removed and the record re-encrypted.', {
  inputs: { masterKey: MASTER_KEY, userId: USER_ID, username: stubUser.username, issuer: config.security.totpIssuer },
  derived: { keyHex: totpKey.toString('hex') },
  outputs: {
    totpSecretColumn: stubUser.totpSecret,
    totpEnabled: stubUser.totpEnabled,
    secret: totp.secret,
    backupCodes: totp.backupCodes,
    qrCodeUrl: totp.qrCodeUrl,
    codesAtEpoch: Object.fromEntries(epochs.map((epoch) => [String(epoch), otplib.generateSync({ secret: totp.secret, epoch })])),
  },
  checks: { decrypted: JSON.parse(cryptoUtil.decrypt({ iv: tIv, authTag: tTag, ciphertext: tCt }, totpKey)) },
});

// ── Passkey ─────────────────────────────────────────────────────────────────

// Ed25519: deterministic signatures, so the assertion is reproducible.
const passkeySeed = createHash('sha256').update('contract-passkey-seed').digest();
const privateKey = createPrivateKey({ key: Buffer.concat([Buffer.from('302e020100300506032b657004220420', 'hex'), passkeySeed]), format: 'der', type: 'pkcs8' });
const rawPublic = Buffer.from(createPublicKey(privateKey).export({ format: 'jwk' }).x as string, 'base64url');
const coseKey = Buffer.from(isoCBOR.encode(new Map<number, number | Uint8Array>([[1, 1], [3, -8], [-1, 6], [-2, new Uint8Array(rawPublic)]])));
const credentialId = isoBase64URL.fromBuffer(new Uint8Array(createHash('sha256').update('contract-passkey-id').digest().subarray(0, 16)));
const credential = { id: credentialId, publicKey: coseKey.toString('base64'), counter: 0, transports: ['internal', 'hybrid'], deviceName: 'Contract key', createdAt: '2026-01-01T00:00:00.000Z' };
const rpId = config.security.passkeyRpId;
const origin = config.security.passkeyOrigin;
const challenge = isoBase64URL.fromBuffer(new Uint8Array(createHash('sha256').update('contract-passkey-challenge').digest()));
const authData = Buffer.concat([createHash('sha256').update(rpId).digest(), Buffer.from([0x05]), Buffer.from([0, 0, 0, 1])]);
const clientDataJSON = Buffer.from(JSON.stringify({ type: 'webauthn.get', challenge, origin, crossOrigin: false }));
const signature = sign(null, Buffer.concat([authData, createHash('sha256').update(clientDataJSON).digest()]), privateKey);
const assertion = {
  id: credentialId,
  rawId: credentialId,
  type: 'public-key' as const,
  response: {
    clientDataJSON: clientDataJSON.toString('base64url'),
    authenticatorData: authData.toString('base64url'),
    signature: signature.toString('base64url'),
    userHandle: Buffer.from(USER_ID).toString('base64url'),
  },
  clientExtensionResults: {},
};
const verification = await verifyAuthenticationResponse({
  response: assertion,
  expectedChallenge: challenge,
  expectedOrigin: origin,
  expectedRPID: rpId,
  credential: { id: credential.id, publicKey: new Uint8Array(Buffer.from(credential.publicKey, 'base64')), counter: credential.counter, transports: credential.transports as never },
});
fixture('passkey', 'Passkey credential record as stored in users.passkey_credentials (array of these; publicKey = COSE key, standard base64) and one authentication assertion checked the way PasskeyAuth.verifyAuthentication checks it (@simplewebauthn/server). Ed25519 (COSE alg -8) keeps the signature deterministic; real authenticators mostly use ES256 (-7).', {
  inputs: { rpId, origin, challenge, privateKeySeedHex: passkeySeed.toString('hex'), userId: USER_ID },
  outputs: { credentialRecord: credential, publicKeyRawHex: rawPublic.toString('hex'), authenticationResponse: assertion },
  checks: { verified: verification.verified, newCounter: verification.authenticationInfo.newCounter, credentialId: verification.authenticationInfo.credentialID },
});

// ── Plugin manifests ────────────────────────────────────────────────────────

function manifestResult(value: unknown): unknown {
  try {
    return { ok: true, manifest: parseManifest(value) };
  } catch (err) {
    return { ok: false, error: (err as Error).message };
  }
}
const manifests: Record<string, unknown> = {};
for (const name of ['reader', 'research']) {
  const text = readFileSync(join(REPO_ROOT, 'plugins', name, 'octipus-plugin.json'), 'utf-8');
  writeText(`fixtures/plugin-manifests/${name}.octipus-plugin.json`, text);
  manifests[name] = { input: `plugin-manifests/${name}.octipus-plugin.json`, result: manifestResult(JSON.parse(text)) };
}
const reader = JSON.parse(readFileSync(join(REPO_ROOT, 'plugins/reader/octipus-plugin.json'), 'utf-8')) as Record<string, unknown>;
const variants: Record<string, Record<string, unknown>> = {
  'in-process-runtime': { ...reader, server: undefined, tools: undefined, host: undefined, ui: undefined, runtime: 'in-process', entry: 'index.mjs' },
  'in-process-with-tools-rejected': { ...reader, server: undefined, runtime: 'in-process', entry: 'index.mjs' },
  'wasm-runtime-rejected-today': { ...reader, server: undefined, runtime: 'wasm', entry: 'plugin.wasm' },
  'missing-name': { ...reader, name: undefined },
  'future-api-version': { ...reader, apiVersion: '99.0.0' },
  'bad-tool-effect': { ...reader, tools: { read_url: { effect: 'delete', description: 'x' } } },
};
for (const [name, value] of Object.entries(variants)) {
  const clean = JSON.parse(JSON.stringify(value));
  manifests[name] = { input: clean, result: manifestResult(clean) };
}
fixture('plugin-manifests', 'Plugin package manifests (octipus-plugin.json) through parseManifest (src/plugins/packages/manifest.ts): the shipped examples and edge variants, with the normalised manifest or the exact refusal message.', {
  constants: { manifestFile: 'octipus-plugin.json' },
  cases: manifests,
});

report('fixtures', { files: written + 2 });
process.exit(0);
