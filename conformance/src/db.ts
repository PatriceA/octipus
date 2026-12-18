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
import { existsSync, readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { type NormalizeContext, normalizeTables, RULES } from './normalize.ts';
import { NODE_REF } from './node-reference.ts';

const IMAGE = process.env.CONFORMANCE_PG_IMAGE ?? 'pgvector/pgvector:pg18';
const INIT_SQL = resolve(NODE_REF, 'tests/integration/postgres-init.sql');

/** `psql`: argv prefix running as the superuser on the recording's database (append flags and `-c sql`). */
export interface Database { container: string; url: string; psql: string[]; stop(): void }

/** `adminPsql`'s argv prefix for scenarios (set by the runner from `Database.psql`). */
export const PSQL_ENV = 'CONFORMANCE_DB_PSQL';

/** Run psql as the superuser on the recording's database; returns stdout. */
export function adminPsql(psql: string[], args: string[]): string {
  return execFileSync(psql[0], [...psql.slice(1), ...args], { encoding: 'utf8', maxBuffer: 1 << 30, stdio: ['ignore', 'pipe', 'pipe'] });
}

/** `adminPsql` with the runner's database (`CONFORMANCE_DB_PSQL`), for scenarios. */
export function scenarioPsql(args: string[]): string {
  const raw = process.env[PSQL_ENV];
  if (!raw) throw new Error(`${PSQL_ENV} is not set (only the runner sets it)`);
  return adminPsql(JSON.parse(raw) as string[], args);
}

/** The plan-item lane this run belongs to (parallel worktrees, AGENTS.md); '' outside a lane. */
const LANE = process.env.OCTIPUS_LANE_ID ?? '';

const docker = (args: string[], maxBuffer = 1 << 30) => execFileSync('docker', args, { encoding: 'utf8', maxBuffer, stdio: ['ignore', 'pipe', 'pipe'] });

/**
 * `name` with this run's lane before the trailing pid (`octipus-x-node-<lane>-<pid>`): lanes may
 * run in separate pid namespaces, where two live runs can share a pid and so a name. The pid stays
 * last for `strayContainers`. Characters docker rejects in names become `_`.
 */
export function laneContainerName(name: string, lane = LANE): string {
  if (!lane) return name;
  const tag = lane.replace(/[^a-zA-Z0-9_.-]/g, '_');
  const m = /^(.*)-(\d+)$/.exec(name);
  return m ? `${m[1]}-${tag}-${m[2]}` : `${name}-${tag}`;
}

export async function startDatabase(base: string): Promise<Database> {
  const name = laneContainerName(base);
  // A same-named leftover is this lane's own killed run (lane and pid are in the name).
  try { docker(['rm', '-f', '-v', name]); } catch { /* none left over from an aborted run */ }
  // Everything after launch goes by the id docker returned, never the name: teardown cannot hit a
  // container someone else created under the same name after ours was removed.
  const id = docker(['run', '-d', '--name', name, '--label', 'octipus-conformance=owned', ...(LANE ? ['--label', `octipus.lane=${LANE}`] : []), '--tmpfs', '/var/lib/postgresql',
    '-e', 'POSTGRES_DB=octipus_test', '-e', 'POSTGRES_USER=postgres', '-e', 'POSTGRES_PASSWORD=test',
    '-v', `${INIT_SQL}:/docker-entrypoint-initdb.d/01-init.sql:ro`, '-p', '127.0.0.1::5432', IMAGE]).trim();
  if (!/^[0-9a-f]{12,64}$/.test(id)) throw new Error(`docker run for ${name} returned no container id: ${JSON.stringify(id)}`);
  const stop = () => { try { docker(['rm', '-f', '-v', id]); } catch (err) { process.stderr.write(`[db] could not remove ${name} (${id}): ${(err as Error).message}\n`); } };
  try {
    const port = docker(['port', id, '5432/tcp']).trim().split('\n')[0].split(':').pop();
    const deadline = Date.now() + 60_000;
    // pg_isready flips true once during init (before the init script runs); require a real query as `octipus`.
    for (;;) {
      try {
        docker(['exec', '-e', 'PGPASSWORD=test', id, 'psql', '-h', '127.0.0.1', '-U', 'octipus', '-d', 'octipus_test', '-Atc', 'select 1']);
        break;
      } catch (err) {
        if (Date.now() > deadline) throw new Error(`Postgres in ${name} not ready after 60s: ${(err as Error).message}`);
        await new Promise((r) => setTimeout(r, 500));
      }
    }
    return { container: id, url: `postgres://octipus:test@127.0.0.1:${port}/octipus_test`, psql: ['docker', 'exec', id, 'psql', '-U', 'postgres', '-d', 'octipus_test'], stop };
  } catch (err) {
    stop();
    throw err;
  }
}

/**
 * The bundled Postgres of a backend running with `STORAGE_MODE=embedded` (plan item 4g): the backend owns
 * it; `DATA_DIR/postgres.json` (written by the Rust binary once it is up) names its URLs and binaries.
 * `stop` only reaps a server the backend left behind (killed before it could stop it).
 */
export function attachEmbedded(dataDir: string): Database {
  const info = JSON.parse(readFileSync(join(dataDir, 'postgres.json'), 'utf8')) as { url: string; adminUrl: string; binDir: string };
  const pgdata = join(dataDir, 'postgres');
  const stop = () => {
    if (!existsSync(join(pgdata, 'postmaster.pid'))) return;
    try { execFileSync(join(info.binDir, 'pg_ctl'), ['stop', '-m', 'immediate', '-D', pgdata], { stdio: 'ignore' }); } catch (err) { process.stderr.write(`[db] could not stop the embedded server: ${(err as Error).message}\n`); }
  };
  return { container: '', url: info.url, psql: [join(info.binDir, 'psql'), '-X', '-d', info.adminUrl], stop };
}

export interface TableSnapshot { count: number; sha: string; rows?: unknown[] }
export type DbSnapshot = Record<string, TableSnapshot>;
/** A snapshot plus the id labels assigned so far in this recording (carried into the next snapshot, never written). */
export interface DbState { tables: DbSnapshot; ids: Map<string, string> }

function psqlJson(db: Database, sql: string): unknown {
  const out = adminPsql(db.psql, ['-At', '-c', sql]);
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
  const tables = (psqlJson(db, `select coalesce(json_agg(tablename order by tablename), '[]') from pg_tables where schemaname = 'public'`) as string[])
    .filter((t) => !RULES.excludeTables.includes(t));
  const parts = tables.map((t) => `select '${t}' as t, coalesce((select json_agg(x) from public."${t.replace(/"/g, '""')}" x), '[]'::json) as j`);
  const raw = (tables.length ? psqlJson(db, `select json_object_agg(t, j) from (${parts.join(' union all ')}) s`) : {}) as Record<string, Array<Record<string, unknown>>>;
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
 * Run seed SQL as the superuser in the database of the running recording
 * (`CONFORMANCE_DB_PSQL`, set by the runner), for scenario data no route
 * creates on request. Throws on the first failing statement.
 */
export function seedSql(sql: string): void {
  scenarioPsql(['-v', 'ON_ERROR_STOP=1', '-q', '-c', sql]);
}

/** Whether a process with this pid exists (EPERM: it does, as another user's). */
function alive(pid: number): boolean {
  try { process.kill(pid, 0); return true; } catch (err) { return (err as NodeJS.ErrnoException).code === 'EPERM'; }
}

/**
 * Remove containers a killed run left behind. A container labelled with another lane
 * (`octipus.lane`) is never touched: that lane may run in another pid namespace, where its live
 * run's pid looks dead from here, and its own next run or `gate-run.sh stop` removes its leftovers.
 * Otherwise a container is named after the run that made it (`…-<pid>`): one whose run is still
 * alive is another recording in progress and stays. A name without a pid is removed as before.
 */
export function removeStrayContainers(isAlive: (pid: number) => boolean = alive): void {
  const rows = docker(['ps', '-a', '--filter', 'label=octipus-conformance', '--format', '{{.ID}} {{.Names}} {{.Label "octipus.lane"}}']).trim();
  const stray = strayContainers(rows, isAlive);
  if (stray.length) docker(['rm', '-f', '-v', ...stray]);
}

/** The ids among `docker ps --format '{{.ID}} {{.Names}} {{.Label "octipus.lane"}}'` rows whose owning run is gone. */
export function strayContainers(rows: string, isAlive: (pid: number) => boolean, lane = LANE): string[] {
  return rows.split('\n').filter(Boolean).flatMap((row) => {
    const [id, name = '', rowLane = ''] = row.split(' ');
    if (rowLane && rowLane !== lane) return [];
    const pid = /-(\d+)$/.exec(name)?.[1];
    return pid !== undefined && Number(pid) !== process.pid && isAlive(Number(pid)) ? [] : [id];
  });
}
