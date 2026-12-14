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
 * ctx, cancelAfterMs?, deadlineMs? } }` (`ctx.channel`: the run's entry
 * channel, bound with `runWithContext`), `{ sql }` (run before the next
 * op) and `{ observe: { sessionId, toolId, action, args } }` (`observeFlow`,
 * the live in-memory label a call of the child's turn gained).
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readFileSync } from 'node:fs';
import { closeDb, executeRaw, initializeDb } from '@/db/postgres';
import { runWithContext } from '@/core/run-context';
import { observeFlow } from '@/security/flow-guard';
import { closeStorage, initializeStorage } from '@/db/storage';
import { commandScorerShapeError, parseScorers, requoteSplitPath, runScorers, scorerEnvironmentError, type Scorer, type ScorerContext } from '@/core/swarm/scorers';
import { DEFAULT_PERMISSION_RULES, getPermissionRuleEngine } from '@/security/permission-rules';

type Gate = { scorers: Scorer[]; ctx: ScorerContext & { channel?: string }; cancelAfterMs?: number; deadlineMs?: number };
type Op = {
  parse?: unknown; parseAbsent?: true; shape?: string; requote?: [string, string];
  env?: { scorers: Scorer[]; cwd: string; beforeSpawn?: boolean }; gate?: Gate;
  sql?: string; observe?: { sessionId: string; toolId: string; action: string; args?: Record<string, unknown> };
};

await initializeDb();
initializeStorage({ mode: 'external' });
getPermissionRuleEngine().load(DEFAULT_PERMISSION_RULES);

const answers: unknown[] = [];
try {
  for (const op of JSON.parse(readFileSync(process.argv[2], 'utf8')) as Op[]) {
    if (op.sql !== undefined) { await executeRaw(op.sql); answers.push(null); }
    else if (op.observe) {
      const { sessionId, ...call } = op.observe;
      observeFlow(sessionId, call);
      answers.push(null);
    } else if (op.parseAbsent) answers.push(parseScorers(undefined));
    else if ('parse' in op) answers.push(parseScorers(op.parse));
    else if (op.shape !== undefined) answers.push(commandScorerShapeError(op.shape));
    else if (op.requote) answers.push(requoteSplitPath(...op.requote));
    else if (op.env) answers.push(await scorerEnvironmentError(op.env.scorers, op.env.cwd, { beforeSpawn: op.env.beforeSpawn }));
    else if (op.gate) {
      const g = op.gate;
      const abort = new AbortController();
      if (g.cancelAfterMs === 0) abort.abort();
      else if (g.cancelAfterMs !== undefined) setTimeout(() => abort.abort(), g.cancelAfterMs);
      const { channel, ...ctx } = g.ctx;
      const run = () => runScorers(g.scorers, { output: 'done', notes: '' }, {
        role: 'general', ...ctx, signal: abort.signal,
        ...(g.deadlineMs !== undefined ? { deadline: Date.now() + g.deadlineMs } : {}),
      });
      const outcome = await (channel ? runWithContext({ runId: 'run_scorer-peer', channel }, run) : run());
      answers.push(JSON.parse(JSON.stringify(outcome)));
    } else answers.push({ error: 'unknown op' });
  }
} finally {
  await closeStorage();
  await closeDb();
}
process.stdout.write(`${JSON.stringify(answers)}\n`, () => process.exit(0));
