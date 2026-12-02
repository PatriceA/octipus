/**
 * Throwaway Postgres + pgvector in docker, and per-table snapshots.
 *
 * The container is the same image and init script as the integration lane
 * (tests/integration/postgres-init.sql): the backend connects as the
 * non-superuser `octipus` role so RLS applies as in production; snapshots are
 * read as `postgres` so they see every row.
 */
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { resolve } from 'node:path';
import { type NormalizeContext, normalizeTables, RULES } from './normalize.ts';

const IMAGE = process.env.CONFORMANCE_PG_IMAGE ?? 'pgvector/pgvector:pg16';
const INIT_SQL = resolve(import.meta.dirname, '../../tests/integration/postgres-init.sql');

export interface Database { container: string; url: string; stop(): void }

const docker = (args: string[], maxBuffer = 1 << 30) => execFileSync('docker', args, { encoding: 'utf8', maxBuffer, stdio: ['ignore', 'pipe', 'pipe'] });

export async function startDatabase(name: string): Promise<Database> {
  try { docker(['rm', '-f', name]); } catch { /* none left over from an aborted run */ }
  docker(['run', '-d', '--name', name, '--label', 'octipus-conformance=owned', '--tmpfs', '/var/lib/postgresql/data',
    '-e', 'POSTGRES_DB=octipus_test', '-e', 'POSTGRES_USER=postgres', '-e', 'POSTGRES_PASSWORD=test',
    '-v', `${INIT_SQL}:/docker-entrypoint-initdb.d/01-init.sql:ro`, '-p', '127.0.0.1::5432', IMAGE]);
  const stop = () => { try { docker(['rm', '-f', '-v', name]); } catch (err) { process.stderr.write(`[db] could not remove ${name}: ${(err as Error).message}\n`); } };
  try {
    const port = docker(['port', name, '5432/tcp']).trim().split('\n')[0].split(':').pop();
    const deadline = Date.now() + 60_000;
    // pg_isready flips true once during init (before the init script runs); require a real query as `octipus`.
    for (;;) {
      try {
        docker(['exec', '-e', 'PGPASSWORD=test', name, 'psql', '-h', '127.0.0.1', '-U', 'octipus', '-d', 'octipus_test', '-Atc', 'select 1']);
        break;
      } catch (err) {
        if (Date.now() > deadline) throw new Error(`Postgres in ${name} not ready after 60s: ${(err as Error).message}`);
        await new Promise((r) => setTimeout(r, 500));
      }
    }
    return { container: name, url: `postgres://octipus:test@127.0.0.1:${port}/octipus_test`, stop };
  } catch (err) {
    stop();
    throw err;
  }
}

export interface TableSnapshot { count: number; sha: string; rows?: unknown[] }
export type DbSnapshot = Record<string, TableSnapshot>;
/** A snapshot plus the id labels assigned so far in this recording (carried into the next snapshot, never written). */
export interface DbState { tables: DbSnapshot; ids: Map<string, string> }

function psqlJson(container: string, sql: string): unknown {
  const out = docker(['exec', container, 'psql', '-U', 'postgres', '-d', 'octipus_test', '-At', '-c', sql]);
  return JSON.parse(out.trim() || 'null');
}

/**
 * Snapshot every public table. Each table carries its row count and a digest
 * of its normalised, sorted rows; the rows themselves are kept only for tables
 * that changed since `previous` (or all of them when there is none), which
 * keeps the baseline readable without losing any comparison power. Ids are
 * numbered across tables (see `normalizeTables`), continuing `previous`'s labels.
 */
export function snapshot(db: Database, ctx: NormalizeContext, previous?: DbState): DbState {
  const tables = (psqlJson(db.container, `select coalesce(json_agg(tablename order by tablename), '[]') from pg_tables where schemaname = 'public'`) as string[])
    .filter((t) => !RULES.excludeTables.includes(t));
  const parts = tables.map((t) => `select '${t}' as t, coalesce((select json_agg(x) from public."${t.replace(/"/g, '""')}" x), '[]'::json) as j`);
  const raw = (tables.length ? psqlJson(db.container, `select json_object_agg(t, j) from (${parts.join(' union all ')}) s`) : {}) as Record<string, Array<Record<string, unknown>>>;
  const norm = normalizeTables(Object.fromEntries(tables.map((t) => [t, raw[t] ?? []])), ctx, previous?.ids);
  const out: DbSnapshot = {};
  for (const t of tables) {
    const rows = norm.tables[t];
    const sha = createHash('sha256').update(JSON.stringify(rows)).digest('hex').slice(0, 16);
    out[t] = { count: rows.length, sha, ...(previous?.tables[t]?.sha === sha ? {} : { rows }) };
  }
  return { tables: out, ids: norm.ids };
}

/**
 * Run seed SQL as `postgres` in the database of the running recording
 * (`CONFORMANCE_DB_CONTAINER`, set by the runner), for scenario data no route
 * creates on request. Throws on the first failing statement.
 */
export function seedSql(sql: string): void {
  const container = process.env.CONFORMANCE_DB_CONTAINER;
  if (!container) throw new Error('seedSql: CONFORMANCE_DB_CONTAINER is not set (only the runner sets it)');
  docker(['exec', container, 'psql', '-U', 'postgres', '-d', 'octipus_test', '-v', 'ON_ERROR_STOP=1', '-q', '-c', sql]);
}

/** Whether a process with this pid exists (EPERM: it does, as another user's). */
function alive(pid: number): boolean {
  try { process.kill(pid, 0); return true; } catch (err) { return (err as NodeJS.ErrnoException).code === 'EPERM'; }
}

/**
 * Remove containers a killed run left behind. A container is named after the run that made it
 * (`…-<pid>`): one whose run is still alive is another recording in progress (a parallel plan-item
 * lane) and stays. A name without a pid is removed as before.
 */
export function removeStrayContainers(isAlive: (pid: number) => boolean = alive): void {
  const rows = docker(['ps', '-a', '--filter', 'label=octipus-conformance', '--format', '{{.ID}} {{.Names}}']).trim();
  const stray = strayContainers(rows, isAlive);
  if (stray.length) docker(['rm', '-f', '-v', ...stray]);
}

/** The ids among `docker ps --format '{{.ID}} {{.Names}}'` rows whose owning run is gone. */
export function strayContainers(rows: string, isAlive: (pid: number) => boolean): string[] {
  return rows.split('\n').filter(Boolean).flatMap((row) => {
    const [id, name = ''] = row.split(' ');
    const pid = /-(\d+)$/.exec(name)?.[1];
    return pid !== undefined && Number(pid) !== process.pid && isAlive(Number(pid)) ? [] : [id];
  });
}
