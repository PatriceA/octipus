/**
 * Node side of tests/service_parity.rs: runs the plugin package service
 * (src/plugins/packages/service.ts, bundled.ts) through the same steps as the
 * Rust side, on a migrated Postgres (DATABASE_URL) with its own workspace
 * (WORKSPACE_PATH), and prints one JSON object: each step's outcome, the
 * Reader's view after its install, and the rows it left (plugin_packages,
 * the plugin_package audit rows, the vault's system rows).
 *
 *   service-peer.ts <actor uuid> <echo fixture dir>
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { sql } from 'drizzle-orm';
import { getDb } from '@/db/postgres';
import { installBundled } from '@/plugins/packages/bundled';
import { initializeVault } from '@/security/vault';
import {
  configure, installFromDirectory, listPackages, PluginPackageError, setEnabled, setSecret, uninstall, updateSettings,
} from '@/plugins/packages/service';

const [actor, echoDir] = process.argv.slice(2);
const results: unknown[] = [];

// Each step's outcome and the plugin_packages rows right after it.
async function step(name: string, run: () => Promise<unknown>): Promise<void> {
  let outcome: Record<string, unknown>;
  try {
    await run();
    outcome = { step: name, ok: true };
  } catch (err) {
    if (err instanceof PluginPackageError) outcome = { step: name, code: err.code, message: err.message, problems: err.problems };
    else outcome = { step: name, thrown: String(err) };
  }
  results.push({ ...outcome, packages: await rows('SELECT * FROM plugin_packages ORDER BY name') });
}

const rows = async (query: string): Promise<unknown[]> => {
  const result = (await getDb().execute(sql.raw(`SELECT to_jsonb(t)::text AS j FROM (${query}) t`))) as unknown;
  // postgres-js answers an array, node-postgres `{ rows }`.
  const list = (Array.isArray(result) ? result : (result as { rows: unknown[] }).rows) as Array<{ j: string }>;
  return list.map((r) => JSON.parse(r.j));
};

await initializeVault();
let readerView: unknown = null;
await step('install reader', () => installBundled('reader', actor));
await step('view', async () => { readerView = (await listPackages()).find((v) => v.name === 'reader') ?? null; });
await step('install reader again', () => installBundled('reader', actor));
await step('install echo', () => installFromDirectory(echoDir, actor));
await step('enable without settings', () => setEnabled('echo-plugin', true, actor));
await step('bad settings', () => updateSettings('echo-plugin', { region: 'mars' }, actor));
await step('settings', () => updateSettings('echo-plugin', { region: 'eu' }, actor));
await step('secret', () => setSecret('echo-plugin', 'ECHO_TOKEN', 't0ken', actor));
const vaultSeen = await rows(`SELECT name, description, tags FROM vault WHERE user_id = 'system' AND scope = 'system' AND is_active ORDER BY name`);
await step('undeclared secret', () => setSecret('echo-plugin', 'NOPE', 'x', actor));
await step('enable', () => setEnabled('echo-plugin', true, actor));
await step('remove required secret while enabled', () => setSecret('echo-plugin', 'ECHO_TOKEN', null, actor));
await step('disable', () => setEnabled('echo-plugin', false, actor));
await step('upgrade', () => installFromDirectory(echoDir, actor, { upgrade: true }));
await step('approve content true', () => configure('echo-plugin', { approveContent: true }, actor));
await step('remove secret', () => setSecret('echo-plugin', 'ECHO_TOKEN', null, actor));
await step('uninstall echo', () => uninstall('echo-plugin', actor));
await step('undeclared scope', () => configure('reader', { approveHostScopes: ['mail:send'] }, actor));
await step('approve scopes', () => configure('reader', { approveHostScopes: ['web:read', 'model:complete', 'notes:write', 'tasks:write'] }, actor));
// The Reader's own lifecycle: what it supports, and what it refuses.
await step('reader settings', () => updateSettings('reader', {}, actor));
await step('reader undeclared setting', () => updateSettings('reader', { mode: 'x' }, actor));
await step('reader undeclared secret', () => setSecret('reader', 'TOKEN', 'x', actor));
await step('enable reader', () => setEnabled('reader', true, actor));
await step('disable reader', () => setEnabled('reader', false, actor));
await step('upgrade reader', () => installBundled('reader', actor, { upgrade: true }));
await step('uninstall reader', () => uninstall('reader', actor));

const out = {
  results,
  readerView,
  vaultSeen,
  packages: await rows('SELECT * FROM plugin_packages ORDER BY name'),
  audit: await rows(`SELECT user_id, action, resource_type, resource_id, details FROM audit_log WHERE resource_type = 'plugin_package' ORDER BY created_at, id`),
  vault: await rows(`SELECT name, description, tags FROM vault WHERE user_id = 'system' AND scope = 'system' AND is_active ORDER BY name`),
};
process.stdout.write(`${JSON.stringify(out)}\n`, () => process.exit(0));
