/**
 * Node side of tests/filesystem_parity.rs: runs the ops in argv[2] through
 * the filesystem tool's own handlers (src/tools/filesystem/index.ts) and
 * prints one JSON array of answers.
 *
 *   filesystem-peer.ts '<json ops>'
 *
 * Each op is `{ tool, args, ctx }`. The handlers are captured where
 * FilesystemTool registers them, so the call runs the BaseTool required-
 * parameter check (copied below: it is module-private) and then the handler,
 * without the permission/approval/audit middleware (it needs a database and
 * is ported separately). Answers: `{ result }`, `{ notExecuted }` for a
 * ToolNotExecutedError, `{ error }` for anything else.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { ToolNotExecutedError } from '@/core/tool-execution-error';
import type { AgentContext } from '@/core/types';
import { FilesystemTool } from '@/tools/filesystem';

type Handler = { parameters: Record<string, unknown>; execute: (args: Record<string, unknown>, context: AgentContext) => Promise<unknown> };

class Probe extends FilesystemTool {
  readonly handlers = new Map<string, Handler>();
  protected override registerTool(_name: string, _description: string, parameters: Record<string, unknown>, execute: Handler['execute']): void {
    this.handlers.set(_name, { parameters, execute });
  }
}

/** base-tool.ts `missingRequiredParams` (module-private there). */
function missingRequiredParams(parameters: Record<string, unknown>, args: Record<string, unknown>): string[] {
  const required = (parameters as { required?: unknown }).required;
  if (!Array.isArray(required)) return [];
  return required.filter((name): name is string => typeof name === 'string' && args?.[name] == null);
}

const probe = new Probe();
await probe.initialize();

const answers: unknown[] = [];
for (const op of JSON.parse(process.argv[2]) as Array<{ tool: string; args: Record<string, unknown>; ctx: Record<string, unknown> }>) {
  const handler = probe.handlers.get(op.tool);
  if (!handler) {
    answers.push({ error: `no handler ${op.tool}` });
    continue;
  }
  const context = {
    id: 'agent-1',
    userId: op.ctx.userId,
    sessionId: op.ctx.sessionId ?? '',
    topic: op.ctx.topic,
    role: op.ctx.role ?? 'general',
    workspaceId: null,
    metadata: op.ctx.projectPath ? { projectPath: op.ctx.projectPath } : {},
  } as unknown as AgentContext;
  const missing = missingRequiredParams(handler.parameters, op.args);
  if (missing.length > 0) {
    answers.push({ result: { error: `Missing required parameter${missing.length > 1 ? 's' : ''}: ${missing.join(', ')}` } });
    continue;
  }
  try {
    answers.push({ result: await handler.execute(op.args, context) });
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    answers.push(err instanceof ToolNotExecutedError ? { notExecuted: message } : { error: message });
  }
}
console.log(JSON.stringify(answers));
