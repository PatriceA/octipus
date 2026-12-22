/**
 * Node side of tests/notes_tool_parity.rs: runs the ops in argv[2] through
 * the notes tool's own handlers (src/tools/notes/index.ts) against
 * DATABASE_URL and prints one JSON array of answers.
 *
 *   notes-tool-peer.ts '<json ops>'
 *
 * Each op is `{ tool, args, ctx: { userId, workspaceId, role, root } }`.
 * Handlers are captured at registration, so a call runs BaseTool's
 * required-parameter check (copied: it is module-private) and the handler,
 * without the middleware (its parity is octipus-tools' executor_parity.rs).
 * Answers: `{ result }` or `{ error }`.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { closeDb, initializeDb } from '@/db/postgres';
import type { AgentContext } from '@/core/types';
import { NotesTool } from '@/tools/notes';

type Handler = { parameters: Record<string, unknown>; execute: (args: Record<string, unknown>, context: AgentContext) => Promise<unknown> };
type Ctx = { userId: string; workspaceId: string | null; role: string; root: boolean };

class Probe extends NotesTool {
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
  for (const op of JSON.parse(process.argv[2]) as Array<{ tool: string; args: Record<string, unknown>; ctx: Ctx }>) {
    const handler = probe.handlers.get(op.tool);
    if (!handler) {
      answers.push({ result: { error: `Tool 'notes__${op.tool}' not found` } });
      continue;
    }
    const missing = missingRequiredParams(handler.parameters, op.args);
    if (missing.length > 0) {
      answers.push({ result: { error: `Missing required parameter${missing.length > 1 ? 's' : ''}: ${missing.join(', ')}` } });
      continue;
    }
    const context = {
      id: 'agent-1', userId: op.ctx.userId, sessionId: '', role: op.ctx.role, root: op.ctx.root,
      workspaceId: op.ctx.workspaceId, metadata: {},
      // `context.space` (only its presence is read by the calls compared).
      ...((op.ctx as { space?: boolean }).space ? { space: { workspaceId: op.ctx.workspaceId } } : {}),
    } as unknown as AgentContext;
    try {
      // Round-trip through JSON: Dates become what the executor sends the model.
      answers.push({ result: JSON.parse(JSON.stringify(await handler.execute(op.args, context))) });
    } catch (err) {
      answers.push({ error: err instanceof Error ? err.message : String(err) });
    }
  }
} finally {
  await closeDb();
}
process.stdout.write(`${JSON.stringify(answers)}\n`, () => process.exit(0));
