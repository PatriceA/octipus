/**
 * contract/db-schema.sql — the schema after every migration, as pg_dump prints it.
 *
 * A throwaway pgvector container (the image docker-compose.yml runs), the
 * repository's own `scripts/migrate.ts` against it, then `pg_dump
 * --schema-only` from inside the container so client and server versions
 * match. The container is removed whatever happens.
 *
 * pg_dump 16.10+ wraps the dump in `\restrict <random key>` / `\unrestrict`;
 * those two lines are dropped so the file is stable between runs. So are the
 * `-- Dumped from/by ... version` header lines: the image tag floats across
 * minor releases (D12), and the version is still reported in counts.json.
 */
import { execFileSync, spawnSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { applyContractEnv, REPO_ROOT, report, writeText } from './lib';

applyContractEnv();

const IMAGE = 'pgvector/pgvector:pg18';
const NAME = `octipus-contract-pg-${process.pid}`;
const PASSWORD = 'contract';
const DB = 'octipus';

function docker(...args: string[]): string {
  return execFileSync('docker', args, { encoding: 'utf-8', stdio: ['ignore', 'pipe', 'pipe'] }).trim();
}

function psql(sql: string): string {
  return docker('exec', NAME, 'psql', '-U', 'postgres', '-d', DB, '-At', '-c', sql);
}

let started = false;
try {
  docker('run', '-d', '--rm', '--name', NAME, '-e', `POSTGRES_PASSWORD=${PASSWORD}`, '-e', `POSTGRES_DB=${DB}`, '-p', '127.0.0.1::5432', IMAGE);
  started = true;
  const port = docker('port', NAME, '5432/tcp').split('\n')[0].split(':').pop();
  if (!port) throw new Error('No host port for the contract Postgres container');

  // -h: the init script's temporary server listens on the socket only.
  const deadline = Date.now() + 60_000;
  while (spawnSync('docker', ['exec', NAME, 'pg_isready', '-h', '127.0.0.1', '-U', 'postgres', '-d', DB]).status !== 0) {
    if (Date.now() > deadline) throw new Error('Contract Postgres did not become ready within 60 s');
    await new Promise((r) => setTimeout(r, 500));
  }

  const migrate = spawnSync('npx', ['tsx', '--import', './scripts/md-loader.mjs', 'scripts/migrate.ts'], {
    cwd: REPO_ROOT,
    env: { ...process.env, STORAGE_MODE: 'external', DATABASE_URL: `postgres://postgres:${PASSWORD}@127.0.0.1:${port}/${DB}` },
    encoding: 'utf-8',
  });
  if (migrate.status !== 0) throw new Error(`scripts/migrate.ts failed (exit ${migrate.status}):\n${migrate.stdout}\n${migrate.stderr}`);

  const dump = docker('exec', NAME, 'pg_dump', '-U', 'postgres', '-d', DB, '--schema-only', '--no-owner', '--no-privileges');
  const stable = dump.split('\n').filter((l) => !/^\\(un)?restrict /.test(l) && !/^-- Dumped (from database|by pg_dump) version /.test(l)).join('\n');
  writeText('db-schema.sql', `${stable.trimEnd()}\n`);

  const journal = JSON.parse(readFileSync(join(REPO_ROOT, 'src/db/migrations/meta/_journal.json'), 'utf-8')) as { entries: unknown[] };
  report('db', {
    migrationsInJournal: journal.entries.length,
    tables: Number(psql("select count(*) from information_schema.tables where table_schema = 'public' and table_type = 'BASE TABLE'")),
    views: Number(psql("select count(*) from information_schema.views where table_schema = 'public'")),
    indexes: Number(psql("select count(*) from pg_indexes where schemaname = 'public'")),
    functions: Number(psql("select count(*) from pg_proc p join pg_namespace n on n.oid = p.pronamespace where n.nspname = 'public'")),
    extensions: psql('select string_agg(extname, \',\' order by extname) from pg_extension'),
    postgres: psql('show server_version'),
  });
} finally {
  if (started) spawnSync('docker', ['rm', '-f', '-v', NAME], { stdio: 'ignore' });
}
process.exit(0);
