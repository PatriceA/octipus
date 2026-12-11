/**
 * Node side of tests/scorer_host_parity.rs: answers the ops in argv[2] with
 * the real scorer module (src/core/swarm/scorers.ts) — `parseScorers`,
 * `commandScorerShapeError`, `requoteSplitPath`, `scorerEnvironmentError`
 * and `runScorers` for `file_exists` / `command_exit_zero` with the real
 * permission check, flow guard and approval route against DATABASE_URL —
 * and prints one JSON array of answers.
 *
 *   scorer-host-peer.ts <ops.json>
 *
 * Ops: `{ parse }` / `{ parseAbsent }`, `{ shape }`, `{ requote: [command,
 * cwd] }`, `{ env: { scorers, cwd, beforeSpawn } }`, `{ gate: { scorers,
 * ctx, cancelAfterMs?, deadlineMs? } }`.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readFileSync } from 'node:fs';
import { closeDb, initializeDb } from '@/db/postgres';
import { closeStorage, initializeStorage } from '@/db/storage';
import { commandScorerShapeError, parseScorers, requoteSplitPath, runScorers, scorerEnvironmentError, type Scorer, type ScorerContext } from '@/core/swarm/scorers';
import { DEFAULT_PERMISSION_RULES, getPermissionRuleEngine } from '@/security/permission-rules';

type Gate = { scorers: Scorer[]; ctx: ScorerContext; cancelAfterMs?: number; deadlineMs?: number };
type Op = {
  parse?: unknown; parseAbsent?: true; shape?: string; requote?: [string, string];
  env?: { scorers: Scorer[]; cwd: string; beforeSpawn?: boolean }; gate?: Gate;
};

await initializeDb();
initializeStorage({ mode: 'external' });
getPermissionRuleEngine().load(DEFAULT_PERMISSION_RULES);

const answers: unknown[] = [];
try {
  for (const op of JSON.parse(readFileSync(process.argv[2], 'utf8')) as Op[]) {
    if (op.parseAbsent) answers.push(parseScorers(undefined));
    else if ('parse' in op) answers.push(parseScorers(op.parse));
    else if (op.shape !== undefined) answers.push(commandScorerShapeError(op.shape));
    else if (op.requote) answers.push(requoteSplitPath(...op.requote));
    else if (op.env) answers.push(await scorerEnvironmentError(op.env.scorers, op.env.cwd, { beforeSpawn: op.env.beforeSpawn }));
    else if (op.gate) {
      const g = op.gate;
      const abort = new AbortController();
      if (g.cancelAfterMs === 0) abort.abort();
      else if (g.cancelAfterMs !== undefined) setTimeout(() => abort.abort(), g.cancelAfterMs);
      const outcome = await runScorers(g.scorers, { output: 'done', notes: '' }, {
        role: 'general', ...g.ctx, signal: abort.signal,
        ...(g.deadlineMs !== undefined ? { deadline: Date.now() + g.deadlineMs } : {}),
      });
      answers.push(JSON.parse(JSON.stringify(outcome)));
    } else answers.push({ error: 'unknown op' });
  }
} finally {
  await closeStorage();
  await closeDb();
}
console.log(JSON.stringify(answers));
// Exit once stdout has drained: under load a pipe holds as little as 8 KiB.
process.stdout.write('', () => process.exit(0));
