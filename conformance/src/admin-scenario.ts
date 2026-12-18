/**
 * Admin, scim, saml, auth, devices, backups, logs, metrics, protection,
 * spend-budgets, verification and permissions: the contract of item 4f-4,
 * step 1. Every operation of the twelve groups is called against Node.
 *
 * Users: the voice admin (fixtures token), the seeded non-admin
 * `conformance_bob` (no password) and `conformance_carol`, a non-admin made
 * here through `POST /admin/users` so the password, TOTP, passkey, pairing
 * and token routes act on an account no earlier recording uses. A second
 * admin login session carries the impersonation window, so the fixtures
 * token never changes identity.
 *
 * Nothing leaves the machine:
 * - no OAuth provider is configured, so authorize/callback answer 400 before
 *   any redirect; the account-change routes keep their refusals (the warm
 *   calendar audit runs in `mail-recording`);
 * - SAML points at `idp.example.test` and every fetch is `redirect: manual`;
 * - no push provider is configured (Appwrite/FCM), so push tokens stay rows;
 * - no backup is started (`POST /backups/run` runs pg_dump in the
 *   background): the run route is recorded on its refusals, the list and the
 *   verify refusals are recorded for the admin.
 *
 * Process-state reads (logs, metrics with a token, TOTP secret, passkey
 * challenges) change from run to run; their success path runs unrecorded
 * with an asserted status, their refusals are recorded.
 *
 * Runs after spaces-recording on the voice-recording stack; last, so no
 * earlier recording changes.
 */

import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import { fixtures } from '../node-reference/scripts/e2e/fixtures.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { seedSql } from './db.ts';
import { BOB, BOB_TOKEN } from './notifications-scenario.ts';
import { unrecorded } from './recorder.ts';

type Body = Record<string, unknown>;
type Ok = (status: number, data: Body) => boolean;

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

const UNKNOWN = '6c6c6c6c-6c6c-4c6c-8c6c-6c6c6c6c6c6c';
const UNKNOWN2 = '6d6d6d6d-6d6d-4d6d-8d6d-6d6d6d6d6d6d';
const CAROL_SESSION = '6e6e6e6e-6e6e-4e6e-8e6e-6e6e6e6e6e6e';
const INSTANCE = 'a'.repeat(26);
const BACKUP_ID = '20260101T000000Z';
const CAROL = { username: 'conformance_carol', password: 'Carol-Passw0rd1' };
const SCIM_TOKEN = 'conf-scim-bearer-0001';
const ORG_SLUG = 'conf-admin-org';

/** Every operation of the twelve groups, for the anonymous call (refusal, or the public route's own answer). */
const ALL_OPS: Array<[string, string, unknown?]> = [
  ['GET', '/admin/approvals'],
  ['POST', `/admin/approvals/${UNKNOWN}/resolve`, { approved: true, reason: 'x' }],
  ['GET', '/admin/federation/instances'],
  ['POST', `/admin/federation/instances/${INSTANCE}/block`],
  ['POST', `/admin/federation/instances/${INSTANCE}/unblock`],
  ['GET', '/admin/group-channels'],
  ['DELETE', `/admin/group-channels/${UNKNOWN}`],
  ['PATCH', `/admin/group-channels/${UNKNOWN}`, {}],
  ['GET', '/admin/impersonate'],
  ['POST', '/admin/impersonate/stop'],
  ['POST', `/admin/impersonate/${UNKNOWN}`],
  ['GET', '/admin/notification-destinations'],
  ['POST', '/admin/notification-destinations', { channelType: 'slack', channelId: 'C0' }],
  ['DELETE', `/admin/notification-destinations/${UNKNOWN}`],
  ['GET', '/admin/orgs'],
  ['POST', '/admin/orgs', { slug: 'anon', name: 'Anon' }],
  ['GET', `/admin/orgs/${UNKNOWN}/members`],
  ['POST', `/admin/orgs/${UNKNOWN}/members`, { userId: UNKNOWN2 }],
  ['DELETE', `/admin/orgs/${UNKNOWN}/members/${UNKNOWN2}`],
  ['POST', `/admin/orgs/${UNKNOWN}/models`, { modelId: 'fake-model' }],
  ['DELETE', `/admin/orgs/${UNKNOWN}/models/fake-model`],
  ['POST', `/admin/orgs/${UNKNOWN}/skills`, { skillId: UNKNOWN2 }],
  ['DELETE', `/admin/orgs/${UNKNOWN}/skills/${UNKNOWN2}`],
  ['GET', `/admin/orgs/${UNKNOWN}/sso`],
  ['PATCH', `/admin/orgs/${UNKNOWN}/sso`, { samlEnabled: false, scimEnabled: false }],
  ['GET', `/admin/orgs/${UNKNOWN}/usage`],
  ['GET', '/admin/permission-requests'],
  ['POST', `/admin/permission-requests/${UNKNOWN}/resolve`, { approved: true, reason: 'x' }],
  ['GET', '/admin/quotas'],
  ['DELETE', `/admin/quotas/${UNKNOWN}`],
  ['GET', `/admin/quotas/${UNKNOWN}`],
  ['PATCH', `/admin/quotas/${UNKNOWN}`, {}],
  ['GET', '/admin/spend-budgets'],
  ['PUT', '/admin/spend-budgets', { userId: UNKNOWN, scopeKind: 'user', period: 'day', limitUsd: 1 }],
  ['DELETE', `/admin/spend-budgets/${UNKNOWN}`],
  ['POST', `/admin/spend-budgets/${UNKNOWN}/resume`],
  ['GET', '/admin/users'],
  ['POST', '/admin/users', { username: 'anon_user' }],
  ['PATCH', `/admin/users/${UNKNOWN}`, {}],
  ['GET', `/admin/users/${UNKNOWN}/workspaces`],
  ['GET', '/auth/api-tokens'],
  ['POST', '/auth/api-tokens', { name: 'anon' }],
  ['DELETE', `/auth/api-tokens/${UNKNOWN}`],
  ['GET', '/auth/channel-bindings'],
  ['POST', '/auth/channel-bindings/redeem', { code: 'ABC123' }],
  ['DELETE', '/auth/channel-bindings/telegram/42'],
  ['PUT', '/auth/distill-nudge', { enabled: true }],
  ['POST', '/auth/link', { code: 'ABC123' }],
  ['POST', '/auth/logout'],
  ['GET', '/auth/me'],
  ['GET', '/auth/oauth/google/accounts'],
  ['POST', '/auth/oauth/google/accounts/default', { account: 'nobody@example.com' }],
  ['GET', '/auth/oauth/google/authorize'],
  ['GET', '/auth/oauth/google/callback'],
  ['POST', '/auth/oauth/google/disconnect', {}],
  ['GET', '/auth/oauth/google/status'],
  ['POST', '/auth/passkey/register/options'],
  ['POST', '/auth/passkey/register/verify', { response: {} }],
  ['PUT', '/auth/recovery-policy', { autoApproveRecovery: true }],
  ['GET', '/auth/registration'],
  ['PUT', '/auth/timezone', { timezone: 'Europe/Berlin', source: 'user' }],
  ['POST', '/auth/totp/disable', { code: '000000' }],
  ['POST', '/auth/totp/enable', { code: '000000' }],
  ['POST', '/auth/totp/setup'],
  ['GET', '/auth/ws-ticket'],
  ['GET', '/backups'],
  ['POST', '/backups/run'],
  ['POST', `/backups/${BACKUP_ID}/verify`],
  ['GET', '/devices'],
  ['POST', '/devices/pair/generate'],
  ['PUT', '/devices/push-token', { token: 'x'.repeat(16), platform: 'android' }],
  ['DELETE', `/devices/push-token/${'x'.repeat(16)}`],
  ['DELETE', `/devices/${'0'.repeat(64)}`],
  ['GET', '/logs/recent'],
  ['GET', '/logs/stats'],
  ['GET', '/logs/stream'],
  ['GET', '/metrics'],
  ['GET', '/permission-requests/pending'],
  ['POST', `/permission-requests/${UNKNOWN}/respond`, { approved: false }],
  ['PUT', `/protection/document/${UNKNOWN}`, { level: 2 }],
  ['GET', '/spend-budgets/me'],
  ['GET', `/verification/${UNKNOWN}`],
];

export async function testAdminRecording(runner: TestRunner, _client: APIClient): Promise<void> {
  const base = process.env.API_URL ?? '';
  const send = async (method: string, path: string, body?: unknown, token: string | null = fixtures.authToken, headers: Record<string, string> = {}) => {
    const res = await fetch(`${base}${path}`, {
      method,
      redirect: 'manual',
      headers: {
        Connection: 'close',
        ...(body !== undefined ? { 'Content-Type': typeof body === 'string' ? 'application/x-www-form-urlencoded' : 'application/json' } : {}),
        ...(token ? { Authorization: `Bearer ${token}` } : {}),
        ...headers,
      },
      body: body === undefined ? undefined : typeof body === 'string' ? body : JSON.stringify(body),
    });
    const text = await res.text();
    let data: Body = {};
    try { data = JSON.parse(text) as Body; } catch { data = { text }; }
    return { status: res.status, data };
  };
  const step = (name: string, method: string, path: string, body?: unknown, ok?: Ok, token?: string | null, headers?: Record<string, string>) =>
    runner.test(name, async () => {
      const { status, data } = await send(method, path, body, token === undefined ? fixtures.authToken : token, headers);
      if (ok) check(ok(status, data), `${method} ${path}: ${status} ${JSON.stringify(data)}`);
    });
  const bob = (name: string, method: string, path: string, body?: unknown, ok?: Ok) => step(`bob: ${name}`, method, path, body, ok, BOB_TOKEN);
  /** A call whose result a later step needs. */
  const take = async (name: string, method: string, path: string, body: unknown, ok: Ok, token: string | null = fixtures.authToken, headers?: Record<string, string>) => {
    let out: Body = {};
    await runner.test(name, async () => {
      const { status, data } = await send(method, path, body, token, headers);
      check(ok(status, data), `${method} ${path}: ${status} ${JSON.stringify(data)}`);
      out = data;
    });
    return out;
  };
  /** A success path whose answer is process state or random (logs, secrets, challenges): asserted, not recorded. */
  const quiet = (name: string, method: string, path: string, body: unknown, ok: Ok, token: string | null) =>
    runner.test(`unrecorded: ${name}`, () => unrecorded(async () => {
      const { status, data } = await send(method, path, body, token);
      check(ok(status, data), `${method} ${path}: ${status} ${JSON.stringify(data)}`);
    }));
  const is = (code: number): Ok => (s) => s === code;
  const below500: Ok = (s) => s < 500;
  const any: Ok = () => true;

  /** Credential routes share a 20-per-minute bucket per IP (src/api/middleware/rate-limit.ts): start a fresh window. */
  const freshAuthWindow = (why: string) => runner.test(`fresh credential rate-limit window: ${why}`, async () => {
    seedSql(`DELETE FROM kv_store WHERE key LIKE 'ratecount:%'`);
  });

  // ── modules the groups need (channels: bindings, links, destinations; business + protection: levels) ──
  await step('POST /modules/enable', 'POST', '/modules/enable', { ids: ['channels', 'business', 'protection', 'mail'] }, is(200));

  // ── anonymous: every operation ──
  await freshAuthWindow('anonymous calls');
  for (const [method, path, body] of ALL_OPS) {
    await step(`anonymous: ${method} ${path}`, method, path, body, any, null);
  }

  // ── admin users and carol ──
  await bob('GET /admin/users', 'GET', '/admin/users', undefined, is(403));
  await step('POST /admin/users missing username', 'POST', '/admin/users', { password: CAROL.password }, is(422));
  await step('POST /admin/users short password', 'POST', '/admin/users', { username: 'conformance_short', password: 'x' }, is(422));
  const carol = await take('POST /admin/users', 'POST', '/admin/users', { ...CAROL, isAdmin: false }, (s) => s >= 200 && s < 300);
  const carolId = ((carol.user as Body | undefined)?.id ?? carol.id ?? UNKNOWN) as string;
  await step('POST /admin/users duplicate', 'POST', '/admin/users', { ...CAROL }, any);
  await step('GET /admin/users', 'GET', '/admin/users', undefined, is(200));
  await step('PATCH /admin/users/:id', 'PATCH', `/admin/users/${carolId}`, { isAdmin: false }, is(200));
  await step('PATCH /admin/users/unknown', 'PATCH', `/admin/users/${UNKNOWN}`, { isAdmin: false }, is(404));
  await step('PATCH /admin/users/:id short password', 'PATCH', `/admin/users/${carolId}`, { password: 'x' }, is(422));
  await bob('PATCH /admin/users/:id', 'PATCH', `/admin/users/${carolId}`, { isAdmin: true }, is(403));
  await step('GET /admin/users/:id/workspaces', 'GET', `/admin/users/${carolId}/workspaces`, undefined, is(200));
  await step('GET /admin/users/:id/workspaces bad id', 'GET', '/admin/users/x/workspaces', undefined, is(422));
  const me = await take('GET /auth/me (admin)', 'GET', '/auth/me', undefined, is(200));
  await step('PATCH /admin/users/:self demote', 'PATCH', `/admin/users/${me.id as string}`, { isAdmin: false }, is(400));

  // ── auth: sign-in paths ──
  await freshAuthWindow('sign-in');
  await step('GET /auth/registration', 'GET', '/auth/registration', undefined, is(200), null);
  await step('POST /auth/login wrong password', 'POST', '/auth/login', { username: CAROL.username, password: 'Wrong-Passw0rd' }, is(401), null);
  await step('POST /auth/login bad returnTo', 'POST', '/auth/login', { ...CAROL, returnTo: '//evil.example' }, is(400), null);
  await step('POST /auth/login missing password', 'POST', '/auth/login', { username: CAROL.username }, is(422), null);
  await step('POST /auth/login', 'POST', '/auth/login', { ...CAROL, returnTo: '/settings' }, is(200), null);
  await step('POST /auth/login-mobile wrong password', 'POST', '/auth/login-mobile', { username: CAROL.username, password: 'Wrong-Passw0rd' }, is(401), null);
  const mobile = await take('POST /auth/login-mobile', 'POST', '/auth/login-mobile', { ...CAROL, deviceName: 'Conf Phone' }, is(200), null);
  // A missing token must never fall back to the admin's (a logout would end the fixtures session).
  const C = (mobile.token as string | undefined) ?? 'no-carol-token';
  const spare = await take('POST /auth/login-mobile (spare session)', 'POST', '/auth/login-mobile', { ...CAROL }, is(200), null);
  await step('GET /auth/me (carol)', 'GET', '/auth/me', undefined, is(200), C);
  const S2 = (spare.token as string | undefined) ?? 'no-spare-token';
  await step('POST /auth/logout (spare session)', 'POST', '/auth/logout', undefined, is(200), S2);
  await step('GET /auth/me after logout', 'GET', '/auth/me', undefined, is(401), S2);
  await step('POST /auth/logout without a session', 'POST', '/auth/logout', undefined, any, null);
  await step('POST /auth/register short username', 'POST', '/auth/register', { username: 'ab', password: CAROL.password }, is(422), null);
  await step('POST /auth/register weak password', 'POST', '/auth/register', { username: 'conformance_dave', password: 'alllowercase1' }, below500, null);
  await step('POST /auth/register', 'POST', '/auth/register', { username: 'conformance_dave', password: 'Dave-Passw0rd1' }, below500, null);
  await step('GET /auth/ws-ticket', 'GET', '/auth/ws-ticket', undefined, is(200), C);

  // ── auth: preferences ──
  await step('PUT /auth/timezone', 'PUT', '/auth/timezone', { timezone: 'Europe/Berlin', source: 'user' }, is(200), C);
  await step('PUT /auth/timezone device after user', 'PUT', '/auth/timezone', { timezone: 'America/New_York', source: 'device' }, is(200), C);
  await step('PUT /auth/timezone unknown zone', 'PUT', '/auth/timezone', { timezone: 'Mars/Olympus', source: 'user' }, is(400), C);
  await step('PUT /auth/timezone bad source', 'PUT', '/auth/timezone', { timezone: 'UTC', source: 'gps' }, is(422), C);
  await step('PUT /auth/recovery-policy', 'PUT', '/auth/recovery-policy', { autoApproveRecovery: true }, is(200), C);
  await step('PUT /auth/recovery-policy bad body', 'PUT', '/auth/recovery-policy', { autoApproveRecovery: 'yes' }, is(422), C);
  await step('PUT /auth/distill-nudge', 'PUT', '/auth/distill-nudge', { enabled: false }, is(200), C);
  await step('PUT /auth/distill-nudge bad body', 'PUT', '/auth/distill-nudge', {}, is(422), C);
  await step('GET /auth/me after preferences', 'GET', '/auth/me', undefined, is(200), C);

  // ── auth: API tokens and channel bindings ──
  await step('GET /auth/api-tokens', 'GET', '/auth/api-tokens', undefined, is(200), C);
  await step('POST /auth/api-tokens bad expiresAt', 'POST', '/auth/api-tokens', { name: 'conf', expiresAt: 'tomorrow' }, is(400), C);
  await step('POST /auth/api-tokens bad scope', 'POST', '/auth/api-tokens', { name: 'conf', scopes: ['everything'] }, is(400), C);
  await step('POST /auth/api-tokens empty name', 'POST', '/auth/api-tokens', { name: '' }, is(422), C);
  const apiToken = await take('POST /auth/api-tokens', 'POST', '/auth/api-tokens', { name: 'conf-token', expiresAt: '2099-01-01T00:00:00Z' }, is(201), C);
  await step('GET /auth/api-tokens after', 'GET', '/auth/api-tokens', undefined, is(200), C);
  await bob('DELETE /auth/api-tokens/:id other owner', 'DELETE', `/auth/api-tokens/${apiToken.id as string}`, undefined, is(404));
  await step('DELETE /auth/api-tokens/:id', 'DELETE', `/auth/api-tokens/${apiToken.id as string}`, undefined, is(200), C);
  await step('DELETE /auth/api-tokens/:id again', 'DELETE', `/auth/api-tokens/${apiToken.id as string}`, undefined, is(404), C);
  await step('GET /auth/channel-bindings', 'GET', '/auth/channel-bindings', undefined, is(200), C);
  await step('POST /auth/channel-bindings/redeem unknown code', 'POST', '/auth/channel-bindings/redeem', { code: 'ZZZ999' }, is(400), C);
  await step('POST /auth/channel-bindings/redeem short code', 'POST', '/auth/channel-bindings/redeem', { code: 'Z' }, is(422), C);
  await step('DELETE /auth/channel-bindings/:type/:id unknown', 'DELETE', '/auth/channel-bindings/telegram/42', undefined, is(404), C);
  await step('POST /auth/link unknown code', 'POST', '/auth/link', { code: 'ZZZ999' }, below500, C);
  await step('POST /auth/link bad length', 'POST', '/auth/link', { code: 'Z' }, is(422), C);

  // ── auth: OAuth (no provider configured; account changes stay refusals) ──
  await freshAuthWindow('oauth');
  await step('GET /auth/oauth/:provider/authorize not configured', 'GET', '/auth/oauth/google/authorize', undefined, below500, C);
  await step('GET /auth/oauth/:provider/authorize unknown provider', 'GET', '/auth/oauth/yahoo/authorize', undefined, is(400), C);
  await step('GET /auth/oauth/:provider/callback without state', 'GET', '/auth/oauth/google/callback', undefined, below500, null);
  await step('GET /auth/oauth/:provider/callback provider error', 'GET', '/auth/oauth/google/callback?error=access_denied&state=x', undefined, below500, null);
  await step('GET /auth/oauth/:provider/status', 'GET', '/auth/oauth/google/status', undefined, is(200), C);
  await step('GET /auth/oauth/:provider/status unknown provider', 'GET', '/auth/oauth/yahoo/status', undefined, is(400), C);
  await step('GET /auth/oauth/:provider/accounts', 'GET', '/auth/oauth/microsoft/accounts', undefined, is(200), C);
  await step('POST /auth/oauth/:provider/accounts/default short', 'POST', '/auth/oauth/google/accounts/default', { account: 'x' }, is(422), C);
  await step('POST /auth/oauth/:provider/disconnect unknown provider', 'POST', '/auth/oauth/yahoo/disconnect', {}, is(400), C);

  // ── auth: passkeys and TOTP (no authenticator: refusals; random options unrecorded) ──
  await freshAuthWindow('passkeys');
  await quiet('POST /auth/passkey/register/options', 'POST', '/auth/passkey/register/options', undefined, is(200), C);
  await step('POST /auth/passkey/register/verify bogus', 'POST', '/auth/passkey/register/verify', { response: { id: 'x' } }, any, C);
  await step('POST /auth/passkey/register/verify missing response', 'POST', '/auth/passkey/register/verify', {}, any, C);
  await quiet('POST /auth/passkey/auth/options', 'POST', '/auth/passkey/auth/options', {}, is(200), null);
  await step('POST /auth/passkey/auth/options bad userId', 'POST', '/auth/passkey/auth/options', { userId: 42 }, is(422), null);
  await step('POST /auth/passkey/auth/verify unknown user', 'POST', '/auth/passkey/auth/verify', { userId: UNKNOWN, response: { id: 'x' } }, any, null);
  await step('POST /auth/passkey/auth/verify missing userId', 'POST', '/auth/passkey/auth/verify', { response: {} }, is(422), null);
  await freshAuthWindow('totp');
  await quiet('POST /auth/totp/setup', 'POST', '/auth/totp/setup', undefined, is(200), C);
  await step('POST /auth/totp/enable wrong code', 'POST', '/auth/totp/enable', { code: '000000' }, any, C);
  await step('POST /auth/totp/enable missing code', 'POST', '/auth/totp/enable', {}, is(422), C);
  await step('POST /auth/totp/disable wrong code', 'POST', '/auth/totp/disable', { code: '000000' }, any, C);
  await step('POST /auth/totp/disable missing code', 'POST', '/auth/totp/disable', {}, is(422), C);

  // ── devices: pairing, mobile sessions, push tokens ──
  const pairing = await take('POST /devices/pair/generate', 'POST', '/devices/pair/generate', undefined, is(200), C);
  await step('POST /devices/pair/redeem unknown code', 'POST', '/devices/pair/redeem', { code: 'f'.repeat(32) }, is(400), null);
  await step('POST /devices/pair/redeem missing code', 'POST', '/devices/pair/redeem', {}, is(422), null);
  await step('POST /devices/pair/redeem', 'POST', '/devices/pair/redeem', { code: pairing.code, deviceName: 'Conf Tablet' }, is(200), null);
  await step('POST /devices/pair/redeem again', 'POST', '/devices/pair/redeem', { code: pairing.code }, is(400), null);
  const devices = await take('GET /devices', 'GET', '/devices', undefined, is(200), C);
  await bob('GET /devices', 'GET', '/devices', undefined, is(200));
  const tablet = ((devices.devices ?? []) as Array<{ sessionId: string; deviceName: string }>).find((d) => d.deviceName === 'Conf Tablet')?.sessionId ?? '0'.repeat(64);
  await bob('DELETE /devices/:sessionId other owner', 'DELETE', `/devices/${tablet}`, undefined, is(404));
  await step('DELETE /devices/:sessionId', 'DELETE', `/devices/${tablet}`, undefined, is(200), C);
  await step('DELETE /devices/:sessionId again', 'DELETE', `/devices/${tablet}`, undefined, is(404), C);
  await step('GET /devices after revoke', 'GET', '/devices', undefined, is(200), C);
  const push = 'conf-push-token-0001';
  await step('PUT /devices/push-token', 'PUT', '/devices/push-token', { token: push, platform: 'android', deviceName: 'Conf Phone' }, is(200), C);
  await step('PUT /devices/push-token again', 'PUT', '/devices/push-token', { token: push, platform: 'ios' }, is(200), C);
  await step('PUT /devices/push-token short', 'PUT', '/devices/push-token', { token: 'short', platform: 'android' }, is(422), C);
  await step('PUT /devices/push-token bad platform', 'PUT', '/devices/push-token', { token: push, platform: 'web' }, is(422), C);
  await bob('DELETE /devices/push-token/:token other owner', 'DELETE', `/devices/push-token/${push}`, undefined, is(200));
  await step('DELETE /devices/push-token/:token', 'DELETE', `/devices/push-token/${push}`, undefined, is(200), C);
  await step('DELETE /devices/push-token/:token again', 'DELETE', `/devices/push-token/${push}`, undefined, is(200), C);

  // ── verification evidence (a seeded chat session of carol's) ──
  await runner.test('seed a chat session of carol with two checks', async () => {
    seedSql(`
      INSERT INTO sessions (id, user_id, channel_type, channel_id, title)
        VALUES ('${CAROL_SESSION}', '${carolId}', 'web', 'conf', 'Conf verified');
      INSERT INTO verification_evidence (session_id, stage, kind, passed, confidence, detail, created_at) VALUES
        ('${CAROL_SESSION}', 'qa', 'qa_verdict', true, 'high', '{"note":"ok"}', '2026-01-01T00:00:00Z'),
        ('${CAROL_SESSION}', null, 'pre_verify', false, null, null, '2026-01-02T00:00:00Z');
    `);
  });
  await step('GET /verification/:sessionId', 'GET', `/verification/${CAROL_SESSION}`, undefined, is(200), C);
  await step('GET /verification/:sessionId admin by id', 'GET', `/verification/${CAROL_SESSION}`, undefined, is(200));
  await bob('GET /verification/:sessionId other owner', 'GET', `/verification/${CAROL_SESSION}`, undefined, is(404));
  await step('GET /verification/unknown', 'GET', `/verification/${UNKNOWN}`, undefined, is(404), C);
  await step('GET /verification/not-a-uuid', 'GET', '/verification/x', undefined, any, C);

  // ── protection (a case of carol's) ──
  const kase = await take('POST /cases (setup)', 'POST', '/cases', { title: 'Conf protected case' }, (s) => s >= 200 && s < 300, C);
  const caseId = ((kase.case as Body | undefined)?.id ?? kase.id ?? UNKNOWN) as string;
  await step('PUT /protection/case/:id', 'PUT', `/protection/case/${caseId}`, { level: 2 }, is(200), C);
  await step('PUT /protection/case/:id lower', 'PUT', `/protection/case/${caseId}`, { level: 1 }, is(200), C);
  await step('PUT /protection/case/:id unclear', 'PUT', `/protection/case/${caseId}`, { level: null }, is(200), C);
  await step('PUT /protection/case/:id bad level', 'PUT', `/protection/case/${caseId}`, { level: 5 }, is(422), C);
  await step('PUT /protection/case/:id missing level', 'PUT', `/protection/case/${caseId}`, {}, is(422), C);
  await step('PUT /protection/unknown kind', 'PUT', `/protection/note/${caseId}`, { level: 2 }, any, C);
  await bob('PUT /protection/case/:id other owner', 'PUT', `/protection/case/${caseId}`, { level: 3 }, is(404));
  await step('PUT /protection/document/unknown', 'PUT', `/protection/document/${UNKNOWN}`, { level: 3 }, is(404), C);
  await step('PUT /protection/record/unknown', 'PUT', `/protection/record/${UNKNOWN}`, { level: 3 }, below500, C);
  await step('PUT /protection/mail/unknown', 'PUT', `/protection/mail/${UNKNOWN}`, { level: 3 }, below500, C);

  // ── permissions (no agent is waiting) ──
  await step('GET /permission-requests/pending', 'GET', '/permission-requests/pending', undefined, is(200), C);
  await step('POST /permission-requests/:id/respond unknown', 'POST', `/permission-requests/${UNKNOWN}/respond`, { approved: true }, below500, C);
  await step('POST /permission-requests/:id/respond bad body', 'POST', `/permission-requests/${UNKNOWN}/respond`, { approved: 'yes' }, is(422), C);
  await step('GET /admin/permission-requests', 'GET', '/admin/permission-requests', undefined, is(200));
  await bob('GET /admin/permission-requests', 'GET', '/admin/permission-requests', undefined, is(403));
  await step('POST /admin/permission-requests/:id/resolve unknown', 'POST', `/admin/permission-requests/${UNKNOWN}/resolve`, { approved: false, reason: 'conformance' }, below500);
  await step('POST /admin/permission-requests/:id/resolve no reason', 'POST', `/admin/permission-requests/${UNKNOWN}/resolve`, { approved: false }, is(422));
  await step('GET /admin/approvals', 'GET', '/admin/approvals', undefined, is(200));
  await bob('GET /admin/approvals', 'GET', '/admin/approvals', undefined, is(403));
  await step('POST /admin/approvals/:id/resolve unknown', 'POST', `/admin/approvals/${UNKNOWN}/resolve`, { approved: true, reason: 'conformance' }, below500);
  await step('POST /admin/approvals/:id/resolve empty reason', 'POST', `/admin/approvals/${UNKNOWN}/resolve`, { approved: true, reason: '' }, is(422));

  // ── quotas and spend budgets ──
  await step('GET /admin/quotas', 'GET', '/admin/quotas', undefined, is(200));
  await step('GET /admin/quotas/:userId', 'GET', `/admin/quotas/${carolId}`, undefined, is(200));
  await step('GET /admin/quotas/unknown', 'GET', `/admin/quotas/${UNKNOWN}`, undefined, is(404));
  await step('PATCH /admin/quotas/:userId', 'PATCH', `/admin/quotas/${carolId}`, { maxConcurrentAgents: 2, maxTokensPerDay: 50000 }, is(200));
  await step('PATCH /admin/quotas/:userId zero', 'PATCH', `/admin/quotas/${carolId}`, { maxConcurrentAgents: 0 }, is(400));
  await step('PATCH /admin/quotas/unknown', 'PATCH', `/admin/quotas/${UNKNOWN}`, { maxConcurrentAgents: 1 }, is(404));
  await step('GET /admin/quotas/:userId after', 'GET', `/admin/quotas/${carolId}`, undefined, is(200));
  await bob('PATCH /admin/quotas/:userId', 'PATCH', `/admin/quotas/${carolId}`, { maxConcurrentAgents: 9 }, is(403));
  await step('DELETE /admin/quotas/:userId', 'DELETE', `/admin/quotas/${carolId}`, undefined, below500);
  await step('DELETE /admin/quotas/unknown', 'DELETE', `/admin/quotas/${UNKNOWN}`, undefined, is(404));
  await step('GET /admin/spend-budgets', 'GET', '/admin/spend-budgets', undefined, is(200));
  await step('GET /admin/spend-budgets bad userId', 'GET', '/admin/spend-budgets?userId=x', undefined, is(422));
  await step('PUT /admin/spend-budgets zero limit', 'PUT', '/admin/spend-budgets', { userId: carolId, scopeKind: 'user', period: 'day', limitUsd: 0 }, is(400));
  await step('PUT /admin/spend-budgets bad warnRatio', 'PUT', '/admin/spend-budgets', { userId: carolId, scopeKind: 'user', period: 'day', limitUsd: 1, warnRatio: 2 }, is(400));
  await step('PUT /admin/spend-budgets role without ref', 'PUT', '/admin/spend-budgets', { userId: carolId, scopeKind: 'role', period: 'day', limitUsd: 1 }, is(400));
  await step('PUT /admin/spend-budgets workspace not a uuid', 'PUT', '/admin/spend-budgets', { userId: carolId, scopeKind: 'workspace', scopeRef: 'x', period: 'day', limitUsd: 1 }, is(400));
  await step('PUT /admin/spend-budgets unknown group channel', 'PUT', '/admin/spend-budgets', { userId: carolId, scopeKind: 'group_channel', scopeRef: UNKNOWN, period: 'day', limitUsd: 1 }, is(404));
  await step('PUT /admin/spend-budgets unknown user', 'PUT', '/admin/spend-budgets', { userId: UNKNOWN, scopeKind: 'user', period: 'day', limitUsd: 1 }, is(404));
  await step('PUT /admin/spend-budgets bad period', 'PUT', '/admin/spend-budgets', { userId: carolId, scopeKind: 'user', period: 'week', limitUsd: 1 }, is(422));
  const budget = await take('PUT /admin/spend-budgets', 'PUT', '/admin/spend-budgets', { userId: carolId, scopeKind: 'user', period: 'month', limitUsd: 5, warnRatio: 0.5 }, is(200));
  await step('PUT /admin/spend-budgets same scope', 'PUT', '/admin/spend-budgets', { userId: carolId, scopeKind: 'user', period: 'month', limitUsd: 6 }, is(200));
  await step('GET /admin/spend-budgets?userId', 'GET', `/admin/spend-budgets?userId=${carolId}`, undefined, is(200));
  await step('GET /spend-budgets/me', 'GET', '/spend-budgets/me', undefined, is(200), C);
  await bob('GET /spend-budgets/me', 'GET', '/spend-budgets/me', undefined, is(200));
  await step('POST /admin/spend-budgets/:id/resume', 'POST', `/admin/spend-budgets/${budget.id as string}/resume`, undefined, is(200));
  await step('POST /admin/spend-budgets/unknown/resume', 'POST', `/admin/spend-budgets/${UNKNOWN}/resume`, undefined, is(404));
  await bob('DELETE /admin/spend-budgets/:id', 'DELETE', `/admin/spend-budgets/${budget.id as string}`, undefined, is(403));
  await step('DELETE /admin/spend-budgets/:id', 'DELETE', `/admin/spend-budgets/${budget.id as string}`, undefined, is(200));
  await step('DELETE /admin/spend-budgets/:id again', 'DELETE', `/admin/spend-budgets/${budget.id as string}`, undefined, is(404));
  await step('DELETE /admin/spend-budgets/bad', 'DELETE', '/admin/spend-budgets/x', undefined, is(422));

  // ── notification destinations, group channels, federation ──
  await step('GET /admin/notification-destinations', 'GET', '/admin/notification-destinations', undefined, is(200));
  await step('POST /admin/notification-destinations bad type', 'POST', '/admin/notification-destinations', { channelType: 'fax', channelId: '1' }, is(400));
  await step('POST /admin/notification-destinations blank id', 'POST', '/admin/notification-destinations', { channelType: 'slack', channelId: '  ' }, is(400));
  await step('POST /admin/notification-destinations unknown org', 'POST', '/admin/notification-destinations', { channelType: 'slack', channelId: 'C0CONF', orgId: UNKNOWN }, is(404));
  const dest = await take('POST /admin/notification-destinations', 'POST', '/admin/notification-destinations', { channelType: 'Slack', channelId: 'C0CONF', label: 'alerts' }, is(201));
  await step('POST /admin/notification-destinations duplicate', 'POST', '/admin/notification-destinations', { channelType: 'slack', channelId: 'C0CONF' }, is(409));
  await step('GET /admin/notification-destinations after', 'GET', '/admin/notification-destinations', undefined, is(200));
  await step('DELETE /admin/notification-destinations/:id', 'DELETE', `/admin/notification-destinations/${(dest.destination as Body | undefined)?.id ?? dest.id}`, undefined, is(200));
  await step('DELETE /admin/notification-destinations/unknown', 'DELETE', `/admin/notification-destinations/${UNKNOWN}`, undefined, is(404));
  await step('GET /admin/group-channels', 'GET', '/admin/group-channels', undefined, is(200));
  await step('PATCH /admin/group-channels/unknown', 'PATCH', `/admin/group-channels/${UNKNOWN}`, { mode: 'mention' }, below500);
  await step('PATCH /admin/group-channels/bad', 'PATCH', '/admin/group-channels/x', {}, is(422));
  await step('DELETE /admin/group-channels/unknown', 'DELETE', `/admin/group-channels/${UNKNOWN}`, undefined, is(404));
  await bob('GET /admin/group-channels', 'GET', '/admin/group-channels', undefined, is(403));
  await step('GET /admin/federation/instances', 'GET', '/admin/federation/instances', undefined, is(200));
  await step('POST /admin/federation/instances/:id/block unknown', 'POST', `/admin/federation/instances/${INSTANCE}/block`, undefined, below500);
  await step('POST /admin/federation/instances/:id/unblock unknown', 'POST', `/admin/federation/instances/${INSTANCE}/unblock`, undefined, below500);
  await step('POST /admin/federation/instances/bad/block', 'POST', '/admin/federation/instances/x/block', undefined, is(422));
  await bob('GET /admin/federation/instances', 'GET', '/admin/federation/instances', undefined, is(403));

  // ── impersonation (on a second admin session) ──
  await freshAuthWindow('second admin login');
  const second = await take('POST /auth/login-mobile (admin, second session)', 'POST', '/auth/login-mobile', { username: 'conformance_voice_admin', password: fixtures.testPassword }, is(200), null);
  const A2 = (second.token as string | undefined) ?? 'no-second-admin-token';
  await step('POST /admin/impersonate/:self', 'POST', `/admin/impersonate/${me.id as string}`, {}, is(400), A2);
  await step('POST /admin/impersonate/unknown', 'POST', `/admin/impersonate/${UNKNOWN}`, {}, is(404), A2);
  await step('POST /admin/impersonate/:id long reason', 'POST', `/admin/impersonate/${carolId}`, { reason: 'x'.repeat(501) }, is(422), A2);
  await bob('POST /admin/impersonate/:id', 'POST', `/admin/impersonate/${carolId}`, {}, is(403));
  await step('POST /admin/impersonate/stop none active', 'POST', '/admin/impersonate/stop', undefined, is(404), A2);
  await step('POST /admin/impersonate/:id', 'POST', `/admin/impersonate/${carolId}`, { reason: 'conformance check' }, is(200), A2);
  await step('GET /auth/me while impersonating', 'GET', '/auth/me', undefined, is(200), A2);
  await step('PUT /auth/timezone while impersonating', 'PUT', '/auth/timezone', { timezone: 'UTC', source: 'user' }, is(403), A2);
  await step('GET /admin/impersonate', 'GET', '/admin/impersonate?limit=5', undefined, is(200));
  await step('POST /admin/impersonate/stop', 'POST', '/admin/impersonate/stop', undefined, is(200), A2);
  await step('GET /auth/me after stop', 'GET', '/auth/me', undefined, is(200), A2);
  await step('POST /auth/logout (second admin session)', 'POST', '/auth/logout', undefined, is(200), A2);

  // ── orgs: members, models, skills, SSO, usage ──
  await step('GET /admin/orgs', 'GET', '/admin/orgs', undefined, is(200));
  await step('POST /admin/orgs bad slug', 'POST', '/admin/orgs', { slug: '', name: 'x' }, is(422));
  const org = await take('POST /admin/orgs', 'POST', '/admin/orgs', { slug: ORG_SLUG, name: 'Conf Admin Org' }, is(201));
  const O = `/admin/orgs/${org.id as string}`;
  await step('POST /admin/orgs duplicate slug', 'POST', '/admin/orgs', { slug: ORG_SLUG, name: 'Again' }, below500);
  await step('GET /admin/orgs/:id/members', 'GET', `${O}/members`, undefined, is(200));
  await step('POST /admin/orgs/:id/members', 'POST', `${O}/members`, { userId: carolId }, (s) => s >= 200 && s < 300);
  await step('POST /admin/orgs/:id/members unknown user', 'POST', `${O}/members`, { userId: UNKNOWN }, below500);
  await step('GET /admin/orgs/:id/members after', 'GET', `${O}/members`, undefined, is(200));
  await bob('GET /admin/orgs/:id/members', 'GET', `${O}/members`, undefined, is(403));
  const models = await take('GET /models (setup)', 'GET', '/models', undefined, is(200));
  const modelId = /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/.exec(JSON.stringify(models))?.[0] ?? UNKNOWN;
  await step('POST /admin/orgs/:id/models', 'POST', `${O}/models`, { modelId }, is(200));
  await step('POST /admin/orgs/:id/models unknown', 'POST', `${O}/models`, { modelId: UNKNOWN }, is(404));
  await step('POST /admin/orgs/:id/models not a uuid', 'POST', `${O}/models`, { modelId: 'fake-model' }, any);
  await step('DELETE /admin/orgs/:id/models/:modelId', 'DELETE', `${O}/models/${modelId}`, undefined, is(200));
  await step('DELETE /admin/orgs/:id/models/unknown', 'DELETE', `${O}/models/${UNKNOWN}`, undefined, is(404));
  await step('POST /admin/orgs/:id/skills unknown', 'POST', `${O}/skills`, { skillId: UNKNOWN }, below500);
  await step('DELETE /admin/orgs/:id/skills/unknown', 'DELETE', `${O}/skills/${UNKNOWN}`, undefined, below500);
  await step('GET /admin/orgs/:id/usage', 'GET', `${O}/usage`, undefined, is(200));
  await step('GET /admin/orgs/:id/usage since', 'GET', `${O}/usage?since=2000-01-01T00:00:00Z`, undefined, is(200));
  await step('GET /admin/orgs/:id/sso default', 'GET', `${O}/sso`, undefined, is(200));
  await step('PATCH /admin/orgs/:id/sso missing flags', 'PATCH', `${O}/sso`, { samlEnabled: true }, is(422));

  // ── SAML and SCIM (org with SSO on; the IdP is never contacted) ──
  await step('GET /saml/:orgSlug/metadata before SSO', 'GET', `/saml/${ORG_SLUG}/metadata`, undefined, is(404), null);
  await step('create the SCIM bearer as a system secret', 'POST', '/vault', { name: 'conf_scim_token', value: SCIM_TOKEN, credentialType: 'api_key', systemLevel: true }, (s) => s >= 200 && s < 300);
  await step('PATCH /admin/orgs/:id/sso', 'PATCH', `${O}/sso`, {
    samlEnabled: true,
    samlEntityId: 'https://idp.example.test/entity',
    samlSsoUrl: 'https://idp.example.test/sso',
    samlX509Cert: 'MIIBconformance',
    samlAttributeMap: { email: 'mail' },
    scimEnabled: true,
    scimTokenVaultRef: 'conf_scim_token',
  }, is(200));
  await step('GET /admin/orgs/:id/sso', 'GET', `${O}/sso`, undefined, is(200));
  await step('GET /saml/:orgSlug/metadata', 'GET', `/saml/${ORG_SLUG}/metadata`, undefined, any, null);
  await step('GET /saml/:orgSlug/login', 'GET', `/saml/${ORG_SLUG}/login`, undefined, any, null);
  await step('POST /saml/:orgSlug/acs no response', 'POST', `/saml/${ORG_SLUG}/acs`, 'RelayState=x', any, null);
  await step('POST /saml/:orgSlug/acs bogus response', 'POST', `/saml/${ORG_SLUG}/acs`, 'SAMLResponse=PHNhbWw%2BPC9zYW1sPg%3D%3D', any, null);
  await step('GET /saml/unknown/login', 'GET', '/saml/no-such-org/login', undefined, is(404), null);
  const scim = { Authorization: `Bearer ${SCIM_TOKEN}` };
  await step('GET /scim/v2/Users wrong bearer', 'GET', '/scim/v2/Users', undefined, is(401), null, { Authorization: 'Bearer nope' });
  await step('GET /scim/v2/Users', 'GET', '/scim/v2/Users', undefined, is(200), null, scim);
  await step('GET /scim/v2/Users filter', 'GET', `/scim/v2/Users?filter=${encodeURIComponent('userName eq "conformance_carol"')}`, undefined, below500, null, scim);
  await step('POST /scim/v2/Users missing userName', 'POST', '/scim/v2/Users', { schemas: ['urn:ietf:params:scim:schemas:core:2.0:User'], active: true }, is(422), null, scim);
  const erin = await take('POST /scim/v2/Users', 'POST', '/scim/v2/Users', { schemas: ['urn:ietf:params:scim:schemas:core:2.0:User'], userName: 'conformance_erin', active: true, emails: [{ value: 'erin@example.test', primary: true }] }, (s) => s >= 200 && s < 300, null, scim);
  await step('POST /scim/v2/Users again', 'POST', '/scim/v2/Users', { schemas: ['urn:ietf:params:scim:schemas:core:2.0:User'], userName: 'conformance_erin', active: true }, below500, null, scim);
  await step('GET /scim/v2/Users/:id', 'GET', `/scim/v2/Users/${erin.id as string}`, undefined, is(200), null, scim);
  await step('GET /scim/v2/Users/unknown', 'GET', `/scim/v2/Users/${UNKNOWN}`, undefined, is(404), null, scim);
  await step('PATCH /scim/v2/Users/:id deactivate', 'PATCH', `/scim/v2/Users/${erin.id as string}`, { schemas: ['urn:ietf:params:scim:api:messages:2.0:PatchOp'], Operations: [{ op: 'replace', path: 'active', value: false }] }, below500, null, scim);
  await step('PATCH /scim/v2/Users/:id bad body', 'PATCH', `/scim/v2/Users/${erin.id as string}`, { Operations: 'x' }, is(422), null, scim);
  await step('PATCH /scim/v2/Users/unknown', 'PATCH', `/scim/v2/Users/${UNKNOWN}`, { schemas: ['urn:ietf:params:scim:api:messages:2.0:PatchOp'], Operations: [{ op: 'replace', path: 'active', value: true }] }, is(404), null, scim);
  await step('GET /scim/v2/Groups', 'GET', '/scim/v2/Groups', undefined, is(200), null, scim);
  await step('DELETE /scim/v2/Users/:id', 'DELETE', `/scim/v2/Users/${erin.id as string}`, undefined, below500, null, scim);
  await step('DELETE /scim/v2/Users/unknown', 'DELETE', `/scim/v2/Users/${UNKNOWN}`, undefined, is(404), null, scim);
  await step('DELETE /admin/orgs/:id/members/:userId', 'DELETE', `${O}/members/${carolId}`, undefined, is(200));
  await step('DELETE /admin/orgs/:id/members/:userId again', 'DELETE', `${O}/members/${carolId}`, undefined, is(404));

  // ── backups, logs, metrics (process state: refusals recorded, success unrecorded) ──
  await step('GET /backups', 'GET', '/backups', undefined, is(200));
  await bob('GET /backups', 'GET', '/backups', undefined, is(403));
  await bob('POST /backups/run', 'POST', '/backups/run', undefined, is(403));
  await step('POST /backups/:id/verify unknown', 'POST', `/backups/${BACKUP_ID}/verify`, undefined, is(404));
  await step('POST /backups/:id/verify bad id', 'POST', '/backups/latest/verify', undefined, is(422));
  await bob('POST /backups/:id/verify', 'POST', `/backups/${BACKUP_ID}/verify`, undefined, is(403));
  await bob('GET /logs/recent', 'GET', '/logs/recent', undefined, is(403));
  await bob('GET /logs/stats', 'GET', '/logs/stats', undefined, is(403));
  await bob('GET /logs/stream', 'GET', '/logs/stream', undefined, is(403));
  await quiet('GET /logs/recent', 'GET', '/logs/recent?limit=5', undefined, is(200), fixtures.authToken);
  await quiet('GET /logs/stats', 'GET', '/logs/stats', undefined, is(200), fixtures.authToken);
  await step('GET /metrics wrong token', 'GET', '/metrics', undefined, any, null, { Authorization: 'Bearer nope' });
  await bob('GET /metrics', 'GET', '/metrics', undefined, any);

  // ── carol's own reads at the end (bob's view stays empty) ──
  await step('GET /auth/me (carol, final)', 'GET', '/auth/me', undefined, is(200), C);
  await step('GET /admin/users/:id/workspaces bob', 'GET', `/admin/users/${BOB}/workspaces`, undefined, is(200));
}
