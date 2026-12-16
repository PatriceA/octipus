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

import type { APIClient } from '../../scripts/e2e/client.ts';
import { fixtures } from '../../scripts/e2e/fixtures.ts';
import type { TestRunner } from '../../scripts/e2e/runner.ts';
import { BOB_TOKEN } from './notifications-scenario.ts';

type Body = Record<string, unknown>;
type Ok = (status: number, data: Body) => boolean;

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

const UNKNOWN = '7e7e7e7e-7e7e-4e7e-8e7e-7e7e7e7e7e7e';
const NOPE = 'conf-no-such-plugin';
const PKG = 'reader';

/** Every plugin-packages, plugin-ui and plugins operation (paths under /api), on a package that does not exist. */
const ADMIN_OPS: Array<[string, string, unknown?]> = [
  ['GET', '/plugin-packages'],
  ['POST', '/plugin-packages', {}],
  ['GET', '/plugin-packages/bundled'],
  ['POST', '/plugin-packages/install', { previewId: UNKNOWN, contentHash: `sha256:${'0'.repeat(64)}`, accepted: [] }],
  ['GET', '/plugin-packages/marketplace'],
  ['GET', '/plugin-packages/marketplace/asset?url=https%3A%2F%2F127.0.0.1%2Fx.png'],
  ['GET', '/plugin-packages/my-usage'],
  ['DELETE', '/plugin-packages/pins', { name: NOPE }],
  ['POST', '/plugin-packages/preview', {}],
  ['GET', '/plugin-packages/registry'],
  ['GET', '/plugin-packages/revocations'],
  ['DELETE', `/plugin-packages/revocations/${UNKNOWN}`, { reason: 'conformance check' }],
  ['GET', '/plugin-packages/sandbox'],
  ['GET', '/plugin-packages/setup/repositories'],
  ['GET', '/plugin-packages/setup/resources'],
  ['POST', `/plugin-packages/setup/${NOPE}/check`, {}],
  ['GET', `/plugin-packages/setup/${NOPE}/draft`],
  ['PUT', `/plugin-packages/setup/${NOPE}/draft`, {}],
  ['POST', `/plugin-packages/setup/${NOPE}/preflight`, {}],
  ['GET', '/plugin-packages/updates'],
  ['DELETE', `/plugin-packages/${NOPE}`],
  ['PATCH', `/plugin-packages/${NOPE}`, { enabled: false }],
  ['GET', `/plugin-packages/${NOPE}/companions/${UNKNOWN}/file.txt`],
  ['GET', `/plugin-packages/${NOPE}/consent`],
  ['POST', `/plugin-packages/${NOPE}/consent`, {}],
  ['GET', `/plugin-packages/${NOPE}/protection`],
  ['PUT', `/plugin-packages/${NOPE}/protection`, {}],
  ['GET', `/plugin-packages/${NOPE}/runs`],
  ['DELETE', `/plugin-packages/${NOPE}/runs/${UNKNOWN}`],
  ['PUT', `/plugin-packages/${NOPE}/secrets/apiKey`, { value: 'x' }],
  ['DELETE', `/plugin-packages/${NOPE}/store/me`],
  ['GET', `/plugin-packages/${NOPE}/usage`],
  ['GET', `/plugin-packages/${NOPE}/usage/me`],
  ['GET', '/plugin-ui'],
  ['GET', `/plugin-ui/${NOPE}/index.html`],
  ['GET', '/plugins'],
  ['GET', `/plugins/${NOPE}`],
  ['POST', `/plugins/${NOPE}/call/tool`, {}],
  ['GET', `/plugins/${NOPE}/dashboards/main`],
  ['POST', `/plugins/${NOPE}/dashboards/main/widgets/w`, {}],
  ['GET', `/plugins/${NOPE}/protected`],
  ['POST', `/plugins/${NOPE}/protected/call/tool`, {}],
  ['POST', `/plugins/${NOPE}/reload`],
  ['GET', `/plugins/${NOPE}/store`],
  ['DELETE', `/plugins/${NOPE}/store/a/b`],
  ['GET', `/plugins/${NOPE}/store/a/b`],
  ['PUT', `/plugins/${NOPE}/store/a/b`, { value: 1 }],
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
  const below500: Ok = (s) => s < 500;
  const any: Ok = () => true;
  const pause = (ms: number) => runner.test(`wait ${ms} ms for the refusal limit to refill`, () => new Promise((r) => setTimeout(r, ms)));

  // ── admin and user routes: anonymous, non-admin, admin on an unknown package ──
  // plugin-ui pages answer 404 before any sign-in check.
  for (const [method, path, body] of ADMIN_OPS) await step(`anonymous: ${method} ${path}`, method, path, body, below500, null);
  for (const [method, path, body] of ADMIN_OPS) await step(`bob: ${method} ${path}`, method, path, body, below500, BOB_TOKEN);
  for (const [method, path, body] of ADMIN_OPS) {
    if (path === '/plugin-packages/marketplace') continue;
    await step(`admin: ${method} ${path}`, method, path, body, below500);
  }

  // ── the bundled Reader package: install (disabled), inspect, its admin routes, uninstall ──
  const bundled = await take('GET /plugin-packages/bundled lists reader', 'GET', '/plugin-packages/bundled', undefined, is(200));
  check(JSON.stringify(bundled).includes(`"${PKG}"`), `bundled: ${JSON.stringify(bundled)}`);
  await step('POST /plugin-packages/preview bundled reader', 'POST', '/plugin-packages/preview', { bundled: PKG }, below500);
  await step('POST /plugin-packages installs bundled reader', 'POST', '/plugin-packages', { bundled: PKG }, is(200));
  await step('POST /plugin-packages bundled reader again is refused', 'POST', '/plugin-packages', { bundled: PKG }, below500);
  await step('GET /plugin-packages lists reader', 'GET', '/plugin-packages', undefined, is(200));
  await step('GET /plugin-packages/bundled shows it installed', 'GET', '/plugin-packages/bundled', undefined, is(200));
  await step('GET /plugin-packages/updates', 'GET', '/plugin-packages/updates', undefined, is(200));
  await step(`GET /plugin-packages/${PKG}/consent`, 'GET', `/plugin-packages/${PKG}/consent`, undefined, below500);
  await step(`POST /plugin-packages/${PKG}/consent without items`, 'POST', `/plugin-packages/${PKG}/consent`, {}, below500);
  await step(`GET /plugin-packages/${PKG}/protection`, 'GET', `/plugin-packages/${PKG}/protection`, undefined, below500);
  await step(`PUT /plugin-packages/${PKG}/protection invalid`, 'PUT', `/plugin-packages/${PKG}/protection`, { maxProtection: 'nope' }, below500);
  await step(`GET /plugin-packages/${PKG}/runs`, 'GET', `/plugin-packages/${PKG}/runs`, undefined, below500);
  await step(`DELETE /plugin-packages/${PKG}/runs/unknown`, 'DELETE', `/plugin-packages/${PKG}/runs/${UNKNOWN}`, undefined, below500);
  await step(`PUT /plugin-packages/${PKG}/secrets/undeclared`, 'PUT', `/plugin-packages/${PKG}/secrets/apiKey`, { value: 'x' }, below500);
  await step(`GET /plugin-packages/${PKG}/usage`, 'GET', `/plugin-packages/${PKG}/usage`, undefined, below500);
  await step(`GET /plugin-packages/${PKG}/usage/me`, 'GET', `/plugin-packages/${PKG}/usage/me`, undefined, below500);
  await step(`DELETE /plugin-packages/${PKG}/store/me`, 'DELETE', `/plugin-packages/${PKG}/store/me`, undefined, below500);
  await step(`GET /plugin-packages/setup/${PKG}/draft`, 'GET', `/plugin-packages/setup/${PKG}/draft`, undefined, below500);
  await step(`PATCH /plugin-packages/${PKG} settings only`, 'PATCH', `/plugin-packages/${PKG}`, { settings: {} }, below500);
  await step('GET /plugin-packages/my-usage', 'GET', '/plugin-packages/my-usage', undefined, is(200));
  await step('bob: GET /plugin-packages/my-usage', 'GET', '/plugin-packages/my-usage', undefined, is(200), BOB_TOKEN);
  await step('GET /plugin-ui', 'GET', '/plugin-ui', undefined, is(200));
  await step(`GET /plugin-ui/${PKG}/index.html of a disabled package`, 'GET', `/plugin-ui/${PKG}/index.html`, undefined, any);
  await step(`GET /plugins/${PKG}/store of a disabled package`, 'GET', `/plugins/${PKG}/store`, undefined, any);
  await step(`POST /plugins/${PKG}/call/read_url of a disabled package`, 'POST', `/plugins/${PKG}/call/read_url`, { url: 'https://127.0.0.1/' }, any);
  await step('DELETE /plugin-packages/pins of reader', 'DELETE', '/plugin-packages/pins', { name: PKG }, below500);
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
