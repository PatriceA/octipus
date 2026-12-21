/**
 * Plan §6 layer 3: the model-free decision sets (`eval/decisions/`) against
 * the backend under test, byte-compared with the committed baselines in
 * `eval/results/decisions/`.
 *
 *  - `BACKEND=node` (default) runs the production command,
 *    `npm run eval:decisions -- --json`, at the repository root (its own
 *    embedded database, Node migrations) and requires exit 0.
 *  - `BACKEND=rust` starts a throwaway Postgres (db.ts), migrates it with the
 *    Rust binary (`octipus migrate`), seeds each case's conversation, and
 *    decides it with the native check (`octipus_memory::companion_basis`, run
 *    through the `companion_basis` example binary). Node's
 *    `verifyCompanionBasis` is not called.
 *
 * Exit 0 only if every report equals its baseline byte for byte (the reports
 * carry no timestamps) and the eval's own pass rule holds.
 */
import { execFileSync, spawnSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { existsSync, readdirSync, readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import type { BasisCheck, DecisionReport } from '../node-reference/src/eval/decisions.ts';
import { startDatabase } from './db.ts';
import { NODE_REF } from './node-reference.ts';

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
  // This process's tsx exports `--tsconfig tsconfig.json` as TSX_TSCONFIG_PATH; the reference uses its own.
  const { TSX_TSCONFIG_PATH: _, ...env } = process.env;
  const run = spawnSync('npm', ['run', '--silent', 'eval:decisions', '--', '--json'], { cwd: NODE_REF, env, encoding: 'utf8', maxBuffer: 1 << 26 });
  if (run.status !== 0) throw new Error(`npm run eval:decisions exited ${run.status}\n${run.stderr}${run.stdout}`);
  return JSON.parse(run.stdout) as DecisionReport[];
}

/**
 * The native check: one `companion_basis` run per case against `url`. Only
 * `{"actual":"allow"}` or `{"actual":"refuse","reason":<string>}` is a
 * verdict; anything else (malformed output, a crash, a timeout) throws, so the
 * case is graded `error` and never counted as a correct refusal.
 */
export function rustBasisCheck(exe: string, url: string, timeoutMs = 60_000): BasisCheck {
  return async (basis, context, goal, opts) => {
    const run = spawnSync(exe, [], {
      input: JSON.stringify({ basis, ...context, goal, thisTurn: opts.thisTurn }),
      env: { PATH: process.env.PATH ?? '', DATABASE_URL: url }, encoding: 'utf8', timeout: timeoutMs, killSignal: 'SIGKILL',
    });
    const where = `companion_basis (${exe})`;
    if (run.error) throw new Error(`${where} failed after ${timeoutMs} ms limit: ${run.error.message}; stderr: ${run.stderr ?? ''}`);
    if (run.status !== 0) throw new Error(`${where} exited ${run.status} (signal ${run.signal ?? 'none'}): ${run.stderr}`);
    let out: unknown;
    try {
      out = JSON.parse(run.stdout);
    } catch {
      throw new Error(`${where} wrote no JSON verdict: ${JSON.stringify(run.stdout)}`);
    }
    const { actual, reason } = (out ?? {}) as { actual?: unknown; reason?: unknown };
    if (actual === 'allow') return {};
    if (actual === 'refuse' && typeof reason === 'string') return { refused: reason };
    throw new Error(`${where} wrote an invalid verdict: ${JSON.stringify(run.stdout)}`);
  };
}

async function runRust(): Promise<DecisionReport[]> {
  const bin = join(REPO, 'rust/target/release/octipus');
  if (!existsSync(bin)) throw new Error(`${bin} missing; run: cargo build --release --bin octipus (in rust/)`);
  // Built here so a stale check is never graded; a no-op when up to date.
  execFileSync('cargo', ['build', '--release', '-p', 'octipus-memory', '--example', 'companion_basis'], { cwd: join(REPO, 'rust'), stdio: 'inherit' });
  const exe = join(REPO, 'rust/target/release/examples/companion_basis');
  const db = await startDatabase(`octipus-decisions-rust-${process.pid}`);
  try {
    execFileSync(bin, ['migrate'], { cwd: REPO, env: { PATH: process.env.PATH ?? '', DATABASE_URL: db.url, LOG_LEVEL: 'warn' }, stdio: ['ignore', 'inherit', 'inherit'] });
    Object.assign(process.env, {
      STORAGE_MODE: 'external', DATABASE_URL: db.url, SKIP_MIGRATIONS: 'true', LOG_LEVEL: 'error',
      MASTER_KEY: `decisions-master-${randomUUID()}`, JWT_SECRET: `decisions-jwt-${randomUUID()}`, SESSION_SECRET: `decisions-session-${randomUUID()}`,
    });
    const decisions = await import('../node-reference/src/eval/decisions.ts');
    const { initializeDb, getDb, closeDb } = await import('../node-reference/src/db/postgres.ts');
    const { users } = await import('../node-reference/src/db/schema/users.ts');
    await initializeDb();
    try {
      const userId = randomUUID();
      const check = rustBasisCheck(exe, db.url);
      await getDb().insert(users).values({ id: userId, username: `decisions-${userId.slice(0, 8)}` });
      const reports: DecisionReport[] = [];
      for (const file of readdirSync(SETS).filter((f) => /\.ya?ml$/.test(f)).sort()) {
        const text = readFileSync(join(SETS, file), 'utf8');
        const set = decisions.parseDecisionSet(text);
        const report = decisions.decisionReport(set, decisions.decisionSetFingerprint(text), await decisions.runDecisionSet(set, userId, check));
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
