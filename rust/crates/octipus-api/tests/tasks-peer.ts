/**
 * Node side of tests/tasks_parity.rs: runs the ops in argv[2] through the
 * tasks tool's own handlers (src/tools/tasks/index.ts) against DATABASE_URL
 * and prints one JSON array of answers.
 *
 *   tasks-peer.ts '<json ops>'
 *
 * Each op is `{ tool, args, ctx: { userId, agentId?, sessionId?, role?,
 * metadata?, workspaceId?, space? } }` (`space`: `context.space` of a turn in a
 * shared space); the tool `__schemas` answers every handler's parameter
 * schema by name. Handlers are captured at registration, so a call runs
 * BaseTool's required-parameter check (copied: it is module-private) and the
 * handler, without the middleware. Wakeups are awaited after each call
 * (`flushWakeups`), so the database is settled before the next one.
 * Answers: `{ result }` or `{ error }`.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { flushWakeups } from '@/core/tasks/wakeups';
import type { AgentContext } from '@/core/types';
import { closeDb, initializeDb } from '@/db/postgres';
import { TasksTool } from '@/tools/tasks';

type Handler = { parameters: Record<string, unknown>; execute: (args: Record<string, unknown>, context: AgentContext) => Promise<unknown> };
type Op = { tool: string; args: Record<string, unknown>; ctx: { userId: string; agentId?: string; sessionId?: string; role?: string; metadata?: Record<string, unknown>; workspaceId?: string; space?: { workspaceId: string; role: string; scope?: unknown } } };

class Probe extends TasksTool {
  readonly handlers = new Map<string, Handler>();
  protected override registerTool(name: string, _description: string, parameters: Record<string, unknown>, execute: Handler['execute']): void {
    this.handlers.set(name, { parameters, execute });
  }
}

/** base-tool.ts `missingRequiredParams` (module-private there). */
function missingRequiredParams(parameters: Record<string, unknown>, args: Record<string, unknown>): string[] {
  const required = (parameters as { required?: unknown }).required;
  if (!Array.isArray(required)) return [];
  return required.filter((name): name is string => typeof name === 'string' && args?.[name] == null);
}

await initializeDb();
const probe = new Probe();
await probe.initialize();

const answers: unknown[] = [];
try {
  for (const op of JSON.parse(process.argv[2]) as Op[]) {
    if (op.tool === '__schemas') {
      answers.push({ result: Object.fromEntries([...probe.handlers].map(([name, h]) => [name, h.parameters])) });
      continue;
    }
    const handler = probe.handlers.get(op.tool);
    if (!handler) {
      answers.push({ result: { error: `Tool 'tasks__${op.tool}' not found` } });
      continue;
    }
    const missing = missingRequiredParams(handler.parameters, op.args);
    if (missing.length > 0) {
      answers.push({ result: { error: `Missing required parameter${missing.length > 1 ? 's' : ''}: ${missing.join(', ')}` } });
      continue;
    }
    const context = {
      id: op.ctx.agentId ?? 'agent-1',
      userId: op.ctx.userId,
      sessionId: op.ctx.sessionId ?? '',
      role: op.ctx.role ?? 'general',
      workspaceId: op.ctx.workspaceId ?? null,
      ...(op.ctx.space ? { space: op.ctx.space } : {}),
      metadata: op.ctx.metadata ?? {},
    } as unknown as AgentContext;
    try {
      // Round-trip through JSON: Dates become what the executor sends the model.
      answers.push({ result: JSON.parse(JSON.stringify(await handler.execute(op.args, context))) });
    } catch (err) {
      answers.push({ error: err instanceof Error ? err.message : String(err) });
    }
    await flushWakeups();
  }
} finally {
  await closeDb();
}
// A piped stdout write is async: wait for it before process.exit truncates it.
await new Promise((resolve) => process.stdout.write(`${JSON.stringify(answers)}\n`, resolve));
process.exit(0);
