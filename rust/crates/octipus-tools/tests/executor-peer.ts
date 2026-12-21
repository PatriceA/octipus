/**
 * Node side of tests/executor_parity.rs: runs the ops in argv[2] through
 * the filesystem tool's registered `execute` — BaseTool's credential and
 * parameter checks, then `executeWithMiddleware` (permission check, approval
 * route, audit row, action recovery, the run-log `tool:after` hook) against
 * DATABASE_URL — and prints one JSON array of answers.
 *
 *   executor-peer.ts '<json ops>'
 *
 * Op: `{ tool, args, ctx }` or `{ spill, id, ctx }`. Answers: `{ result }`,
 * `{ notExecuted }` (ToolNotExecutedError), `{ blocked }`
 * (ApprovalBlockedError), `{ recovery }` (RecoveryReviewRequiredError),
 * `{ error }` (anything else), `{ spill }` (spillToolOutput's preview).
 *
 * The rule engine is loaded with the defaults, as `initPermissionRules`
 * does when `permissions.rules` is unset. Deleted with src/ in phase 6.
 */
import { closeDb, initializeDb } from '@/db/postgres';
import { closeStorage, initializeStorage } from '@/db/storage';
import { RecoveryReviewRequiredError } from '@/core/action-recovery';
import { installRunLogHooks } from '@/core/run-log';
import { ToolNotExecutedError } from '@/core/tool-execution-error';
import { spillToolOutput } from '@/core/tool-output-spill';
import type { AgentContext } from '@/core/types';
import { ApprovalBlockedError } from '@/security/dispatch-authorization';
import { DEFAULT_PERMISSION_RULES, getPermissionRuleEngine } from '@/security/permission-rules';
import { FilesystemTool } from '@/tools/filesystem';

type Ctx = { userId: string; sessionId?: string; workspaceId?: string | null };
type Op = { tool?: string; args?: Record<string, unknown>; spill?: string; id?: string; ctx: Ctx };

await initializeDb();
initializeStorage({ mode: 'external' });
getPermissionRuleEngine().load(DEFAULT_PERMISSION_RULES);
installRunLogHooks();
const tool = new FilesystemTool();
await tool.initialize();

const context = (c: Ctx) => ({
  id: 'agent-1', userId: c.userId, sessionId: c.sessionId ?? '', workspaceId: c.workspaceId ?? null,
  space: null, trigger: 'user', role: 'general', root: false, attended: false, status: 'running', metadata: {},
}) as unknown as AgentContext;

const answers: unknown[] = [];
try {
  for (const op of JSON.parse(process.argv[2]) as Op[]) {
    if (op.spill !== undefined) {
      answers.push({ spill: await spillToolOutput(op.spill, { toolCallId: op.id ?? '', context: context(op.ctx), threshold: 50_000 }) });
      continue;
    }
    const handler = tool.getTool(op.tool ?? '');
    if (!handler) {
      answers.push({ result: { error: `Tool 'filesystem__${op.tool}' not found` } });
      continue;
    }
    try {
      answers.push({ result: await handler.execute(op.args ?? {}, context(op.ctx)) });
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      answers.push(err instanceof ApprovalBlockedError ? { blocked: message }
        : err instanceof RecoveryReviewRequiredError ? { recovery: message }
        : err instanceof ToolNotExecutedError ? { notExecuted: message } : { error: message });
    }
  }
  // The run log writes fire-and-forget; let them land before the pool closes.
  await new Promise((done) => setTimeout(done, 500));
} finally {
  await closeStorage();
  await closeDb();
}
// A piped stdout write is async: wait for it before process.exit truncates it.
await new Promise((resolve) => process.stdout.write(`${JSON.stringify(answers)}\n`, resolve));
process.exit(0);
