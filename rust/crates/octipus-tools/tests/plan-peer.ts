/**
 * Node side of tests/plan_parity.rs: runs the ops in argv[2] through the
 * plan and task_state tools' own handlers (src/tools/plan/index.ts,
 * src/tools/task-state/index.ts) against DATABASE_URL and prints
 * `{ answers, schemas }` as one JSON line.
 *
 *   plan-peer.ts '<json ops>'
 *
 * Each op is `{ group, tool, args, ctx: { userId, sessionId?, pipelineId?,
 * nodeKey?, guest? } }`. As tests/profiles-peer.ts: BaseTool's required-
 * parameter check (copied, module-private) then the handler, without the
 * middleware. Answers: `{ result }` or `{ error }`. `schemas` holds each
 * handler's description and parameters.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { closeDb, initializeDb } from '@/db/postgres';
import type { AgentContext } from '@/core/types';
import { PlanTool } from '@/tools/plan';
import { TaskStateTool } from '@/tools/task-state';

type Handler = { description: string; parameters: Record<string, unknown>; execute: (args: Record<string, unknown>, context: AgentContext) => Promise<unknown> };
type Ctx = { userId: string; sessionId?: string; pipelineId?: string; nodeKey?: string; guest?: boolean };

function probe<T extends new () => { initialize(): Promise<void> }>(Base: T) {
  return class extends (Base as unknown as new () => { initialize(): Promise<void> }) {
    readonly handlers = new Map<string, Handler>();
    protected registerTool(name: string, description: string, parameters: Record<string, unknown>, execute: Handler['execute']): void {
      this.handlers.set(name, { description, parameters, execute });
    }
  };
}

/** base-tool.ts `missingRequiredParams` (module-private there). */
function missingRequiredParams(parameters: Record<string, unknown>, args: Record<string, unknown>): string[] {
  const required = (parameters as { required?: unknown }).required;
  if (!Array.isArray(required)) return [];
  return required.filter((name): name is string => typeof name === 'string' && args?.[name] == null);
}

await initializeDb();
const groups: Record<string, { handlers: Map<string, Handler> }> = {};
for (const [id, Base] of [['plan', PlanTool], ['task_state', TaskStateTool]] as const) {
  const tool = new (probe(Base as never))() as unknown as { handlers: Map<string, Handler>; initialize(): Promise<void> };
  await tool.initialize();
  groups[id] = tool;
}

const answers: unknown[] = [];
try {
  for (const op of JSON.parse(process.argv[2]) as Array<{ group: string; tool: string; args: Record<string, unknown>; ctx: Ctx }>) {
    const handler = groups[op.group].handlers.get(op.tool);
    if (!handler) {
      answers.push({ result: { error: `Tool '${op.group}__${op.tool}' not found` } });
      continue;
    }
    const missing = missingRequiredParams(handler.parameters, op.args);
    if (missing.length > 0) {
      answers.push({ result: { error: `Missing required parameter${missing.length > 1 ? 's' : ''}: ${missing.join(', ')}` } });
      continue;
    }
    const metadata: Record<string, unknown> = {};
    if (op.ctx.pipelineId !== undefined) metadata.pipelineId = op.ctx.pipelineId;
    if (op.ctx.nodeKey !== undefined) metadata.nodeKey = op.ctx.nodeKey;
    const context = {
      id: 'agent-1', userId: op.ctx.userId, sessionId: op.ctx.sessionId ?? '', role: 'general', workspaceId: null, metadata,
      ...(op.ctx.guest ? { space: { scope: { folders: [] } } } : {}),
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
const schemas = Object.fromEntries(Object.entries(groups).map(([id, g]) =>
  [id, Object.fromEntries([...g.handlers].map(([name, h]) => [name, { description: h.description, parameters: h.parameters }]))]));
console.log(JSON.stringify({ answers, schemas }));
// Exit once stdout has drained: under load a pipe holds as little as 8 KiB.
process.stdout.write('', () => process.exit(0));
