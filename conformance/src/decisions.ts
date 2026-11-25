/**
 * Plan §6 layer 3: the model-free decision sets (`eval/decisions/`) against
 * the backend under test, byte-compared with the committed baselines in
 * `eval/results/decisions/`.
 *
 *  - `BACKEND=node` (default) runs the production command,
 *    `npm run eval:decisions -- --json`, at the repository root (its own
 *    embedded database, Node migrations) and requires exit 0.
 *  - `BACKEND=rust` starts a throwaway Postgres (db.ts), migrates it with the
 *    Rust binary (`octipus migrate`), and runs every set through the same
 *    production check against that database.
 *
 * ponytail: the Companion basis check (`src/core/companion/basis.ts`) is not
 * native yet, so the Rust target proves that the Rust-migrated schema yields
 * the same decisions; when Companion goes native (Phase 3), run the sets
 * through the native check here instead.
 *
 * Exit 0 only if every report equals its baseline byte for byte (the reports
 * carry no timestamps) and the eval's own pass rule holds.
 */
import { execFileSync, spawnSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { existsSync, readdirSync, readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import type { DecisionReport } from '../../src/eval/decisions.ts';
import { startDatabase } from './db.ts';

const REPO = resolve(import.meta.dirname, '../..');
const SETS = join(REPO, 'eval/decisions');
const BASELINES = join(REPO, 'eval/results/decisions');
const backend = process.env.BACKEND ?? 'node';

const render = (report: DecisionReport) => `${JSON.stringify(report, null, 2)}\n`;

/**
 * Sets that break the committed inventory: a baseline with no report, a report
 * with no baseline, a set reported twice, or a report that differs from its
 * baseline. Empty means every baseline was reproduced exactly once.
 */
export function diffBaselines(reports: DecisionReport[], dir = BASELINES): string[] {
  const suffix = '.baseline.json';
  const bad = new Set(readdirSync(dir).filter((f) => f.endsWith(suffix)).map((f) => f.slice(0, -suffix.length))
    .filter((set) => !reports.some((r) => r.set === set)));
  const seen = new Set<string>();
  for (const r of reports) {
    const path = join(dir, `${r.set}${suffix}`);
    if (seen.has(r.set) || !existsSync(path) || readFileSync(path, 'utf8') !== render(r)) bad.add(r.set);
    seen.add(r.set);
  }
  return [...bad].sort();
}

function runNode(): DecisionReport[] {
  // This process's tsx exports `--tsconfig ../tsconfig.json` as TSX_TSCONFIG_PATH; relative to the root it misses.
  const { TSX_TSCONFIG_PATH: _, ...env } = process.env;
  const run = spawnSync('npm', ['run', '--silent', 'eval:decisions', '--', '--json'], { cwd: REPO, env, encoding: 'utf8', maxBuffer: 1 << 26 });
  if (run.status !== 0) throw new Error(`npm run eval:decisions exited ${run.status}\n${run.stderr}${run.stdout}`);
  return JSON.parse(run.stdout) as DecisionReport[];
}

async function runRust(): Promise<DecisionReport[]> {
  const bin = join(REPO, 'rust/target/release/octipus');
  if (!existsSync(bin)) throw new Error(`${bin} missing; run: cargo build --release --bin octipus (in rust/)`);
  const db = await startDatabase(`octipus-decisions-rust-${process.pid}`);
  try {
    execFileSync(bin, ['migrate'], { cwd: REPO, env: { PATH: process.env.PATH ?? '', DATABASE_URL: db.url, LOG_LEVEL: 'warn' }, stdio: ['ignore', 'inherit', 'inherit'] });
    Object.assign(process.env, {
      STORAGE_MODE: 'external', DATABASE_URL: db.url, SKIP_MIGRATIONS: 'true', LOG_LEVEL: 'error',
      MASTER_KEY: `decisions-master-${randomUUID()}`, JWT_SECRET: `decisions-jwt-${randomUUID()}`, SESSION_SECRET: `decisions-session-${randomUUID()}`,
    });
    const decisions = await import('../../src/eval/decisions.ts');
    const { initializeDb, getDb, closeDb } = await import('../../src/db/postgres.ts');
    const { users } = await import('../../src/db/schema/users.ts');
    await initializeDb();
    try {
      const userId = randomUUID();
      await getDb().insert(users).values({ id: userId, username: `decisions-${userId.slice(0, 8)}` });
      const reports: DecisionReport[] = [];
      for (const file of readdirSync(SETS).filter((f) => /\.ya?ml$/.test(f)).sort()) {
        const text = readFileSync(join(SETS, file), 'utf8');
        const set = decisions.parseDecisionSet(text);
        const report = decisions.decisionReport(set, decisions.decisionSetFingerprint(text), await decisions.runDecisionSet(set, userId));
        if (decisions.decisionsFail(report.summary)) throw new Error(`decision set ${set.name} fails its own rule: ${JSON.stringify(report.summary)}`);
        reports.push(report);
      }
      return reports;
    } finally {
      await closeDb();
    }
  } finally {
    db.stop();
  }
}

async function main(): Promise<number> {
  if (backend !== 'node' && backend !== 'rust') throw new Error(`BACKEND must be node or rust, not ${backend}`);
  const reports = backend === 'node' ? runNode() : await runRust();
  const diff = diffBaselines(reports);
  for (const r of reports) console.log(`${backend}: ${r.set} ${r.summary.correct}/${r.summary.cases} correct, ${diff.includes(r.set) ? 'DIFFERS from baseline' : 'equals baseline'}`);
  for (const set of diff) if (!reports.some((r) => r.set === set)) console.log(`${backend}: ${set} MISSING report for committed baseline`);
  return diff.length || !reports.length ? 1 : 0;
}

if (import.meta.main) {
  main().then((code) => process.exit(code), (err: unknown) => {
    console.error('decisions:', err instanceof Error ? err.message : err);
    process.exit(2);
  });
}
