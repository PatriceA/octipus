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
import { inflateRawSync } from 'node:zlib';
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

// ── Passkey registration ────────────────────────────────────────────────────

// PasskeyAuth builds the options and the stored credential record itself; its
// challenge cache runs on the embedded (in-memory) storage provider. The
// attestation and refusal cases call verifyRegistrationResponse with the
// arguments PasskeyAuth.verifyRegistration passes. The clock is held at REG_AT
// for the record's createdAt and the x5c validity window.
const { initializeStorage } = await import('@/db/storage');
const { getPasskeyAuth } = await import('@/security/auth/passkey');
const { verifyRegistrationResponse } = await import('@simplewebauthn/server');
const x509 = await import('@peculiar/x509');
initializeStorage({ mode: 'embedded' });
const REG_AT_ISO = '2026-06-01T00:00:00.000Z';
const REG_AT = Date.parse(REG_AT_ISO);
const RealDate = Date;
class FixedDate extends RealDate {
  constructor(...args: unknown[]) {
    if (args.length === 0) super(REG_AT);
    else super(...(args as [string]));
  }
  static override now(): number {
    return REG_AT;
  }
}
async function atRegAt<T>(fn: () => Promise<T>): Promise<T> {
  globalThis.Date = FixedDate as DateConstructor;
  try {
    return await fn();
  } finally {
    globalThis.Date = RealDate;
  }
}
const ed25519Key = (label: string) => {
  const seedBytes = createHash('sha256').update(label).digest();
  const key = createPrivateKey({ key: Buffer.concat([Buffer.from('302e020100300506032b657004220420', 'hex'), seedBytes]), format: 'der', type: 'pkcs8' });
  const raw = Buffer.from(createPublicKey(key).export({ format: 'jwk' }).x as string, 'base64url');
  const cose = Buffer.from(isoCBOR.encode(new Map<number, number | Uint8Array>([[1, 1], [3, -8], [-1, 6], [-2, new Uint8Array(raw)]])));
  return { key, seedHex: seedBytes.toString('hex'), cose };
};
const existingCredentials = [credential, { id: isoBase64URL.fromBuffer(new Uint8Array(createHash('sha256').update('contract-passkey-id-2').digest().subarray(0, 16))), publicKey: credential.publicKey, counter: 3, createdAt: '2026-02-01T00:00:00.000Z' }];
const passkeyUser = { id: USER_ID, username: 'contract-user', passkeyCredentials: existingCredentials as unknown[] };
let storedCredentials: unknown[] = [];
repo.findById = async (id: string) => (id === USER_ID ? { ...passkeyUser } : null);
repo.update = async (_id: string, patch: Record<string, unknown>) => {
  storedCredentials = patch.passkeyCredentials as unknown[];
  return passkeyUser;
};

seed('passkey-registration-options');
const registrationOptions = (await getPasskeyAuth().generateRegistrationOptions(USER_ID, passkeyUser.username)).options;
const regChallenge = registrationOptions.challenge;
const regKey = ed25519Key('contract-passkey-registration-seed');
const regCredentialId = createHash('sha256').update('contract-passkey-registration-id').digest().subarray(0, 16);
const AAGUID = createHash('sha256').update('contract-aaguid').digest().subarray(0, 16);
type RegParts = {
  flags?: number;
  aaguid?: Buffer;
  cose?: Buffer;
  clientData?: Record<string, unknown>;
  fmt?: string;
  attStmt?: (signed: Buffer) => unknown;
  rawId?: string;
};
const regResponse = (p: RegParts = {}) => {
  const flags = p.flags ?? 0x45;
  const attested = flags & 0x40 ? Buffer.concat([p.aaguid ?? AAGUID, Buffer.from([0, regCredentialId.length]), regCredentialId, p.cose ?? regKey.cose]) : Buffer.alloc(0);
  const authData = Buffer.concat([createHash('sha256').update(rpId).digest(), Buffer.from([flags, 0, 0, 0, 0]), attested]);
  const clientData = Buffer.from(JSON.stringify({ type: 'webauthn.create', challenge: regChallenge, origin, crossOrigin: false, ...p.clientData }));
  const signed = Buffer.concat([authData, createHash('sha256').update(clientData).digest()]);
  const attStmt = p.attStmt ? p.attStmt(signed) : new Map();
  const attestationObject = isoCBOR.encode(new Map<string, unknown>([['fmt', p.fmt ?? 'none'], ['attStmt', attStmt], ['authData', new Uint8Array(authData)]]) as never);
  const id = isoBase64URL.fromBuffer(new Uint8Array(regCredentialId));
  return {
    id,
    rawId: p.rawId ?? id,
    type: 'public-key' as const,
    response: { clientDataJSON: clientData.toString('base64url'), attestationObject: Buffer.from(attestationObject).toString('base64url'), transports: ['internal', 'hybrid'] as never },
    clientExtensionResults: {},
    authenticatorAttachment: 'platform' as const,
  };
};
const edSig = (signed: Buffer) => new Uint8Array(sign(null, signed, regKey.key));
const flip = (sig: Uint8Array) => sig.map((b, i) => (i === 10 ? b ^ 1 : b));

// Packed full attestation: a self-signed RSA certificate (the SAML test IdP
// key; RSASSA-PKCS1-v1_5 is deterministic) with the id-fido-gen-ce-aaguid
// extension. Node passes no root certificates for packed, so the chain is
// not validated, only the certificate fields and the signature.
const attPem = readFileSync(join(REPO_ROOT, 'contract/fixtures/saml-keys/idp-key.pem'), 'utf-8');
const rsaAlg = { name: 'RSASSA-PKCS1-v1_5', hash: 'SHA-256' };
const attKeys = {
  privateKey: await globalThis.crypto.subtle.importKey('pkcs8', createPrivateKey(attPem).export({ type: 'pkcs8', format: 'der' }), rsaAlg, false, ['sign']),
  publicKey: await globalThis.crypto.subtle.importKey('spki', createPublicKey(attPem).export({ type: 'spki', format: 'der' }), rsaAlg, true, ['verify']),
};
const attCert = async (ou: string, aaguid: Buffer, notAfter: string) =>
  new Uint8Array(
    (
      await x509.X509CertificateGenerator.createSelfSigned({
        serialNumber: '01',
        name: `C=DE, O=Octipus Contract, OU=${ou}, CN=Contract Authenticator`,
        notBefore: new RealDate('2026-01-01T00:00:00.000Z'),
        notAfter: new RealDate(notAfter),
        signingAlgorithm: rsaAlg,
        keys: attKeys,
        extensions: [new x509.BasicConstraintsExtension(false), new x509.Extension('1.3.6.1.4.1.45724.1.1.4', false, new Uint8Array([0x04, aaguid.length, ...aaguid]))],
      })
    ).rawData,
  );
const goodCert = await attCert('Authenticator Attestation', AAGUID, '2126-01-01T00:00:00.000Z');
const x5cStmt = (cert: Uint8Array, tamper = false) => (signed: Buffer) => {
  const sig = new Uint8Array(sign('sha256', signed, attPem));
  return new Map<string, unknown>([['alg', -257], ['sig', tamper ? flip(sig) : sig], ['x5c', [cert]]]);
};
// The leaf certificate cut short inside its outer SEQUENCE: AsnParser.parse
// refuses it, so the library never reaches the field checks.
const derLen = (n: number) => (n < 0x80 ? [n] : n < 0x100 ? [0x81, n] : [0x82, n >> 8, n & 0xff]);
const tlvEnd = (b: Uint8Array, off: number) => {
  const l = b[off + 1];
  if (l < 0x80) return off + 2 + l;
  let len = 0;
  for (let i = 0; i < (l & 0x7f); i++) len = len * 256 + b[off + 2 + i];
  return off + 2 + (l & 0x7f) + len;
};
const certStart = 2 + (goodCert[1] & 0x80 ? goodCert[1] & 0x7f : 0);
const certCut = (end: number) => new Uint8Array([0x30, ...derLen(end - certStart), ...goodCert.subarray(certStart, end)]);
const tbsEnd = tlvEnd(goodCert, certStart);
// The outer signatureAlgorithm emptied to `30 00`: its AlgorithmIdentifier lacks the required OID.
const certEmptyAlg = (() => {
  const body = [...goodCert.subarray(certStart, tbsEnd), 0x30, 0x00, ...goodCert.subarray(tlvEnd(goodCert, tbsEnd))];
  return new Uint8Array([0x30, ...derLen(body.length), ...body]);
})();
// Replace one AlgorithmIdentifier while retaining valid enclosing DER lengths.
// The certificate signature is not checked for packed (no trusted roots).
const certWithSignatureAlgorithm = (outer: boolean, algorithm: number[]) => {
  const start = (off: number) => off + 2 + (goodCert[off + 1] & 0x80 ? goodCert[off + 1] & 0x7f : 0);
  let body: number[];
  if (outer) {
    body = [...goodCert.subarray(certStart, tbsEnd), ...algorithm, ...goodCert.subarray(tlvEnd(goodCert, tbsEnd))];
  } else {
    const tbsStart = start(certStart);
    const signatureStart = tlvEnd(goodCert, tlvEnd(goodCert, tbsStart)); // version, serial
    const tbs = [...goodCert.subarray(tbsStart, signatureStart), ...algorithm, ...goodCert.subarray(tlvEnd(goodCert, signatureStart), tbsEnd)];
    body = [0x30, ...derLen(tbs.length), ...tbs, ...goodCert.subarray(tbsEnd)];
  }
  return new Uint8Array([0x30, ...derLen(body.length), ...body]);
};
const es384Cose = Buffer.from(isoCBOR.encode(new Map<number, number | Uint8Array>([[1, 2], [3, -35], [-1, 2], [-2, new Uint8Array(48).fill(1)], [-3, new Uint8Array(48).fill(2)]])));
const registrationCases: Array<{ name: string; parts?: RegParts; expectedRpId?: string }> = [
  { name: 'none' },
  { name: 'none-backed-up', parts: { flags: 0x5d } },
  { name: 'packed-self', parts: { fmt: 'packed', attStmt: (s) => new Map<string, unknown>([['alg', -8], ['sig', edSig(s)]]) } },
  { name: 'packed-self-bad-signature', parts: { fmt: 'packed', attStmt: (s) => new Map<string, unknown>([['alg', -8], ['sig', flip(edSig(s))]]) } },
  { name: 'packed-x5c', parts: { fmt: 'packed', attStmt: x5cStmt(goodCert) } },
  { name: 'packed-x5c-bad-signature', parts: { fmt: 'packed', attStmt: x5cStmt(goodCert, true) } },
  { name: 'packed-x5c-wrong-ou', parts: { fmt: 'packed', attStmt: x5cStmt(await attCert('Other Unit', AAGUID, '2126-01-01T00:00:00.000Z')) } },
  { name: 'packed-x5c-aaguid-mismatch', parts: { fmt: 'packed', attStmt: x5cStmt(await attCert('Authenticator Attestation', Buffer.alloc(16, 7), '2126-01-01T00:00:00.000Z')) } },
  { name: 'packed-x5c-expired', parts: { fmt: 'packed', attStmt: x5cStmt(await attCert('Authenticator Attestation', AAGUID, '2026-03-01T00:00:00.000Z')) } },
  { name: 'packed-missing-sig', parts: { fmt: 'packed', attStmt: () => new Map<string, unknown>([['alg', -8]]) } },
  { name: 'packed-missing-alg', parts: { fmt: 'packed', attStmt: (s) => new Map<string, unknown>([['sig', edSig(s)]]) } },
  { name: 'packed-invalid-alg', parts: { fmt: 'packed', attStmt: (s) => new Map<string, unknown>([['alg', -1], ['sig', edSig(s)]]) } },
  { name: 'none-with-statement', parts: { attStmt: () => new Map<string, unknown>([['sig', new Uint8Array([1])]]) } },
  { name: 'unknown-format', parts: { fmt: 'contract-format' } },
  { name: 'none-null-statement', parts: { attStmt: () => null } },
  { name: 'packed-null-statement', parts: { fmt: 'packed', attStmt: () => null } },
  { name: 'packed-x5c-certificate-tbs-only', parts: { fmt: 'packed', attStmt: x5cStmt(certCut(tbsEnd)) } },
  { name: 'packed-x5c-certificate-without-signature', parts: { fmt: 'packed', attStmt: x5cStmt(certCut(tlvEnd(goodCert, tbsEnd))) } },
  { name: 'packed-x5c-certificate-empty-signature-algorithm', parts: { fmt: 'packed', attStmt: x5cStmt(certEmptyAlg) } },
  { name: 'packed-x5c-certificate-empty-outer-oid', parts: { fmt: 'packed', attStmt: x5cStmt(certWithSignatureAlgorithm(true, [0x30, 0x02, 0x06, 0x00])) } },
  { name: 'packed-x5c-certificate-empty-tbs-algorithm', parts: { fmt: 'packed', attStmt: x5cStmt(certWithSignatureAlgorithm(false, [0x30, 0x00])) } },
  { name: 'packed-x5c-certificate-empty-tbs-oid', parts: { fmt: 'packed', attStmt: x5cStmt(certWithSignatureAlgorithm(false, [0x30, 0x02, 0x06, 0x00])) } },
  { name: 'packed-x5c-certificate-unknown-outer-oid', parts: { fmt: 'packed', attStmt: x5cStmt(certWithSignatureAlgorithm(true, [0x30, 0x03, 0x06, 0x01, 0x2a])) } },
  { name: 'wrong-origin', parts: { clientData: { origin: 'https://evil.example' } } },
  { name: 'wrong-challenge', parts: { clientData: { challenge: 'b3RoZXItY2hhbGxlbmdl' } } },
  { name: 'wrong-type', parts: { clientData: { type: 'webauthn.get' } } },
  { name: 'wrong-rp-id', expectedRpId: 'other.example' },
  { name: 'token-binding-status', parts: { clientData: { tokenBinding: { status: 'bogus' } } } },
  { name: 'raw-id-mismatch', parts: { rawId: 'AAAA' } },
  { name: 'user-not-present', parts: { flags: 0x44 } },
  { name: 'user-not-verified', parts: { flags: 0x41 } },
  { name: 'no-attested-credential', parts: { flags: 0x05 } },
  { name: 'backed-up-without-eligibility', parts: { flags: 0x55 } },
  { name: 'unsupported-key-alg', parts: { cose: es384Cose } },
];
const registrationOutcomes = [];
for (const c of registrationCases) {
  const response = regResponse(c.parts);
  let outcome: Record<string, unknown>;
  try {
    const v = await atRegAt(() => verifyRegistrationResponse({ response, expectedChallenge: regChallenge, expectedOrigin: origin, expectedRPID: c.expectedRpId ?? rpId }));
    const info = v.registrationInfo;
    outcome = info
      ? {
          verified: v.verified,
          registrationInfo: {
            fmt: info.fmt,
            aaguid: info.aaguid,
            credentialId: info.credential.id,
            publicKey: Buffer.from(info.credential.publicKey).toString('base64'),
            counter: info.credential.counter,
            userVerified: info.userVerified,
            credentialDeviceType: info.credentialDeviceType,
            credentialBackedUp: info.credentialBackedUp,
            origin: info.origin,
            rpID: info.rpID,
          },
        }
      : { verified: v.verified };
  } catch (err) {
    outcome = { error: (err as Error).message };
  }
  registrationOutcomes.push({ name: c.name, expectedRpId: c.expectedRpId ?? rpId, response, outcome });
}

// The stored record, through PasskeyAuth (it consumes the cached challenge).
const registrationResponse = regResponse();
const registrationVerification = await atRegAt(() => getPasskeyAuth().verifyRegistration(USER_ID, registrationResponse, 'Contract laptop'));
const registeredRecord = storedCredentials[storedCredentials.length - 1];

seed('passkey-authentication-options');
const authOptionsUser = (await getPasskeyAuth().generateAuthenticationOptions(USER_ID)).options;
seed('passkey-authentication-options-anonymous');
const authOptionsAnonymous = (await getPasskeyAuth().generateAuthenticationOptions()).options;
const challengeHex = (c: string) => Buffer.from(c, 'base64url').toString('hex');
fixture('passkey-registration', 'Passkey registration (src/security/auth/passkey.ts with @simplewebauthn/server 14.1): the option JSON PasskeyAuth.generateRegistrationOptions / generateAuthenticationOptions return (challenge = 32 random bytes; pubKeyCredParams = the library default on a runtime with ML-DSA-44 WebCrypto support), the credential record PasskeyAuth.verifyRegistration appends to users.passkey_credentials for a fmt "none" response (createdAt = the clock, held at registrationAt), and verifyRegistrationResponse outcomes for fmt none, packed self attestation, packed x5c (self-signed test certificate from fixtures/saml-keys/idp-key.pem; Node configures no packed root certificates) and refusals with the library\'s messages. Credential keys are Ed25519 so signatures are deterministic.', {
  inputs: {
    rpId,
    rpName: config.security.passkeyRpName,
    origin,
    userId: USER_ID,
    userName: passkeyUser.username,
    existingCredentials,
    deviceName: 'Contract laptop',
    registrationAt: REG_AT_ISO,
    registrationAtMs: REG_AT,
    privateKeySeedHex: regKey.seedHex,
    aaguidHex: AAGUID.toString('hex'),
  },
  outputs: {
    registrationOptions,
    registrationChallengeHex: challengeHex(regChallenge),
    registrationResponse,
    credentialRecord: registeredRecord,
    authenticationOptions: {
      user: { options: authOptionsUser, challengeHex: challengeHex(authOptionsUser.challenge) },
      anonymous: { options: authOptionsAnonymous, challengeHex: challengeHex(authOptionsAnonymous.challenge) },
    },
  },
  checks: { verified: registrationVerification.verified, cases: registrationOutcomes },
});

// ── SAML ────────────────────────────────────────────────────────────────────

// SAML responses signed with xml-crypto (as an IdP would) and the verdict of
// samlify's parseLoginResponse with the SP and IdP built the way
// src/api/routes/saml.ts builds them (buildSp / buildIdp are not exported, so
// their option objects are repeated here verbatim). The keys under
// fixtures/saml-keys are test keys generated for this fixture, not secrets.
const samlify = await import('samlify');
const { SignedXml } = await import('xml-crypto');
const { mapAttr } = await import('@/api/routes/saml');
samlify.setSchemaValidator({ validate: async () => 'SkippedByOctipus' });
const samlPem = (name: string) => readFileSync(join(REPO_ROOT, 'contract/fixtures/saml-keys', name), 'utf-8');
const SAML_HOST = 'octipus.example';
const SAML_SLUG = 'contract-org';
const samlBase = config.oauth?.publicUrl ?? `https://${SAML_HOST}`;
const SP_ENTITY = `${samlBase}/api/saml/${SAML_SLUG}/metadata`;
const ACS = `${samlBase}/api/saml/${SAML_SLUG}/acs`;
const orgSso = {
  samlEntityId: 'https://idp.contract.example/metadata',
  samlSsoUrl: 'https://idp.contract.example/sso',
  samlX509Cert: samlPem('idp-cert.pem'),
  samlAttributeMap: { email: 'mail' } as Record<string, string>,
};
const samlSp = samlify.ServiceProvider({
  entityID: SP_ENTITY,
  assertionConsumerService: [{ Binding: samlify.Constants.namespace.binding.post, Location: ACS }],
  nameIDFormat: [samlify.Constants.namespace.format.emailAddress],
  wantAssertionsSigned: true,
  allowCreate: true,
});
const samlIdp = samlify.IdentityProvider({
  entityID: orgSso.samlEntityId ?? 'urn:idp',
  singleSignOnService: [{ Binding: samlify.Constants.namespace.binding.redirect, Location: orgSso.samlSsoUrl ?? '' }],
  signingCert: orgSso.samlX509Cert ?? undefined,
  wantAuthnRequestsSigned: false,
});

const SAML_NS = 'xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"';
const SUCCESS = 'urn:oasis:names:tc:SAML:2.0:status:Success';
const BEARER = 'urn:oasis:names:tc:SAML:2.0:cm:bearer';
interface SamlShape {
  root?: string;
  destination?: string;
  inResponseTo?: string;
  status?: string;
  issuer?: string;
  audience?: string;
  recipient?: string;
  scdInResponseTo?: string;
  method?: string;
  notBefore?: string;
  notOnOrAfter?: string;
  sessionNotOnOrAfter?: string;
  confirmationData?: string;
}
function samlXml(shape: SamlShape): string {
  const v = {
    root: 'samlp:Response', destination: ACS, status: SUCCESS, issuer: orgSso.samlEntityId, audience: SP_ENTITY, recipient: ACS,
    method: BEARER, notBefore: '2026-01-01T00:00:00Z', notOnOrAfter: '2126-01-01T00:00:00Z', sessionNotOnOrAfter: '2100-01-01T00:00:00Z',
    ...shape,
  };
  const opt = (name: string, value?: string) => (value ? ` ${name}="${value}"` : '');
  const data = v.confirmationData ?? `<saml:SubjectConfirmationData${opt('InResponseTo', v.scdInResponseTo)} NotOnOrAfter="${v.notOnOrAfter}"${opt('Recipient', v.recipient)}/>`;
  return `<${v.root} ${SAML_NS} ID="_response-1" Version="2.0" IssueInstant="2026-01-01T00:00:00Z"${opt('Destination', v.destination)}${opt('InResponseTo', v.inResponseTo)}>`
    + `<saml:Issuer>${orgSso.samlEntityId}</saml:Issuer><samlp:Status><samlp:StatusCode Value="${v.status}"/></samlp:Status>`
    + `<saml:Assertion ID="_assertion-1" Version="2.0" IssueInstant="2026-01-01T00:00:00Z"><saml:Issuer>${v.issuer}</saml:Issuer>`
    + `<saml:Subject><saml:NameID Format="urn:oasis:names:tc:SAML:1.1:nameid-format:emailAddress">alice@contract.example</saml:NameID>`
    + `<saml:SubjectConfirmation Method="${v.method}">${data}</saml:SubjectConfirmation></saml:Subject>`
    + `<saml:Conditions NotBefore="${v.notBefore}" NotOnOrAfter="${v.notOnOrAfter}"><saml:AudienceRestriction><saml:Audience>${v.audience}</saml:Audience></saml:AudienceRestriction></saml:Conditions>`
    + `<saml:AuthnStatement AuthnInstant="2026-01-01T00:00:00Z" SessionIndex="_session-1" SessionNotOnOrAfter="${v.sessionNotOnOrAfter}"><saml:AuthnContext><saml:AuthnContextClassRef>urn:oasis:names:tc:SAML:2.0:ac:classes:Password</saml:AuthnContextClassRef></saml:AuthnContext></saml:AuthnStatement>`
    + '<saml:AttributeStatement><!-- comments are not signed -->\n  '
    + '<saml:Attribute Name="mail"><saml:AttributeValue xsi:type="xs:string">alice@contract.example</saml:AttributeValue></saml:Attribute>\n  '
    + '<saml:Attribute Name="groups"><saml:AttributeValue xsi:type="xs:string">admins &amp; ops</saml:AttributeValue><saml:AttributeValue xsi:type="xs:string"><![CDATA[a<b>]]></saml:AttributeValue></saml:Attribute>'
    + '<saml:Attribute Name="groups"><saml:AttributeValue>third</saml:AttributeValue></saml:Attribute>'
    + '<saml:Attribute Name="uid" FriendlyName="uid&#xA;line"><saml:AttributeValue>alice</saml:AttributeValue></saml:Attribute>'
    + `</saml:AttributeStatement></saml:Assertion></${v.root}>`;
}
interface SignOptions { target?: 'assertion' | 'response'; key?: 'idp' | 'attacker'; sha1?: boolean; prefixList?: string[]; keyInfo?: boolean }
function signSaml(xml: string, o: SignOptions = {}): string {
  const key = o.key ?? 'idp';
  const onAssertion = (o.target ?? 'assertion') === 'assertion';
  const sig = new SignedXml({
    privateKey: samlPem(`${key}-key.pem`),
    publicCert: o.keyInfo === false ? undefined : samlPem(`${key}-cert.pem`),
    signatureAlgorithm: o.sha1 ? 'http://www.w3.org/2000/09/xmldsig#rsa-sha1' : 'http://www.w3.org/2001/04/xmldsig-more#rsa-sha256',
    canonicalizationAlgorithm: 'http://www.w3.org/2001/10/xml-exc-c14n#',
  });
  sig.addReference({
    xpath: onAssertion ? "/*/*[local-name(.)='Assertion']" : '/*',
    transforms: ['http://www.w3.org/2000/09/xmldsig#enveloped-signature', 'http://www.w3.org/2001/10/xml-exc-c14n#'],
    digestAlgorithm: o.sha1 ? 'http://www.w3.org/2000/09/xmldsig#sha1' : 'http://www.w3.org/2001/04/xmlenc#sha256',
    inclusiveNamespacesPrefixList: o.prefixList ?? [],
  });
  sig.computeSignature(xml, {
    prefix: 'ds',
    location: { reference: onAssertion ? "/*/*[local-name(.)='Assertion']/*[local-name(.)='Issuer']" : "/*/*[local-name(.)='Issuer']", action: 'after' },
  });
  return sig.getSignedXml();
}
async function samlVerdict(xml: string): Promise<Record<string, unknown>> {
  try {
    const { extract } = await samlSp.parseLoginResponse(samlIdp, 'post', { body: { SAMLResponse: Buffer.from(xml).toString('base64') } } as never);
    return {
      ok: true,
      issuer: extract.issuer,
      nameID: extract.nameID,
      attributes: extract.attributes,
      username: mapAttr(extract, orgSso.samlAttributeMap, 'username'),
      email: mapAttr(extract, orgSso.samlAttributeMap, 'email'),
      usernameFromGroups: mapAttr(extract, { username: 'groups' }, 'username'),
    };
  } catch (err) {
    return { ok: false, error: (err as Error).message };
  }
}
const goodSigned = signSaml(samlXml({}));
const signedAssertion = /<saml:Assertion [\s\S]*<\/saml:Assertion>/.exec(goodSigned)?.[0] ?? '';
const forgedAssertion = signedAssertion
  .replace('ID="_assertion-1"', 'ID="_forged"')
  .replace(/<ds:Signature[\s\S]*<\/ds:Signature>/, '')
  .replaceAll('alice', 'mallory');
const samlCases: Record<string, string> = {
  'ok-assertion-signed': goodSigned,
  'ok-response-signed-prefix-list': signSaml(samlXml({}), { target: 'response', prefixList: ['xs'] }),
  'ok-rsa-sha1': signSaml(samlXml({}), { sha1: true }),
  'ok-without-keyinfo': signSaml(samlXml({}), { keyInfo: false }),
  'ok-unsigned-forged-assertion-first': goodSigned.replace('<saml:Assertion ', `${forgedAssertion}<saml:Assertion `),
  'bad-unsigned': samlXml({}),
  'bad-tampered-value': goodSigned.replace('>third<', '>fourth<'),
  'bad-signature-value': goodSigned.replace(/<ds:SignatureValue>(.)/, (_m, c: string) => `<ds:SignatureValue>${c === 'A' ? 'B' : 'A'}`),
  'bad-attacker-key-with-keyinfo': signSaml(samlXml({}), { key: 'attacker' }),
  'bad-attacker-key-without-keyinfo': signSaml(samlXml({}), { key: 'attacker', keyInfo: false }),
  'bad-duplicate-id': goodSigned.replace('<saml:Assertion ', `${forgedAssertion.replace('ID="_forged"', 'ID="_assertion-1"')}<saml:Assertion `),
  'bad-wrapped-in-confirmation-data': signSaml(samlXml({ confirmationData: `<saml:SubjectConfirmationData NotOnOrAfter="2126-01-01T00:00:00Z" Recipient="${ACS}">${forgedAssertion}</saml:SubjectConfirmationData>` })),
  'bad-issuer': signSaml(samlXml({ issuer: 'https://other-idp.example/metadata' })),
  'bad-audience': signSaml(samlXml({ audience: 'https://other-sp.example/metadata' })),
  'bad-destination': signSaml(samlXml({ destination: 'https://other-sp.example/acs' })),
  'bad-recipient': signSaml(samlXml({ recipient: 'https://other-sp.example/acs' })),
  'bad-not-bearer': signSaml(samlXml({ method: 'urn:oasis:names:tc:SAML:2.0:cm:holder-of-key' })),
  'bad-in-response-to-mismatch': signSaml(samlXml({ inResponseTo: '_request-1', scdInResponseTo: '_request-2' })),
  'bad-in-response-to-unsigned': signSaml(samlXml({ inResponseTo: '_request-1' })),
  'ok-in-response-to-signed': signSaml(samlXml({ inResponseTo: '_request-1', scdInResponseTo: '_request-1' })),
  'bad-status': signSaml(samlXml({ status: 'urn:oasis:names:tc:SAML:2.0:status:Responder' })),
  'bad-expired': signSaml(samlXml({ notOnOrAfter: '2026-01-02T00:00:00Z' })),
  'bad-not-yet-valid': signSaml(samlXml({ notBefore: '2125-01-01T00:00:00Z' })),
  'bad-session-expired': signSaml(samlXml({ sessionNotOnOrAfter: '2026-01-02T00:00:00Z' })),
  'bad-message-type': signSaml(samlXml({ root: 'samlp:LogoutResponse' })),
};
const samlResults: Record<string, unknown> = {};
for (const [name, xml] of Object.entries(samlCases)) {
  samlResults[name] = { samlResponse: Buffer.from(xml).toString('base64'), node: await samlVerdict(xml) };
}
// GET /metadata (sp.getMetadata()) and GET /login (sp.createLoginRequest(idp,
// 'redirect')) for SP/IdP built as the route builds them, with generateID
// fixed and the clock held at REG_AT so the AuthnRequest is reproducible.
const SAML_REQUEST_ID = '_contract-request-1';
async function samlSpOutputs(host: string, ssoUrl: string | null): Promise<unknown> {
  const base = config.oauth?.publicUrl ?? `https://${host}`;
  // generateID is an entity setting samlify honours but ServiceProviderSettings
  // does not declare, so the options go through a variable (no excess check).
  const spOptions = {
    entityID: `${base}/api/saml/${SAML_SLUG}/metadata`,
    assertionConsumerService: [{ Binding: samlify.Constants.namespace.binding.post, Location: `${base}/api/saml/${SAML_SLUG}/acs` }],
    nameIDFormat: [samlify.Constants.namespace.format.emailAddress],
    wantAssertionsSigned: true,
    allowCreate: true,
    generateID: () => SAML_REQUEST_ID,
  };
  const sp = samlify.ServiceProvider(spOptions);
  const idp = samlify.IdentityProvider({
    entityID: orgSso.samlEntityId ?? 'urn:idp',
    singleSignOnService: [{ Binding: samlify.Constants.namespace.binding.redirect, Location: ssoUrl ?? '' }],
    signingCert: orgSso.samlX509Cert ?? undefined,
    wantAuthnRequestsSigned: false,
  });
  return atRegAt(async () => {
    const metadata = sp.getMetadata();
    try {
      const { context: redirectUrl } = sp.createLoginRequest(idp, 'redirect') as { context: string };
      const encoded = /[?&]SAMLRequest=([^&]*)/.exec(redirectUrl)?.[1] ?? '';
      const authnRequest = inflateRawSync(Buffer.from(decodeURIComponent(encoded), 'base64')).toString('utf-8');
      return { host, ssoUrl, metadata, login: { ok: true, redirectUrl, authnRequest } };
    } catch (err) {
      return { host, ssoUrl, metadata, login: { ok: false, error: (err as Error).message } };
    }
  });
}
const samlSpCases: Record<string, unknown> = {
  'contract-org': await samlSpOutputs(SAML_HOST, orgSso.samlSsoUrl),
  'escaped-values': await samlSpOutputs('a&b"<\'>{x}é.example', 'https://idp.contract.example/sso?tenant=1&x={2}&amp;'),
  'white-space-in-values': await samlSpOutputs('h\tx\r\ny  z ', ' https://idp.contract.example/s\tso\r\nx '),
  'sso-url-with-fragment': await samlSpOutputs(SAML_HOST, 'https://idp.contract.example/sso#frag'),
  'sso-url-with-empty-query': await samlSpOutputs(SAML_HOST, 'https://idp.contract.example/sso?'),
  'no-sso-url': await samlSpOutputs(SAML_HOST, null),
};
fixture('saml', 'SAML login responses for one org (src/api/routes/saml.ts, samlify 2.15.1 parseLoginResponse over xml-crypto 6.4, POST binding), signed by a test IdP key with exclusive C14N, and samlify\'s verdict for each with the SP and IdP built as the route builds them. Node ran the checks at capture time; every time window in the cases is decided the same way at validAt. spRequests: the SP metadata XML (sp.getMetadata()) and the HTTP-Redirect AuthnRequest URL (sp.createLoginRequest(idp, \'redirect\'), raw deflate + base64, inflated back as authnRequest) for the route\'s SP/IdP per host and SSO URL, with generateID fixed to requestId and the clock at issueInstant.', {
  inputs: { host: SAML_HOST, orgSlug: SAML_SLUG, publicUrl: config.oauth?.publicUrl ?? null, orgSsoConfig: { ...orgSso, samlX509Cert: 'saml-keys/idp-cert.pem' }, validAt: '2026-06-01T00:00:00.000Z' },
  outputs: { spEntityId: SP_ENTITY, acsUrl: ACS },
  cases: samlResults,
  spRequests: { requestId: SAML_REQUEST_ID, issueInstant: REG_AT_ISO, cases: samlSpCases },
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
