/**
 * Vault scenario (plan item 2-g8): every operation of the `vault` tag
 * (src/api/routes/vault.ts) against the Vault service (src/security/vault.ts).
 *
 * Covers the route schemas (422), the anonymous refusal, the admin-only
 * system writes and the reserved name (403), the create rules (value
 * required, login fields refused, a Login namesake 409, an existing name
 * updated in place through `getByName`, which decrypts, counts the access
 * and re-encrypts a legacy key version; an expired namesake is not found, so
 * a second row is stored; an undecryptable namesake is Node's 500), the
 * system / user / workspace owners and scopes, the list per principal and
 * workspace, update / rotate / delete with their not-found answers, the
 * cross-user refusals and the reserved system row.
 *
 * Node keeps (and this records, so both backends answer alike): Login
 * writes, API connections and certificate inspection, the ten telephony
 * secret names (a Node in-process provider cache), `expiresAt` (JavaScript
 * date parsing), a workspace id or credential id Postgres would refuse, a
 * list that carries an API connection. A rotated system secret is read back
 * through Node (`GET /settings/litellm.apiKey`, masked only when Node
 * decrypts it), so a native write must stay readable by Node.
 *
 * Runs last, after audit-native, so its rows change no earlier recording.
 */
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import { fixtures } from '../node-reference/scripts/e2e/fixtures.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { seedSql } from './db.ts';
import { BOB_TOKEN, SPACE } from './notifications-scenario.ts';

type Body = Record<string, unknown>;

const RESERVED = '2c2c2c2c-2c2c-4c2c-8c2c-2c2c2c2c2c2c';
const MISSING = '2d2d2d2d-2d2d-4d2d-8d2d-2d2d2d2d2d2d';

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

export async function testVaultNative(runner: TestRunner, _client: APIClient): Promise<void> {
  const base = process.env.API_URL ?? '';
  const ids: Record<string, string> = {};
  const send = async (method: string, path: string, body: unknown, token: string | null, contentType = 'application/json') => {
    const res = await fetch(`${base}${path}`, {
      method,
      headers: {
        Connection: 'close',
        ...(token ? { Authorization: `Bearer ${token}` } : {}),
        ...(body === undefined ? {} : { 'Content-Type': contentType }),
      },
      ...(body === undefined ? {} : { body: typeof body === 'string' ? body : JSON.stringify(body) }),
    });
    const text = await res.text();
    let data: Body = {};
    try { data = JSON.parse(text) as Body; } catch { data = { text }; }
    return { status: res.status, data };
  };
  /** One request; `keep` stores the answer's `id` under that key. `path` may name a stored id as `{key}`. */
  const step = (name: string, method: string, path: string, body?: unknown, ok?: (status: number, data: Body) => boolean,
    opts: { token?: string | null; keep?: string; contentType?: string } = {}) =>
    runner.test(name, async () => {
      const resolved = path.replace(/\{(\w+)\}/g, (_m, k: string) => ids[k] ?? MISSING);
      const { status, data } = await send(method, resolved, body, opts.token === undefined ? fixtures.authToken : opts.token, opts.contentType);
      if (ok) check(ok(status, data), `${method} ${resolved}: ${status} ${JSON.stringify(data)}`);
      if (opts.keep && typeof data.id === 'string') ids[opts.keep] = data.id;
    });
  const is = (want: number) => (s: number) => s === want;
  const okRow = (name: string) => (s: number, d: Body) => s === 200 && d.name === name && !('encryptedValue' in d);
  const success = (s: number, d: Body) => s === 200 && d.success === true;
  const notFound = (s: number, d: Body) => s === 200 && d.error === 'Credential not found';
  const requiresLogin = (s: number, d: Body) => s === 400 && d.error === 'Credential not found or requires Login settings';
  const findId = (key: string, name: string, token: string | null = fixtures.authToken, query = '') =>
    runner.test(`find ${name}`, async () => {
      const { data } = await send('GET', `/vault${query}`, undefined, token);
      const row = (data.credentials as Array<{ id: string; name: string }> | undefined)?.find((c) => c.name === name);
      check(Boolean(row), `${name} not listed: ${JSON.stringify(data)}`);
      ids[key] = (row as { id: string }).id;
    });

  // ── a reserved system row (the install's own secret), never shown or written through the routes ──
  // The system rows' access counts carry every read of the earlier (concurrent) scenarios, a number that varies run
  // to run (normalize.ts racyPaths); an admin's list shows them, so they restart here.
  await runner.test('seed a reserved system row', async () => {
    seedSql(`UPDATE vault SET access_count = '0' WHERE user_id = 'system'`);
    seedSql(`INSERT INTO vault (id, user_id, scope, name, credential_type, encrypted_value, encryption_iv, encryption_auth_tag, key_version)
      VALUES ('${RESERVED}', 'system', 'system', 'federation.identity', 'other', 'AAAA', 'AAAAAAAAAAAAAAAA', 'AAAAAAAAAAAAAAAAAAAAAA==', 2)`);
  });

  // ── anonymous: the API guard ──
  await step('anonymous list', 'GET', '/vault', undefined, is(401), { token: null });
  await step('anonymous create', 'POST', '/vault', { name: 'x', value: 'y', credentialType: 'api_key' }, is(401), { token: null });
  await step('anonymous update', 'PATCH', `/vault/${MISSING}`, { description: 'x' }, is(401), { token: null });
  await step('anonymous rotate', 'POST', `/vault/${MISSING}/rotate`, { value: 'x' }, is(401), { token: null });
  await step('anonymous delete', 'DELETE', `/vault/${MISSING}`, undefined, is(401), { token: null });

  // ── create: the route schema ──
  await step('create: no name', 'POST', '/vault', { value: 'v', credentialType: 'api_key' }, is(422));
  await step('create: empty name', 'POST', '/vault', { name: '', value: 'v', credentialType: 'api_key' }, is(422));
  await step('create: no type', 'POST', '/vault', { name: 'conf_v', value: 'v' }, is(422));
  await step('create: unknown type', 'POST', '/vault', { name: 'conf_v', value: 'v', credentialType: 'token' }, is(422));
  await step('create: empty value', 'POST', '/vault', { name: 'conf_v', value: '', credentialType: 'api_key' }, is(422));
  await step('create: tags not an array', 'POST', '/vault', { name: 'conf_v', value: 'v', credentialType: 'api_key', tags: 'a' }, is(422));
  await step('create: a tag not a string', 'POST', '/vault', { name: 'conf_v', value: 'v', credentialType: 'api_key', tags: ['a', 1] }, is(422));
  await step('create: systemLevel not a boolean', 'POST', '/vault', { name: 'conf_v', value: 'v', credentialType: 'api_key', systemLevel: 'yes' }, is(422));
  await step('create: unknown scope', 'POST', '/vault', { name: 'conf_v', value: 'v', credentialType: 'api_key', scope: 'space' }, is(422));
  await step('create: allowInsecureHttp not a boolean', 'POST', '/vault', { name: 'conf_v', value: 'v', credentialType: 'api_key', allowInsecureHttp: 1 }, is(422));
  await step('create: body an array', 'POST', '/vault', [], is(422));
  await step('create: body not JSON', 'POST', '/vault', 'name=conf_v', undefined, { contentType: 'text/plain' });

  // ── create: the handler's refusals ──
  await step('bob: systemLevel refused', 'POST', '/vault', { name: 'conf_bob_sys', value: 'v', credentialType: 'api_key', systemLevel: true }, is(403), { token: BOB_TOKEN });
  await step('bob: system scope refused', 'POST', '/vault', { name: 'conf_bob_sys', value: 'v', credentialType: 'api_key', scope: 'system' }, is(403), { token: BOB_TOKEN });
  await step('reserved name refused', 'POST', '/vault', { name: 'federation.identity', value: 'v', credentialType: 'other' }, is(403));
  await step('bob: reserved name refused', 'POST', '/vault', { name: 'federation.identity', value: 'v', credentialType: 'other' }, is(403), { token: BOB_TOKEN });
  await step('no value', 'POST', '/vault', { name: 'conf_v', credentialType: 'api_key' }, (s, d) => s === 400 && d.error === 'A secret value is required');
  await step('login fields on a secret', 'POST', '/vault', { name: 'conf_v', value: 'v', credentialType: 'api_key', username: 'u' }, is(400));
  await step('domain on a secret', 'POST', '/vault', { name: 'conf_v', value: 'v', credentialType: 'password', domain: 'https://example.com' }, is(400));

  // ── create: owners and scopes ──
  await step('create a user secret', 'POST', '/vault', {
    name: 'conf_vault_a', value: '  secret-a\n', credentialType: 'api_key', description: 'first', tags: ['t1', 't2'],
    allowedTools: ['shell'], allowedAgents: ['agent-1'], extra: 'ignored',
  }, okRow('conf_vault_a'), { keep: 'a' });
  await step('create the same name updates it', 'POST', '/vault', { name: 'conf_vault_a', value: 'secret-a2', credentialType: 'password', description: 'second' }, okRow('conf_vault_a'));
  await step('create a second user secret', 'POST', '/vault', { name: 'conf_vault_b', value: 'secret-b', credentialType: 'ssh_key' }, okRow('conf_vault_b'), { keep: 'b' });
  await step('create a system secret', 'POST', '/vault', { name: 'conf_vault_sys', value: 'secret-sys', credentialType: 'certificate', systemLevel: true, tags: [] }, okRow('conf_vault_sys'), { keep: 'sys' });
  await step('create a system secret again', 'POST', '/vault', { name: 'conf_vault_sys', value: 'secret-sys2', credentialType: 'certificate', systemLevel: true, tags: ['x'] }, okRow('conf_vault_sys'));
  await step('create system scope without systemLevel', 'POST', '/vault', { name: 'conf_vault_adminsys', value: 'v', credentialType: 'other', scope: 'system' }, okRow('conf_vault_adminsys'), { keep: 'adminsys' });
  await step('create a workspace secret', 'POST', '/vault', { name: 'conf_vault_ws', value: 'v', credentialType: 'api_key', scope: 'workspace', workspaceId: SPACE }, okRow('conf_vault_ws'), { keep: 'ws' });
  await step('create a workspace secret without a workspace', 'POST', '/vault', { name: 'conf_vault_ws0', value: 'v', credentialType: 'api_key', scope: 'workspace' }, okRow('conf_vault_ws0'));
  await step('create: workspaceId ignored for a user secret', 'POST', '/vault', { name: 'conf_vault_c', value: 'v', credentialType: 'oauth_token', workspaceId: 'not-a-uuid' }, okRow('conf_vault_c'), { keep: 'c' });
  await step('create: a workspace id Postgres refuses', 'POST', '/vault', { name: 'conf_vault_bad_ws', value: 'v', credentialType: 'api_key', scope: 'workspace', workspaceId: 'not-a-uuid' });
  await step('create with an expiry', 'POST', '/vault', { name: 'conf_vault_exp', value: 'v', credentialType: 'api_key', expiresAt: '2099-01-01T00:00:00Z' });
  await step('create with an empty expiry', 'POST', '/vault', { name: 'conf_vault_noexp', value: 'v', credentialType: 'api_key', expiresAt: '' }, okRow('conf_vault_noexp'));
  await step('bob: create', 'POST', '/vault', { name: 'conf_vault_a', value: 'bob-a', credentialType: 'api_key' }, okRow('conf_vault_a'), { token: BOB_TOKEN, keep: 'bobA' });

  // ── Logins are Node's; a secret of a Login's name is refused ──
  await step('create a login', 'POST', '/vault', { name: 'conf_vault_login', credentialType: 'login', username: 'u', password: 'p', domain: 'https://example.com' }, okRow('conf_vault_login'), { keep: 'login' });
  await step('a secret of a login name', 'POST', '/vault', { name: 'conf_vault_login', value: 'v', credentialType: 'api_key' }, is(409));
  await step('login: edit', 'PUT', '/vault/{login}/login', { domain: 'https://example.com', username: 'u2' }, (s, d) => s === 200 && d.name === 'conf_vault_login');
  await step('login: unknown', 'PUT', `/vault/${MISSING}/login`, { domain: 'https://example.com' }, is(404));
  await step('login: bad id', 'PUT', '/vault/nope/login', { domain: 'https://example.com' }, is(422));

  // ── API connections and certificate inspection (Node's; no network reached) ──
  await step('api-connection: invalid', 'PUT', '/vault/{b}/api-connection', { origin: 'nope' }, is(400));
  await step('api-connection: clear', 'PUT', '/vault/{b}/api-connection', null);
  await step('api-connection: unknown', 'PUT', `/vault/${MISSING}/api-connection`, null);
  await step('api-certificate: not https', 'POST', '/vault/{b}/api-certificate', { origin: 'http://example.com' }, is(400));
  await step('api-certificate: unknown', 'POST', `/vault/${MISSING}/api-certificate`, { origin: 'https://example.com' }, is(404));
  await step('api-certificate: no origin', 'POST', '/vault/{b}/api-certificate', {}, is(422));

  // ── list ──
  await step('list', 'GET', '/vault', undefined, (s, d) => s === 200 && Array.isArray(d.credentials));
  await step('list in a workspace', 'GET', `/vault?workspaceId=${SPACE}`, undefined, is(200));
  await step('list: empty workspace', 'GET', '/vault?workspaceId=', undefined, is(200));
  await step('list: a workspace id Postgres refuses', 'GET', '/vault?workspaceId=nope');
  await step('list: repeated key', 'GET', `/vault?workspaceId=${SPACE}&workspaceId=${SPACE}`);
  await step('list: unknown key', 'GET', '/vault?foo=1', undefined, is(200));
  await step('bob: list', 'GET', '/vault', undefined, (s, d) => s === 200 && (d.credentials as unknown[]).length === 1, { token: BOB_TOKEN });

  // ── create of an existing name: legacy key, expired, undecryptable ──
  await runner.test('age conf_vault_b to key version 1', async () => {
    seedSql(`UPDATE vault SET key_version = 1 WHERE name = 'conf_vault_b' AND is_active`);
  });
  await step('create re-encrypts a legacy namesake', 'POST', '/vault', { name: 'conf_vault_b', value: 'secret-b2', credentialType: 'ssh_key' }, okRow('conf_vault_b'));
  await runner.test('expire conf_vault_c', async () => {
    seedSql(`UPDATE vault SET expires_at = '2000-01-01T00:00:00Z' WHERE name = 'conf_vault_c'`);
  });
  await step('create beside an expired namesake', 'POST', '/vault', { name: 'conf_vault_c', value: 'secret-c2', credentialType: 'oauth_token' }, okRow('conf_vault_c'));
  await runner.test('break conf_vault_ws0', async () => {
    seedSql(`UPDATE vault SET encrypted_value = 'AAAA' WHERE name = 'conf_vault_ws0'`);
    seedSql(`INSERT INTO vault (user_id, scope, name, credential_type, encrypted_value, encryption_iv, encryption_auth_tag, key_version)
      SELECT user_id, 'user', 'conf_vault_broken', 'api_key', 'AAAA', encryption_iv, encryption_auth_tag, 2 FROM vault WHERE name = 'conf_vault_ws0'`);
  });
  await step('create over an undecryptable namesake', 'POST', '/vault', { name: 'conf_vault_broken', value: 'v', credentialType: 'api_key' }, is(500));

  // ── update ──
  await step('update: tags not an array', 'PATCH', '/vault/{a}', { tags: 'x' }, is(422));
  await step('update: value not a string', 'PATCH', '/vault/{a}', { value: 1 }, is(422));
  await step('update', 'PATCH', '/vault/{a}', { description: 'third', tags: [], allowedTools: ['git'], allowedAgents: [] }, okRow('conf_vault_a'));
  await step('update the value', 'PATCH', '/vault/{a}', { value: ' secret-a3 ' }, okRow('conf_vault_a'));
  await step('update: empty value and description', 'PATCH', '/vault/{a}', { value: '', description: '' }, okRow('conf_vault_a'));
  await step('update: empty body', 'PATCH', '/vault/{b}', {}, okRow('conf_vault_b'));
  await step('update with an expiry', 'PATCH', '/vault/{b}', { expiresAt: '2099-01-01T00:00:00Z' });
  await step('update: empty expiry', 'PATCH', '/vault/{b}', { expiresAt: '' }, okRow('conf_vault_b'));
  await step('update: unknown', 'PATCH', `/vault/${MISSING}`, { description: 'x' }, requiresLogin);
  await step('update: a system row', 'PATCH', '/vault/{sys}', { description: 'x' }, requiresLogin);
  await step('update: a workspace row', 'PATCH', '/vault/{ws}', { description: 'x' }, requiresLogin);
  await step('update: a login value', 'PATCH', '/vault/{login}', { value: 'x' }, requiresLogin);
  await step('update: a login description', 'PATCH', '/vault/{login}', { description: 'login note' }, okRow('conf_vault_login'));
  await step('update: reserved', 'PATCH', `/vault/${RESERVED}`, { description: 'x' }, is(403));
  await step('update: bad id', 'PATCH', '/vault/nope', { description: 'x' });
  await step('bob: update admin row', 'PATCH', '/vault/{a}', { description: 'x' }, requiresLogin, { token: BOB_TOKEN });
  await step('bob: update own row', 'PATCH', '/vault/{bobA}', { description: 'bob' }, okRow('conf_vault_a'), { token: BOB_TOKEN });

  // ── rotate ──
  await step('rotate: no value', 'POST', '/vault/{a}/rotate', {}, is(422));
  await step('rotate: empty value', 'POST', '/vault/{a}/rotate', { value: '' }, is(422));
  await step('rotate', 'POST', '/vault/{a}/rotate', { value: ' rotated-a ' }, success);
  await step('rotate: a system row', 'POST', '/vault/{sys}/rotate', { value: 'rotated-sys' }, success);
  await step('rotate: a workspace row', 'POST', '/vault/{ws}/rotate', { value: 'x' }, requiresLogin);
  await step('rotate: a login', 'POST', '/vault/{login}/rotate', { value: 'x' }, requiresLogin);
  await step('rotate: unknown', 'POST', `/vault/${MISSING}/rotate`, { value: 'x' }, requiresLogin);
  await step('rotate: reserved', 'POST', `/vault/${RESERVED}/rotate`, { value: 'x' }, is(403));
  await step('rotate: bad id', 'POST', '/vault/nope/rotate', { value: 'x' });
  await step('bob: rotate admin row', 'POST', '/vault/{a}/rotate', { value: 'x' }, requiresLogin, { token: BOB_TOKEN });
  await step('bob: rotate a system row', 'POST', '/vault/{sys}/rotate', { value: 'x' }, requiresLogin, { token: BOB_TOKEN });
  // A rotated system secret is read by Node: masked only when Node decrypts it.
  await findId('litellm', 'litellm_api_key');
  await step('rotate the litellm key', 'POST', '/vault/{litellm}/rotate', { value: 'rotated-litellm' }, success);
  await step('Node reads the rotated key', 'GET', '/settings/litellm.apiKey', undefined, (s, d) => s === 200 && d.value === '••••••••');
  await step('create over the litellm key', 'POST', '/vault', { name: 'litellm_api_key', value: 'recreated-litellm', credentialType: 'api_key', systemLevel: true }, okRow('litellm_api_key'));
  await step('Node reads the recreated key', 'GET', '/settings/litellm.apiKey', undefined, (s, d) => s === 200 && d.value === '••••••••');

  // ── telephony secrets: Node resets its provider cache ──
  await step('create a telephony secret', 'POST', '/vault', { name: 'twilio_auth_token', value: 'tw', credentialType: 'api_key', systemLevel: true }, okRow('twilio_auth_token'), { keep: 'tel' });
  await step('update a telephony secret', 'PATCH', '/vault/{tel}', { description: 'x' }, requiresLogin);
  await step('rotate a telephony secret', 'POST', '/vault/{tel}/rotate', { value: 'tw2' }, success);
  await step('delete a telephony secret', 'DELETE', '/vault/{tel}', undefined, success);

  // ── a list that carries an API connection ──
  await runner.test('give bob an API connection', async () => {
    seedSql(`UPDATE vault SET metadata = '{"apiConnection":{"id":"conf-api","origin":"https://api.example.com","pathPrefix":"/","auth":{"type":"bearer"},"methods":["GET"],"allowInsecureHttp":false}}'
      WHERE id = '${ids.bobA ?? MISSING}'`);
  });
  await step('bob: list with an API connection', 'GET', '/vault', undefined, is(200), { token: BOB_TOKEN });

  // ── delete ──
  await step('delete', 'DELETE', '/vault/{a}', undefined, success);
  await step('delete again', 'DELETE', '/vault/{a}', undefined, success);
  await step('delete: a system row', 'DELETE', '/vault/{adminsys}', undefined, notFound);
  await step('delete: a system-owned row', 'DELETE', '/vault/{sys}', undefined, success);
  await step('delete: a workspace row', 'DELETE', '/vault/{ws}', undefined, notFound);
  await step('delete: unknown', 'DELETE', `/vault/${MISSING}`, undefined, notFound);
  await step('delete: reserved', 'DELETE', `/vault/${RESERVED}`, undefined, is(403));
  await step('delete: bad id', 'DELETE', '/vault/nope');
  await step('bob: delete admin row', 'DELETE', '/vault/{b}', undefined, notFound, { token: BOB_TOKEN });
  await step('bob: delete a system row', 'DELETE', '/vault/{litellm}', undefined, notFound, { token: BOB_TOKEN });
  await step('bob: delete own row', 'DELETE', '/vault/{bobA}', undefined, success, { token: BOB_TOKEN });
  await step('list after the deletes', 'GET', '/vault', undefined, is(200));

  // ── a decoded NUL (`%00`, `\u0000`) is rejected by PostgreSQL; Node answers these (items 38, a0ea1082) ──
  await step('list: NUL workspace id', 'GET', '/vault?workspaceId=%00');
  await step('create: NUL name', 'POST', '/vault', { name: 'conf_vault_nul\u0000', value: 'v', credentialType: 'api_key' });
  await step('create: NUL description', 'POST', '/vault', { name: 'conf_vault_nul_desc', value: 'v', credentialType: 'api_key', description: 'a\u0000b' });
  await step('update: NUL id', 'PATCH', '/vault/%00', { description: 'x' });
  await step('delete: NUL id', 'DELETE', '/vault/a%00b');
  await step('list after the NUL steps', 'GET', '/vault', undefined, is(200));
}
