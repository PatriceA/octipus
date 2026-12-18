/**
 * Plugin groups plugin-host, plugin-packages and plugins: the contract of item
 * P3r (2318598d), step 1. Every operation of the three tags is called against
 * Node: anonymously, as the seeded non-admin `conformance_bob` and as the
 * admin, and the bundled Reader package is installed, inspected, toggled and
 * removed through the admin routes.
 *
 * Nothing reaches outside or outlives its request:
 * - the marketplace listing fetches the live marketplace index, so it is
 *   recorded on its refusals only (anonymous, non-admin); the registry
 *   listing (none configured) and the image fetch (refused on its URL) are
 *   recorded as the admin gets them;
 * - the bundled package is installed disabled and never enabled, so no
 *   package server starts and no tool runs;
 * - the host API (`/api/plugin-host/*`) is recorded on its refusals: a host
 *   token exists only while a package's tool runs. Refusals without a token
 *   are rate limited per address (20, refilled at 2/s) and audited as one row
 *   per minute, so each op is called once, in two batches with a refill pause
 *   between them, all within one minute.
 *
 * Runs after artifact-engines on the voice-recording stack; last, so no
 * earlier recording changes.
 */

import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import { fixtures } from '../node-reference/scripts/e2e/fixtures.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { scenarioPsql } from './db.ts';
import { BOB_TOKEN } from './notifications-scenario.ts';

type Body = Record<string, unknown>;
type Ok = (status: number, data: Body) => boolean;

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

const UNKNOWN = '7e7e7e7e-7e7e-4e7e-8e7e-7e7e7e7e7e7e';
const NOPE = 'conf-no-such-plugin';
const PKG = 'reader';
/** The marketplace index URL (src/plugins/packages/marketplace-keys.ts): the registry `marketplace` resets pins under it. */
const MARKETPLACE_URL = 'https://plugins.octipus.cc/index.json';
const PINNED = 'conf-pinned';

const HASH = `sha256:${'0'.repeat(64)}`;

/**
 * Every plugin-packages, plugin-ui and plugins operation (paths under /api), on
 * a package that does not exist, with a body its schema accepts, and the
 * status each caller gets: [anonymous, non-admin bob, admin].
 */
const ADMIN_OPS: Array<[string, string, unknown, [number, number, number]]> = [
  ['GET', '/plugin-packages', undefined, [401, 403, 200]],
  ['POST', '/plugin-packages', {}, [401, 403, 400]],
  ['GET', '/plugin-packages/bundled', undefined, [401, 403, 200]],
  ['POST', '/plugin-packages/install', { previewId: UNKNOWN, contentHash: HASH, accepted: [] }, [401, 403, 404]],
  ['GET', '/plugin-packages/marketplace', undefined, [401, 403, 0]],
  ['GET', '/plugin-packages/marketplace/asset?url=https%3A%2F%2F127.0.0.1%2Fx.png', undefined, [401, 403, 404]],
  ['GET', '/plugin-packages/my-usage', undefined, [401, 200, 200]],
  ['DELETE', '/plugin-packages/pins', { registry: 'conf-none', name: NOPE, version: '1.0.0', reason: 'conformance check' }, [401, 403, 404]],
  ['POST', '/plugin-packages/preview', {}, [401, 403, 400]],
  ['GET', '/plugin-packages/registry', undefined, [401, 403, 200]],
  ['GET', '/plugin-packages/revocations', undefined, [401, 403, 200]],
  ['DELETE', `/plugin-packages/revocations/${UNKNOWN}`, { reason: 'conformance check' }, [401, 403, 404]],
  ['GET', '/plugin-packages/sandbox', undefined, [401, 403, 200]],
  ['GET', '/plugin-packages/setup/repositories?environmentId=conf-none&root=%2F', undefined, [401, 403, 409]],
  ['GET', '/plugin-packages/setup/resources', undefined, [401, 403, 200]],
  ['POST', `/plugin-packages/setup/${NOPE}/check`, { contentHash: HASH }, [401, 403, 409]],
  ['GET', `/plugin-packages/setup/${NOPE}/draft`, undefined, [401, 403, 200]],
  ['PUT', `/plugin-packages/setup/${NOPE}/draft`, { contentHash: HASH, settings: {}, revision: 0, stage: 'configure' }, [401, 403, 409]],
  ['POST', `/plugin-packages/setup/${NOPE}/preflight`, { contentHash: HASH, settings: {} }, [401, 403, 409]],
  ['GET', '/plugin-packages/updates', undefined, [401, 403, 200]],
  ['DELETE', `/plugin-packages/${NOPE}`, undefined, [401, 403, 404]],
  ['PATCH', `/plugin-packages/${NOPE}`, { enabled: false }, [401, 403, 404]],
  ['GET', `/plugin-packages/${NOPE}/companions/collector/bundle`, undefined, [401, 403, 404]],
  ['GET', `/plugin-packages/${NOPE}/consent`, undefined, [401, 403, 404]],
  ['POST', `/plugin-packages/${NOPE}/consent`, { contentHash: HASH, accepted: [] }, [401, 403, 404]],
  ['GET', `/plugin-packages/${NOPE}/protection`, undefined, [401, 403, 404]],
  ['PUT', `/plugin-packages/${NOPE}/protection`, { contentHash: HASH, level: 1, connections: [] }, [401, 403, 409]],
  ['GET', `/plugin-packages/${NOPE}/runs`, undefined, [401, 403, 200]],
  ['DELETE', `/plugin-packages/${NOPE}/runs/${UNKNOWN}`, undefined, [401, 404, 404]],
  ['PUT', `/plugin-packages/${NOPE}/secrets/apiKey`, { value: 'x' }, [401, 403, 404]],
  ['DELETE', `/plugin-packages/${NOPE}/store/me`, undefined, [401, 200, 200]],
  ['GET', `/plugin-packages/${NOPE}/usage`, undefined, [401, 403, 200]],
  ['GET', `/plugin-packages/${NOPE}/usage/me`, undefined, [401, 200, 200]],
  ['GET', '/plugin-ui', undefined, [401, 200, 200]],
  // plugin-ui pages answer 404 before any sign-in check.
  ['GET', `/plugin-ui/${NOPE}/index.html`, undefined, [404, 404, 404]],
  ['GET', '/plugins', undefined, [401, 403, 200]],
  ['GET', `/plugins/${NOPE}`, undefined, [401, 403, 200]],
  ['POST', `/plugins/${NOPE}/call/tool`, {}, [401, 404, 404]],
  ['GET', `/plugins/${NOPE}/dashboards/main`, undefined, [401, 404, 404]],
  ['POST', `/plugins/${NOPE}/dashboards/main/widgets/w`, {}, [401, 404, 404]],
  ['GET', `/plugins/${NOPE}/protected`, undefined, [401, 404, 404]],
  ['POST', `/plugins/${NOPE}/protected/call/tool`, {}, [401, 404, 404]],
  ['POST', `/plugins/${NOPE}/reload`, undefined, [401, 403, 404]],
  ['GET', `/plugins/${NOPE}/store`, undefined, [401, 404, 404]],
  ['DELETE', `/plugins/${NOPE}/store/a/b`, undefined, [401, 404, 404]],
  ['GET', `/plugins/${NOPE}/store/a/b`, undefined, [401, 404, 404]],
  ['PUT', `/plugins/${NOPE}/store/a/b`, { value: 1 }, [401, 404, 404]],
];

/** Every host API operation (paths under /api/plugin-host). */
const HOST_OPS: Array<[string, string, unknown?]> = [
  ['POST', '/agent/runs', { prompt: 'x' }],
  ['DELETE', `/agent/runs/${UNKNOWN}`],
  ['GET', `/agent/runs/${UNKNOWN}`],
  ['GET', '/calendar/events'],
  ['POST', '/calendar/events', { title: 'x' }],
  ['PUT', `/calendar/events/${UNKNOWN}`, { title: 'x' }],
  ['GET', '/collector/environments'],
  ['GET', '/collector/repositories'],
  ['POST', '/collector/runs', {}],
  ['DELETE', `/collector/runs/${UNKNOWN}`],
  ['GET', `/collector/runs/${UNKNOWN}`],
  ['GET', '/connections'],
  ['POST', '/connections/get', { name: 'x' }],
  ['POST', '/documents', { title: 'x' }],
  ['GET', `/documents/${UNKNOWN}`],
  ['PUT', `/documents/${UNKNOWN}`, { content: 'x' }],
  ['GET', '/mail/accounts'],
  ['POST', '/mail/drafts', {}],
  ['PUT', `/mail/drafts/${UNKNOWN}`, {}],
  ['POST', `/mail/drafts/${UNKNOWN}/send`],
  ['GET', '/mail/messages'],
  ['GET', `/mail/messages/${UNKNOWN}`],
  ['POST', '/mail/send', {}],
  ['POST', '/model/complete', { prompt: 'x' }],
  ['GET', '/notes'],
  ['POST', '/notes', { title: 'x' }],
  ['POST', '/notify', { title: 'x' }],
  ['GET', '/store'],
  ['DELETE', '/store/a/b'],
  ['GET', '/store/a/b'],
  ['PUT', '/store/a/b', { value: 1 }],
  ['GET', '/tasks'],
  ['POST', '/tasks', { title: 'x' }],
  ['POST', '/web/read', { url: 'https://127.0.0.1/' }],
  ['GET', '/whoami'],
];

export async function testPluginsRecording(runner: TestRunner, _client: APIClient): Promise<void> {
  const base = process.env.API_URL ?? '';
  const send = async (method: string, path: string, body?: unknown, token: string | null = fixtures.authToken, headers: Record<string, string> = {}) => {
    const res = await fetch(`${base}${path}`, {
      method,
      redirect: 'manual',
      headers: {
        Connection: 'close',
        ...(body !== undefined ? { 'Content-Type': 'application/json' } : {}),
        ...(token ? { Authorization: `Bearer ${token}` } : {}),
        ...headers,
      },
      body: body === undefined ? undefined : JSON.stringify(body),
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
  const take = async (name: string, method: string, path: string, body: unknown, ok: Ok) => {
    let out: Body = {};
    await runner.test(name, async () => {
      const { status, data } = await send(method, path, body);
      check(ok(status, data), `${method} ${path}: ${status} ${JSON.stringify(data)}`);
      out = data;
    });
    return out;
  };
  const is = (code: number): Ok => (s) => s === code;
  const pause = (ms: number) => runner.test(`wait ${ms} ms for the refusal limit to refill`, () => new Promise((r) => setTimeout(r, ms)));

  // ── admin and user routes: anonymous, non-admin, admin on an unknown package ──
  for (const [method, path, body, [anon]] of ADMIN_OPS) await step(`anonymous: ${method} ${path}`, method, path, body, is(anon), null);
  for (const [method, path, body, [, bob]] of ADMIN_OPS) await step(`bob: ${method} ${path}`, method, path, body, is(bob), BOB_TOKEN);
  for (const [method, path, body, [, , admin]] of ADMIN_OPS) {
    if (path === '/plugin-packages/marketplace') continue;
    await step(`admin: ${method} ${path}`, method, path, body, is(admin));
  }

  // ── listing pin reset: refused without a reason, unknown registry, success on a seeded pin, then gone ──
  const pin = { registry: 'marketplace', name: PINNED, version: '1.0.0', reason: 'conformance check' };
  await step('DELETE /plugin-packages/pins without a reason', 'DELETE', '/plugin-packages/pins', { registry: 'marketplace', name: PINNED, version: '1.0.0' }, is(422));
  await step('DELETE /plugin-packages/pins of an unknown registry', 'DELETE', '/plugin-packages/pins', { ...pin, registry: 'conf-none' }, is(404));
  await step('DELETE /plugin-packages/pins without a pin', 'DELETE', '/plugin-packages/pins', pin, is(404));
  await runner.test('seed a marketplace listing pin', async () => {
    scenarioPsql(['-c', `INSERT INTO plugin_listing_pins (registry_url, name, version, content_hash) VALUES ('${MARKETPLACE_URL}', '${PINNED}', '1.0.0', '${HASH}')`]);
  });
  await step('bob: DELETE /plugin-packages/pins of the seeded pin', 'DELETE', '/plugin-packages/pins', pin, is(403), BOB_TOKEN);
  await step('DELETE /plugin-packages/pins resets the seeded pin', 'DELETE', '/plugin-packages/pins', pin,
    (s, d) => s === 200 && d.reset === true && d.contentHash === HASH);
  await step('DELETE /plugin-packages/pins of the reset pin', 'DELETE', '/plugin-packages/pins', pin, is(404));
  await runner.test('the reset pin is gone', async () => {
    const left = scenarioPsql(['-At', '-c', `SELECT count(*) FROM plugin_listing_pins WHERE name = '${PINNED}'`]).trim();
    check(left === '0', `pins left: ${left}`);
  });

  // ── the bundled Reader package: install (disabled), inspect, its admin routes, uninstall ──
  const bundled = await take('GET /plugin-packages/bundled lists reader', 'GET', '/plugin-packages/bundled', undefined, is(200));
  check(JSON.stringify(bundled).includes(`"${PKG}"`), `bundled: ${JSON.stringify(bundled)}`);
  await step('POST /plugin-packages/preview bundled reader', 'POST', '/plugin-packages/preview', { bundled: PKG }, is(200));
  await step('POST /plugin-packages installs bundled reader', 'POST', '/plugin-packages', { bundled: PKG }, is(200));
  await step('POST /plugin-packages bundled reader again is refused', 'POST', '/plugin-packages', { bundled: PKG }, is(409));
  await step('GET /plugin-packages lists reader', 'GET', '/plugin-packages', undefined, is(200));
  await step('GET /plugin-packages/bundled shows it installed', 'GET', '/plugin-packages/bundled', undefined, is(200));
  await step('GET /plugin-packages/updates', 'GET', '/plugin-packages/updates', undefined, is(200));
  await step(`GET /plugin-packages/${PKG}/consent`, 'GET', `/plugin-packages/${PKG}/consent`, undefined, is(200));
  await step(`POST /plugin-packages/${PKG}/consent without items`, 'POST', `/plugin-packages/${PKG}/consent`, {}, is(422));
  await step(`POST /plugin-packages/${PKG}/consent to other content`, 'POST', `/plugin-packages/${PKG}/consent`, { contentHash: HASH, accepted: [] }, is(409));
  await step(`GET /plugin-packages/${PKG}/protection`, 'GET', `/plugin-packages/${PKG}/protection`, undefined, is(200));
  await step(`PUT /plugin-packages/${PKG}/protection invalid`, 'PUT', `/plugin-packages/${PKG}/protection`, { maxProtection: 'nope' }, is(422));
  await step(`PUT /plugin-packages/${PKG}/protection of other content`, 'PUT', `/plugin-packages/${PKG}/protection`, { contentHash: HASH, level: 1, connections: [] }, is(409));
  await step(`GET /plugin-packages/${PKG}/runs`, 'GET', `/plugin-packages/${PKG}/runs`, undefined, is(200));
  await step(`DELETE /plugin-packages/${PKG}/runs/unknown`, 'DELETE', `/plugin-packages/${PKG}/runs/${UNKNOWN}`, undefined, is(404));
  await step(`PUT /plugin-packages/${PKG}/secrets/undeclared`, 'PUT', `/plugin-packages/${PKG}/secrets/apiKey`, { value: 'x' }, is(400));
  await step(`GET /plugin-packages/${PKG}/usage`, 'GET', `/plugin-packages/${PKG}/usage`, undefined, is(200));
  await step(`GET /plugin-packages/${PKG}/usage/me`, 'GET', `/plugin-packages/${PKG}/usage/me`, undefined, is(200));
  await step(`DELETE /plugin-packages/${PKG}/store/me`, 'DELETE', `/plugin-packages/${PKG}/store/me`, undefined, is(200));
  await step(`GET /plugin-packages/setup/${PKG}/draft`, 'GET', `/plugin-packages/setup/${PKG}/draft`, undefined, is(200));
  await step(`PATCH /plugin-packages/${PKG} settings only`, 'PATCH', `/plugin-packages/${PKG}`, { settings: {} }, is(200));
  await step('GET /plugin-packages/my-usage', 'GET', '/plugin-packages/my-usage', undefined, is(200));
  await step('bob: GET /plugin-packages/my-usage', 'GET', '/plugin-packages/my-usage', undefined, is(200), BOB_TOKEN);
  await step('GET /plugin-ui', 'GET', '/plugin-ui', undefined, is(200));
  await step(`GET /plugin-ui/${PKG}/index.html of a disabled package`, 'GET', `/plugin-ui/${PKG}/index.html`, undefined, is(404));
  await step(`GET /plugins/${PKG}/store of a disabled package`, 'GET', `/plugins/${PKG}/store`, undefined, is(404));
  await step(`POST /plugins/${PKG}/call/read_url of a disabled package`, 'POST', `/plugins/${PKG}/call/read_url`, { url: 'https://127.0.0.1/' }, is(404));
  await step(`DELETE /plugin-packages/${PKG}`, 'DELETE', `/plugin-packages/${PKG}`, undefined, is(200));
  await step('GET /plugin-packages after uninstall', 'GET', '/plugin-packages', undefined, is(200));

  // ── host API: every op refused without a host token, in two batches inside one minute ──
  await pause(11_000);
  const half = Math.ceil(HOST_OPS.length / 2);
  for (const [i, [method, path, body]] of HOST_OPS.entries()) {
    if (i === half) await pause(11_000);
    // The body and query schemas are checked first (422), then the egress stamp (401).
    await step(`host api, session token: ${method} ${path}`, method, `/plugin-host${path}`, body, (s) => s === 401 || s === 422);
  }
}
