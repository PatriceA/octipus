/**
 * Node side of tests/mail_db_parity.rs: runs the ops in MAIL_OPS through
 * MailTool's own handlers (src/tools/mail/index.ts) against DATABASE_URL and
 * writes one JSON array of answers to MAIL_OUT.
 *
 *   DATABASE_URL=… MAIL_OPS=<file> MAIL_OUT=<file> MAIL_CHANNEL=<account id> \
 *     npx vitest run -c rust/crates/octipus-tools/tests/mail-db.vitest.config.ts
 *
 * All real: the scoped mail repository (`reposFor`, personal or space),
 * `finishSend`, the vault's system secrets (MASTER_KEY), `readLevel` with the
 * session level written through to `sessions.protection_level`, and
 * `emailChannel.accountId` set through the config. Only
 * `isModuleOn('protection')` is pinned on. SMTP and IMAP are
 * tests/fake-mail.py. Each answer is `{ action, result | notExecuted | error }`.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readFileSync, writeFileSync } from 'node:fs';
import { test, vi } from 'vitest';

vi.mock('../../../../src/core/modules/registry', async (original) => ({
  ...(await original<object>()),
  isModuleOn: (id: string) => id === 'protection',
}));

type Op = { tool: string; args: Record<string, unknown>; user: string; session: string; workspace: string | null; space?: { workspaceId: string; role: string } };

test('mail db peer', async () => {
  const { initializeDb, closeDb } = await import('../../../../src/db/postgres');
  const { getConfig, refreshConfigKey } = await import('../../../../src/config');
  const { BaseTool } = await import('../../../../src/tools/base-tool');
  const { ToolNotExecutedError } = await import('../../../../src/core/tool-execution-error');
  const { MailTool } = await import('../../../../src/tools/mail');
  const { initializeVault } = await import('../../../../src/security/vault');

  type Execute = (args: Record<string, unknown>, context: unknown) => Promise<unknown>;
  const handlers = new Map<string, { parameters: Record<string, unknown>; execute: Execute; action?: string }>();
  (BaseTool.prototype as unknown as { registerTool: unknown }).registerTool = function (name: string, _d: string, parameters: Record<string, unknown>, execute: Execute, options?: { permissionAction?: string }) {
    handlers.set(name, { parameters, execute, action: options?.permissionAction });
  };
  getConfig();
  refreshConfigKey('emailChannel.accountId', ` ${process.env.MAIL_CHANNEL} `);
  await initializeDb();
  await initializeVault();
  await new MailTool().initialize();

  const answers: unknown[] = [];
  const ops = JSON.parse(readFileSync(process.env.MAIL_OPS as string, 'utf8')) as Op[];
  try {
    for (const op of ops) {
      const h = handlers.get(op.tool);
      if (!h) throw new Error(`no handler ${op.tool}`);
      const missing = (h.parameters.required as string[]).filter((n) => op.args[n] == null);
      if (missing.length) {
        answers.push({ action: h.action, result: { error: `Missing required parameter${missing.length > 1 ? 's' : ''}: ${missing.join(', ')}` } });
        continue;
      }
      const context = { id: 'agent-1', userId: op.user, sessionId: op.session, workspaceId: op.workspace, role: 'general', metadata: {}, ...(op.space ? { space: op.space } : {}) };
      const answer: Record<string, unknown> = { action: h.action };
      try {
        answer.result = await h.execute(op.args, context);
      } catch (err) {
        const message = err instanceof Error ? err.message : String(err);
        if (err instanceof ToolNotExecutedError) answer.notExecuted = message; else answer.error = message;
      }
      answers.push(JSON.parse(JSON.stringify(answer)));
    }
    // ponytail: the Sent copies (`void appendToSent`) and the level write-through have no handle to await; a pause lets them land.
    await new Promise((resolve) => setTimeout(resolve, 1_500));
  } finally {
    await closeDb();
  }
  writeFileSync(process.env.MAIL_OUT as string, JSON.stringify(answers));
}, 120_000);
