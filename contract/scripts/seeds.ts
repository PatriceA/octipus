/**
 * contract/seeds.json — what the Node boot seeds write, as data the Rust
 * seeds (`rust/crates/octipus-db/src/seed.rs`) replay with the same
 * idempotent rules.
 *
 * Two seeds keep their input private (`SYSTEM_SKILLS`, `DEFAULT_ASSIGNMENTS`
 * are module constants), so this step runs the real seeds in boot order
 * (src/index.ts: presets, skills, skill-topic assignments, roles) against a
 * throwaway migrated Postgres and reads back what they wrote:
 *
 * - `skills[].row`: the row after the first boot (the insert), without the
 *   timestamps. `skills[].shipped`: the shipped fields after the second boot.
 *   They differ where the insert fell back to a column default the update
 *   path does not use (`category` defaults to `engineering` in the table but
 *   to `general` in `shippedFields`).
 * - `skillTopicAssignments.defaults`: the rows the first boot inserted.
 *
 * The other inputs are exported and are taken from the code directly:
 * `PRESET_TEMPLATES`, the built-in roles of the role registry and
 * `RETIRED_TOOL_IDS`. The retired assignments are read from the source text
 * of src/db/seed-skill-topic-assignments.ts (a non-exported constant).
 * `presets[].shippedHash` is the hash Node stored, so the Rust hash can be
 * checked against it.
 */
import { execFileSync, spawnSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { applyContractEnv, REPO_ROOT, report, writeStable } from './lib';

applyContractEnv();

const IMAGE = 'pgvector/pgvector:pg18';
const NAME = `octipus-contract-seeds-${process.pid}`;
const PASSWORD = 'contract';
const DB = 'octipus';

const docker = (...args: string[]) => execFileSync('docker', args, { encoding: 'utf-8', stdio: ['ignore', 'pipe', 'pipe'] }).trim();

function retiredAssignments(): Array<{ skillId: string; topic: string }> {
  const source = readFileSync(join(REPO_ROOT, 'src/db/seed-skill-topic-assignments.ts'), 'utf-8');
  const block = /const RETIRED_ASSIGNMENTS[^=]*=\s*\[([\s\S]*?)\n\];/.exec(source)?.[1];
  if (!block) throw new Error('RETIRED_ASSIGNMENTS not found in src/db/seed-skill-topic-assignments.ts');
  const entries = [...block.replace(/\/\/.*$/gm, '').matchAll(/\{\s*skillId:\s*'([^']+)',\s*topic:\s*'([^']+)'\s*\}/g)].map((m) => ({ skillId: m[1], topic: m[2] }));
  // Every non-comment `{` must have parsed; a new field or quoting style must fail loudly, not drop an entry.
  if (entries.length === 0 || entries.length !== (block.replace(/\/\/.*$/gm, '').match(/\{/g) ?? []).length) {
    throw new Error(`RETIRED_ASSIGNMENTS has a shape this parser does not know: ${block}`);
  }
  return entries;
}

let started = false;
try {
  docker('run', '-d', '--rm', '--name', NAME, '-e', `POSTGRES_PASSWORD=${PASSWORD}`, '-e', `POSTGRES_DB=${DB}`, '-p', '127.0.0.1::5432', IMAGE);
  started = true;
  const port = docker('port', NAME, '5432/tcp').split('\n')[0].split(':').pop();
  if (!port) throw new Error('No host port for the contract Postgres container');
  const deadline = Date.now() + 60_000;
  while (spawnSync('docker', ['exec', NAME, 'pg_isready', '-h', '127.0.0.1', '-U', 'postgres', '-d', DB]).status !== 0) {
    if (Date.now() > deadline) throw new Error('Contract Postgres did not become ready within 60 s');
    await new Promise((r) => setTimeout(r, 500));
  }
  const url = `postgres://postgres:${PASSWORD}@127.0.0.1:${port}/${DB}`;
  const migrate = spawnSync('npx', ['tsx', '--import', './scripts/md-loader.mjs', 'scripts/migrate.ts'], {
    cwd: REPO_ROOT,
    env: { ...process.env, STORAGE_MODE: 'external', DATABASE_URL: url },
    encoding: 'utf-8',
  });
  if (migrate.status !== 0) throw new Error(`scripts/migrate.ts failed (exit ${migrate.status}):\n${migrate.stdout}\n${migrate.stderr}`);

  Object.assign(process.env, { STORAGE_MODE: 'external', DATABASE_URL: url });
  const { initializeDb, queryRaw, closeDb } = await import('@/db/postgres');
  const { PRESET_TEMPLATES, seedPresetTemplates } = await import('@/db/seed-presets');
  const { seedSkills } = await import('@/db/seed-skills');
  const { seedSkillTopicAssignments } = await import('@/db/seed-skill-topic-assignments');
  const { seedRoles } = await import('@/db/seed-roles');
  const { listRegisteredRoles } = await import('@/core/agent/role-registry');
  const { RETIRED_TOOL_IDS, RETIRED_CONNECTOR_BINDING_PREFIX } = await import('@/core/agent/retired-tools');

  await initializeDb();
  const boot = async () => {
    await seedPresetTemplates();
    await seedSkills();
    await seedSkillTopicAssignments();
    await seedRoles();
  };

  await boot();
  const inserted = (await queryRaw(
    `SELECT to_jsonb(s) - 'created_at' - 'updated_at' AS row FROM skills s WHERE is_system ORDER BY created_at, id`,
  )).rows.map((r) => r.row as Record<string, unknown>);
  const defaults = (await queryRaw(
    'SELECT skill_id, topic, is_active FROM skill_topic_assignments ORDER BY created_at, skill_id, topic',
  )).rows.map((r) => ({ skillId: r.skill_id as string, topic: r.topic as string, isActive: r.is_active as boolean }));
  const hashes = new Map((await queryRaw('SELECT name, shipped_hash FROM pipeline_templates WHERE is_preset'))
    .rows.map((r) => [r.name as string, r.shipped_hash as string]));

  await boot();
  const shipped = new Map((await queryRaw(
    `SELECT id, jsonb_build_object('category', category, 'content', coalesce(content, ''), 'description', description,
       'principles', principles, 'bestPractices', best_practices, 'antiPatterns', anti_patterns, 'frameworks', frameworks) AS shipped
     FROM skills WHERE is_system`,
  )).rows.map((r) => [r.id as string, r.shipped]));
  await closeDb();

  // Node's seedRoles inserts `config.defaultTopic` / `systemPromptTemplate` and, on a later boot, sets an
  // undefined `defaultTopic` it cannot write. The Rust port assumes every built-in role has both; fail if not.
  const roles = listRegisteredRoles().filter((r) => r.source.kind === 'builtin').map(({ config }) => {
    if (typeof config.defaultTopic !== 'string' || typeof config.systemPromptTemplate !== 'string') {
      throw new Error(`built-in role ${config.role} has no defaultTopic or systemPromptTemplate`);
    }
    return {
      role: config.role,
      toolIds: config.toolIds,
      coreToolIds: config.coreToolIds,
      criticalRules: config.criticalRules,
      readOnly: config.readOnly,
      description: config.description,
      defaultTopic: config.defaultTopic,
      systemPromptTemplate: config.systemPromptTemplate,
    };
  });

  const presets = PRESET_TEMPLATES.map((p) => {
    const shippedHash = hashes.get(p.name);
    if (!shippedHash) throw new Error(`preset ${p.name} was not seeded`);
    return { ...p, shippedHash };
  });

  writeStable('seeds.json', {
    presets,
    skills: inserted.map((row) => ({ row, shipped: shipped.get(row.id as string) })),
    skillTopicAssignments: { defaults, retired: retiredAssignments() },
    roles,
    retiredToolIds: {
      ids: [...RETIRED_TOOL_IDS].sort(),
      // isRetiredToolId: the binding prefix, plus RETIRED_TOOL_NAME_RE = /^connector_/ (a prefix test too).
      prefixes: [RETIRED_CONNECTOR_BINDING_PREFIX, 'connector_'],
    },
  });
  report('seeds', { presets: presets.length, skills: inserted.length, assignments: defaults.length, roles: roles.length });
} finally {
  if (started) spawnSync('docker', ['rm', '-f', '-v', NAME], { stdio: 'ignore' });
}
process.exit(0);
