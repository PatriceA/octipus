/**
 * Node side of tests/data_parity.rs: runs the ops in argv[2] through the data
 * tool's own handlers (src/tools/data/index.ts) against DATABASE_URL and the
 * workspace at WORKSPACE_PATH, and prints one JSON array of answers.
 *
 *   data-peer.ts '<json ops>'
 *
 * Each op is `{ tool, args, ctx: { userId, workspaceId } }`. Handlers are
 * captured at registration, so a call runs BaseTool's required-parameter
 * check (copied: it is module-private) and the handler, without the
 * middleware (its parity is octipus-tools/tests/executor_parity.rs).
 * Answers: `{ result }` or `{ error }`.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { closeDb, initializeDb } from '@/db/postgres';
import type { AgentContext } from '@/core/types';
import { DataTool } from '@/tools/data';
import { initializeVault } from '@/security/vault';
import type { ToolExecutionOptions } from '@/tools/base-tool';

type Handler = { description: string; parameters: Record<string, unknown>; permissionAction: ToolExecutionOptions['permissionAction']; execute: (args: Record<string, unknown>, context: AgentContext) => Promise<unknown> };

class Probe extends DataTool {
  readonly handlers = new Map<string, Handler>();
  protected override registerTool(name: string, description: string, parameters: Record<string, unknown>, execute: Handler['execute'], options?: ToolExecutionOptions): void {
    this.handlers.set(name, { description, parameters, execute, permissionAction: options?.permissionAction });
  }
}

/** base-tool.ts `missingRequiredParams` (module-private there). */
function missingRequiredParams(parameters: Record<string, unknown>, args: Record<string, unknown>): string[] {
  const required = (parameters as { required?: unknown }).required;
  if (!Array.isArray(required)) return [];
  return required.filter((name): name is string => typeof name === 'string' && args?.[name] == null);
}

await initializeDb();
await initializeVault();
const probe = new Probe();
await probe.initialize();

const answers: unknown[] = [];
try {
  for (const op of JSON.parse(process.argv[2]) as Array<{ tool: string; args: Record<string, unknown>; ctx: { userId: string; workspaceId?: string | null } }>) {
    if (op.tool === '__metadata') {
      answers.push({ result: {
        id: probe.id,
        handlers: [...probe.handlers].map(([name, handler]) => ({ name, description: handler.description, parameters: handler.parameters, permissionAction: handler.permissionAction })),
        permissions: probe.getManifest().permissions.map(permission => ({ ...permission, dangerous: permission.dangerous ?? false })),
      } });
      continue;
    }
    const handler = probe.handlers.get(op.tool);
    if (!handler) {
      answers.push({ result: { error: `Tool 'data__${op.tool}' not found` } });
      continue;
    }
    const missing = missingRequiredParams(handler.parameters, op.args);
    if (missing.length > 0) {
      answers.push({ result: { error: `Missing required parameter${missing.length > 1 ? 's' : ''}: ${missing.join(', ')}` } });
      continue;
    }
    const context = { id: 'agent-1', userId: op.ctx.userId, sessionId: '', role: 'general', workspaceId: op.ctx.workspaceId ?? null, metadata: {} } as unknown as AgentContext;
    try {
      // Round-trip through JSON: what the executor sends the model.
      answers.push({ result: JSON.parse(JSON.stringify(await handler.execute(op.args, context))) });
    } catch (err) {
      answers.push({ error: err instanceof Error ? err.message : String(err) });
    }
  }
} finally {
  await closeDb();
}
// A large answer outgrows the pipe buffer: exit once it is written.
process.stdout.write(`${JSON.stringify(answers)}\n`, () => process.exit(0));
