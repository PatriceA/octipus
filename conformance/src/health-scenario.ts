/**
 * Health scenario (item N1, docs/handoffs/67921d0e.md): every operation of the
 * `health` tag (src/api/routes/health.ts) with each principal. The anonymous
 * caller reaches the public probes (`/`, `/live`, `/ready`, `/database`,
 * `/storage`) and gets the 401 of every other route; the non-admin `bob` gets
 * the reduced `/detailed`, the `/time` and `/browser-bridge` answers and the
 * 403 of the admin routes; the admin reads `/browser-bridge`, `/time` and the
 * `/features` rows of the run's model state. The admin `/detailed`, `/models`
 * and `/channels` answers are recorded by `mcp-tools`.
 *
 * Runs last, so it changes no earlier recording; it writes nothing.
 */
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import { fixtures } from '../node-reference/scripts/e2e/fixtures.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { BOB_TOKEN } from './notifications-scenario.ts';

type Body = Record<string, unknown>;

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

const PUBLIC = ['/health', '/health/', '/health/live', '/health/ready', '/health/database', '/health/storage'];
const SIGNED_IN = ['/health/time', '/health/browser-bridge'];
const ADMIN = ['/health/features', '/health/models', '/health/channels'];

export async function testHealthNative(runner: TestRunner, _client: APIClient): Promise<void> {
  const base = process.env.API_URL ?? '';
  const step = (name: string, path: string, ok: (status: number, data: Body) => boolean, token: string | null) =>
    runner.test(name, async () => {
      const res = await fetch(`${base}${path}`, {
        headers: { Connection: 'close', ...(token ? { Authorization: `Bearer ${token}` } : {}) },
      });
      const text = await res.text();
      let data: Body = {};
      try { data = JSON.parse(text) as Body; } catch { data = { text }; }
      check(ok(res.status, data), `GET ${path}: ${res.status} ${text}`);
    });
  const is = (want: number) => (s: number) => s === want;

  for (const path of PUBLIC) await step(`anonymous: ${path}`, path, is(200), null);
  for (const path of [...SIGNED_IN, '/health/detailed', ...ADMIN]) await step(`anonymous: ${path}`, path, is(401), null);

  for (const path of SIGNED_IN) await step(`bob: ${path}`, path, is(200), BOB_TOKEN);
  await step('bob: /health/detailed is the reduced answer', '/health/detailed',
    (s, d) => s === 200 && Object.keys(d).sort().join() === 'status,version', BOB_TOKEN);
  for (const path of ADMIN) await step(`bob: ${path}`, path, is(403), BOB_TOKEN);

  await step('admin: /health/browser-bridge without an extension', '/health/browser-bridge',
    (s, d) => s === 200 && d.connected === false, fixtures.authToken);
  await step('admin: /health/time', '/health/time', is(200), fixtures.authToken);
  await step('admin: /health/features lists every feature row', '/health/features',
    (s, d) => s === 200 && (d.features as unknown[]).length === 12, fixtures.authToken);
}
