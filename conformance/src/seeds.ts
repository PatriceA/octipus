/**
 * `npm run seeds`: the Rust seeds (`octipus seed`, rust/crates/octipus-db/src/seed.rs) against Node's
 * (src/db/seed-*.ts, in src/index.ts boot order), by DB snapshot diff.
 *
 * Two throwaway databases, both migrated by `octipus migrate` (schema identity is proven by the contract dump test),
 * then four rounds, each ending in a full `snapshot()` diff (every public table, the runner's normalisation) plus a
 * raw comparison of `pipeline_templates.shipped_hash`, which the normalisation redacts:
 *
 * 1. fresh: Node seeds db N, Rust seeds db R;
 * 2. second boot: the same again (update paths that fire on an unchanged row);
 * 3. drift: the same edits on both (user-edited, legacy and deleted rows; `DRIFT_SQL`), then a reseed;
 * 4. cross: Rust reseeds N, Node reseeds R; each must also equal its own round-3 snapshot.
 *
 * Exit 0 only when every round has zero diff. Needs Docker and `rust/target/release/octipus`.
 */
import { execFileSync, spawnSync } from 'node:child_process';
import { existsSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { type Database, type DbSnapshot, removeStrayContainers, snapshot, startDatabase } from './db.ts';

const REPO = resolve(import.meta.dirname, '../..');
const BIN = join(REPO, 'rust/target/release/octipus');

/** Edits a user or an older install leaves behind, one per seed rule. */
export const DRIFT_SQL = `
-- skills: edited fields, a deleted system skill, NULL content
UPDATE skills SET description = 'edited', category = 'engineering', principles = '["mine"]' WHERE id = 'software-architecture';
DELETE FROM skill_topic_assignments WHERE skill_id = 'technical-writing';
DELETE FROM skills WHERE id = 'technical-writing';
UPDATE skills SET content = NULL WHERE id = (SELECT id FROM skills WHERE is_system ORDER BY id DESC LIMIT 1);
-- assignments: a retired one back, a default one gone
INSERT INTO skill_topic_assignments (skill_id, topic) VALUES ('plugin-development', 'coding');
DELETE FROM skill_topic_assignments WHERE id = (SELECT id FROM skill_topic_assignments ORDER BY skill_id, topic LIMIT 1);
-- roles: stale system row, customized row, deleted row, non-system row
UPDATE roles SET tool_ids = (tool_ids - 0) || '["gitlab", "connector:jira", "connector_call_tool", "mine", "mine"]'::jsonb,
  system_prompt_template = 'edited', core_tool_ids = '[]', critical_rules = '["x"]', read_only = NOT read_only,
  description = 'd', default_topic = 'analysis' WHERE role = 'coding';
UPDATE roles SET customized = true, system_prompt_template = 'mine', default_topic = 'old', tool_ids = '["gitlab"]' WHERE role = 'research';
DELETE FROM roles WHERE role = 'qa';
UPDATE roles SET is_system = false, system_prompt_template = 'x', default_topic = 'y', tool_ids = '[]' WHERE role = 'writing';
-- presets: untouched-but-stale (refresh), legacy without hash (adopt), edited (backfill + parameters), deleted
UPDATE pipeline_templates t SET steps = s.steps, shipped_hash = s.shipped_hash FROM pipeline_templates s
  WHERE t.name = 'Research & Analysis' AND s.name = 'Bug Fix';
UPDATE pipeline_templates SET shipped_hash = NULL WHERE name = 'Bug Fix';
UPDATE pipeline_templates SET parameters = '[]', shipped_hash = NULL, steps = (
  SELECT jsonb_agg((s - 'producesArtifacts' - 'runsCommands' - 'readOnly' - 'mechanical' - 'hostServices' - 'stageType'
    - 'retryTargetStage' - 'verifyCommand') || '{"prompt": "mine"}' ORDER BY n)
  FROM jsonb_array_elements(steps) WITH ORDINALITY e(s, n)) WHERE name = 'Full Development Cycle';
`;

function psql(db: Database, sql: string): string {
  return execFileSync('docker', ['exec', db.container, 'psql', '-U', 'postgres', '-d', 'octipus_test', '-v', 'ON_ERROR_STOP=1', '-Atq', '-c', sql], { encoding: 'utf8' }).trim();
}

function rustSeed(db: Database): void {
  execFileSync(BIN, ['seed'], { cwd: REPO, env: { PATH: process.env.PATH ?? '', DATABASE_URL: db.url, LOG_LEVEL: 'warn' }, stdio: ['ignore', 'inherit', 'inherit'] });
}

function nodeSeed(db: Database): void {
  const run = spawnSync(process.execPath, [...process.execArgv, import.meta.filename, 'node-seed'], {
    cwd: resolve(import.meta.dirname, '..'), // execArgv holds paths relative to conformance/
    env: { ...process.env, DATABASE_URL: db.url },
    encoding: 'utf8',
  });
  if (run.status !== 0) throw new Error(`Node seed exited ${run.status}\n${run.stderr}${run.stdout}`);
}

/** The Node boot seeds, in src/index.ts order, each isolated like its `seedStep` (a failure is fatal here). */
async function runNodeSeeds(): Promise<void> {
  Object.assign(process.env, {
    STORAGE_MODE: 'external', SKIP_MIGRATIONS: 'true', LOG_LEVEL: 'error', NODE_ENV: 'test', TZ: 'UTC',
    MASTER_KEY: 'seeds-master-key-0123456789abcdef', JWT_SECRET: 'seeds-jwt-secret-0123456789abcdef', SESSION_SECRET: 'seeds-session-secret-0123456789abcdef',
  });
  const { initializeDb, closeDb } = await import('../node-reference/src/db/postgres.ts');
  const { seedPresetTemplates } = await import('../node-reference/src/db/seed-presets.ts');
  const { seedSkills } = await import('../node-reference/src/db/seed-skills.ts');
  const { seedSkillTopicAssignments } = await import('../node-reference/src/db/seed-skill-topic-assignments.ts');
  const { seedRoles } = await import('../node-reference/src/db/seed-roles.ts');
  await initializeDb();
  try {
    await seedPresetTemplates();
    await seedSkills();
    await seedSkillTopicAssignments();
    await seedRoles();
  } finally {
    await closeDb();
  }
}

/** Table-level differences between two snapshots, with the first differing rows. */
export function diffSnapshots(a: DbSnapshot, b: DbSnapshot): string[] {
  const out: string[] = [];
  for (const t of [...new Set([...Object.keys(a), ...Object.keys(b)])].sort()) {
    if (a[t]?.sha === b[t]?.sha) continue;
    const rowsA = (a[t]?.rows ?? []).map((r) => JSON.stringify(r));
    const rowsB = new Set((b[t]?.rows ?? []).map((r) => JSON.stringify(r)));
    const only = rowsA.filter((r) => !rowsB.has(r)).slice(0, 2).map((r) => r.slice(0, 400));
    out.push(`${t}: ${a[t]?.count ?? 'missing'} vs ${b[t]?.count ?? 'missing'} rows; e.g. only left: ${only.join(' | ') || '(none)'}`);
  }
  return out;
}

const take = (db: Database) => snapshot(db, { ids: new Map(), replace: [] }).tables;
const hashes = (db: Database) => psql(db, 'SELECT coalesce(string_agg(name || \'=\' || coalesce(shipped_hash, \'NULL\'), \',\' ORDER BY name), \'\') FROM pipeline_templates');

async function main(): Promise<number> {
  if (!existsSync(BIN)) throw new Error(`${BIN} missing; run: cargo build --release --bin octipus (in rust/)`);
  removeStrayContainers();
  const n = await startDatabase(`octipus-seeds-node-${process.pid}`);
  let r: Database | undefined;
  try {
    r = await startDatabase(`octipus-seeds-rust-${process.pid}`);
    for (const db of [n, r]) execFileSync(BIN, ['migrate'], { cwd: REPO, env: { PATH: process.env.PATH ?? '', DATABASE_URL: db.url, LOG_LEVEL: 'warn' }, stdio: ['ignore', 'inherit', 'inherit'] });
    let failures = 0;
    const round = (name: string, extra: string[] = []) => {
      const diff = [...diffSnapshots(take(n), take(r as Database)), ...extra];
      const hn = hashes(n);
      const hr = hashes(r as Database);
      if (hn !== hr) diff.push(`pipeline_templates.shipped_hash: node ${hn} vs rust ${hr}`);
      console.log(`${name}: ${diff.length ? `${diff.length} DIFFERENCES` : 'zero diff'}`);
      for (const d of diff) console.log(`  ${d}`);
      failures += diff.length;
    };
    nodeSeed(n);
    rustSeed(r);
    round('fresh');
    nodeSeed(n);
    rustSeed(r);
    round('second boot');
    for (const db of [n, r]) psql(db, DRIFT_SQL);
    const driftedN = take(n);
    const driftedR = take(r);
    nodeSeed(n);
    rustSeed(r);
    // Non-vacuity: each reseed must repair the drift, or equal snapshots would prove nothing.
    const repaired = (before: DbSnapshot, db: Database, who: string) =>
      (diffSnapshots(before, take(db)).length ? [] : [`${who} reseed after DRIFT_SQL changed nothing`]);
    round('drift', [...repaired(driftedN, n, 'node'), ...repaired(driftedR, r, 'rust')]);
    const beforeN = take(n);
    const beforeR = take(r);
    rustSeed(n);
    nodeSeed(r);
    round('cross', [
      ...diffSnapshots(beforeN, take(n)).map((d) => `rust reseed changed node-seeded db: ${d}`),
      ...diffSnapshots(beforeR, take(r)).map((d) => `node reseed changed rust-seeded db: ${d}`),
    ]);
    return failures ? 1 : 0;
  } finally {
    r?.stop();
    n.stop();
  }
}

if (import.meta.main) {
  const job = process.argv[2] === 'node-seed' ? runNodeSeeds().then(() => 0) : main();
  job.then((code) => process.exit(code), (err: unknown) => {
    console.error('seeds:', err instanceof Error ? err.message : err);
    process.exit(2);
  });
}
