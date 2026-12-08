/**
 * Node side of tests/resolve_pg.rs.
 *
 *   resolve-peer.ts <cases.json>
 *       runs every case against DATABASE_URL and prints one JSON array (one
 *       entry per case) on the last stdout line: the resolved row's name or
 *       null, a list of names (`forUser`), a boolean (`registered`), or
 *       "error" when the call threw.
 *
 * Deleted with src/ in phase 6.
 */
import { readFileSync } from 'node:fs';

const [, , casesPath] = process.argv;
const cases = JSON.parse(readFileSync(casesPath, 'utf8')) as any[];

const { initializeDb, closeDb } = await import('@/db/postgres');
const { initializeStorage } = await import('@/db/storage');
const { resolveModel, isRegisteredModel } = await import('@/models/resolve-model');
const { getModelRegistry } = await import('@/models/model-registry');
await initializeDb();
initializeStorage({ mode: 'embedded' });
const registry = getModelRegistry();

const name = (row: { name: string } | null) => row?.name ?? null;
async function run(c: any): Promise<unknown> {
  const scope = { inSpace: c.inSpace, spaceRole: c.spaceRole ?? undefined, sponsor: c.sponsor ?? null };
  switch (c.op) {
    case 'topic':
      return name(await resolveModel({ userId: c.userId ?? undefined, topic: c.topic, backup: c.backup, fallbackToDefault: c.fallbackToDefault, ...scope }));
    case 'name':
      return name(await resolveModel({ userId: c.userId, name: c.name, ...scope }));
    case 'visible':
      return name(await registry.getModelVisibleTo(c.name, c.userId));
    case 'visibleById':
      return name(await registry.getModelByModelIdVisibleTo(c.name, c.userId));
    case 'forUser':
      return (await registry.getModelsForUser(c.userId)).map((r) => r.name);
    case 'registered':
      return isRegisteredModel(c.name, c.userId);
    default:
      throw new Error(`unknown op ${c.op}`);
  }
}

const out = [];
for (const c of cases) {
  try {
    out.push(await run(c));
  } catch {
    out.push('error');
  }
}
await closeDb();
// Exit only once the pipe took it all: process.exit right after a large
// console.log cuts piped stdout at 64 KiB.
process.stdout.write(`${JSON.stringify(out)}\n`, () => process.exit(0));
