/**
 * Node side of tests/approval_parity.rs. Deleted with src/ in phase 6.
 *
 *   approval-peer.ts ask < ops.json
 *     Each op `{ ctx, tool, args, answers }` runs the filesystem tool's
 *     registered `execute` for an attended caller; every prompt it raises
 *     (seen by its `permission_requested` audit row) is answered in turn
 *     through `PermissionManager.approve` / `deny`. Prints the answers.
 *   approval-peer.ts answer <requestId> <userId> approve|deny
 *     Answers one request the way Node's permission route does: used to
 *     resume a Rust waiter from another process.
 *   approval-peer.ts text < cases.json
 *     The untrusted envelope and spill functions on the given inputs.
 *
 * Answers as in executor-peer.ts: `{ result }`, `{ notExecuted }`,
 * `{ blocked }`, `{ recovery }`, `{ error }`.
 */
import { readFile } from 'node:fs/promises';
import { and, eq, notInArray } from 'drizzle-orm';
import { closeDb, getDb, initializeDb } from '@/db/postgres';
import { closeStorage, initializeStorage } from '@/db/storage';
import { auditLog } from '@/db/schema/audit';
import { RecoveryReviewRequiredError } from '@/core/action-recovery';
import { installRunLogHooks } from '@/core/run-log';
import { ToolNotExecutedError } from '@/core/tool-execution-error';
import { mcpEnvelope, previewFor, spillMcpResult, spillToolOutput } from '@/core/tool-output-spill';
import type { AgentContext } from '@/core/types';
import { ApprovalBlockedError } from '@/security/dispatch-authorization';
import { DEFAULT_PERMISSION_RULES, getPermissionRuleEngine } from '@/security/permission-rules';
import { getPermissionManager } from '@/security/permissions';
import { closeOpenEnvelope, sanitizeSource, spliceNotice, truncateKeepingEnvelope, wrapUntrusted } from '@/security/untrusted-envelope';
import { FilesystemTool } from '@/tools/filesystem';

type Ctx = { userId: string; sessionId?: string; workspaceId?: string | null };
type Op = { tool: string; args: Record<string, unknown>; ctx: Ctx; answers?: ('approve' | 'deny')[] };
/** One `text` case; each `fn` reads only its own fields. */
type Case = {
  fn: string; source: string; text: string; head: string; notice: string; tail: string; max: number; marker: string;
  path: string; limit: number; spill: { id: string; path: string } | { error: string }; id: string; ctx: Ctx; noContext?: boolean;
};

const context = (c: Ctx) => ({
  id: 'agent-1', userId: c.userId, sessionId: c.sessionId ?? '', workspaceId: c.workspaceId ?? null,
  space: null, trigger: 'user', role: 'general', root: false, attended: true, status: 'running', metadata: {},
}) as unknown as AgentContext;

/** The next prompt not in `seen`: its audit row is written after its waiter is installed. */
async function nextPrompt(seen: string[]): Promise<string> {
  for (let i = 0; i < 300; i++) {
    const [row] = await getDb().select({ id: auditLog.resourceId }).from(auditLog)
      .where(and(eq(auditLog.action, 'permission_requested'), seen.length ? notInArray(auditLog.resourceId, seen) : undefined))
      .limit(1);
    if (row?.id) return row.id;
    await new Promise((done) => setTimeout(done, 100));
  }
  throw new Error('no approval prompt within 30s');
}

const [mode, ...rest] = process.argv.slice(2);
/** The ops or cases, from stdin (too large for an argument). */
const input = async (): Promise<string> => {
  const chunks: Buffer[] = [];
  for await (const chunk of process.stdin) chunks.push(chunk as Buffer);
  return Buffer.concat(chunks).toString('utf8');
};
let out: unknown;
const usesDb = mode !== 'text';
if (usesDb) {
  await initializeDb();
  initializeStorage({ mode: 'external' });
}
try {
  if (mode === 'answer') {
    const [id, userId, answer] = rest;
    const pm = getPermissionManager();
    out = answer === 'approve' ? await pm.approve(id, userId) : await pm.deny(id, userId, 'not now');
  } else if (mode === 'text') {
    const results: unknown[] = [];
    for (const c of JSON.parse(await input()) as Case[]) {
      switch (c.fn) {
        case 'wrap': results.push(wrapUntrusted(c.source, c.text)); break;
        case 'sanitize': results.push(sanitizeSource(c.source)); break;
        case 'close': results.push(closeOpenEnvelope(c.text)); break;
        case 'splice': results.push(spliceNotice(c.head, c.notice, c.tail)); break;
        case 'truncate': results.push(truncateKeepingEnvelope(c.text, c.max, c.marker)); break;
        case 'preview': results.push(previewFor(c.text, c.path)); break;
        case 'mcpEnvelope': results.push(mcpEnvelope(c.text, c.limit, c.spill, c.source)); break;
        case 'spill': {
          const preview = await spillToolOutput(c.text, { toolCallId: c.id, context: context(c.ctx), threshold: 50_000, untrustedSource: c.source });
          results.push({ preview, file: preview === null ? null : await readFile(preview.match(/saved at (\S+) /)![1], 'utf8') });
          break;
        }
        case 'spillMcp': results.push(await spillMcpResult(c.text, { toolCallId: c.id, context: c.noContext ? undefined : context(c.ctx), limit: c.limit, untrustedSource: c.source })); break;
        default: throw new Error(`unknown fn ${c.fn}`);
      }
    }
    out = results;
  } else {
    getPermissionRuleEngine().load(DEFAULT_PERMISSION_RULES);
    installRunLogHooks();
    const tool = new FilesystemTool();
    await tool.initialize();
    const pm = getPermissionManager();
    const answers: unknown[] = [];
    const seen: string[] = [];
    for (const op of JSON.parse(await input()) as Op[]) {
      const run = tool.getTool(op.tool)!.execute(op.args, context(op.ctx)).then((result) => ({ result }), (err: unknown) => {
        const message = err instanceof Error ? err.message : String(err);
        return err instanceof ApprovalBlockedError ? { blocked: message }
          : err instanceof RecoveryReviewRequiredError ? { recovery: message }
          : err instanceof ToolNotExecutedError ? { notExecuted: message } : { error: message };
      });
      for (const answer of op.answers ?? []) {
        const id = await nextPrompt(seen);
        seen.push(id);
        if (answer === 'approve') await pm.approve(id, op.ctx.userId);
        else await pm.deny(id, op.ctx.userId, 'not now');
      }
      answers.push(await run);
    }
    await new Promise((done) => setTimeout(done, 500));
    out = answers;
  }
} finally {
  if (usesDb) {
    await closeStorage();
    await closeDb();
  }
}
// A pipe is written asynchronously: exit once the whole line is out.
process.stdout.write(`${JSON.stringify(out)}\n`, () => process.exit(0));
