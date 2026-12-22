/**
 * Node side of tests/docker_parity.rs: runs the ops in argv[2] through the
 * docker tool's own handlers (src/tools/docker/index.ts with its Compose
 * policy) and prints one JSON array of answers. `docker` is whatever the
 * caller's PATH finds (the test's fake); `DATABASE_URL` is the test's
 * database (Compose project reservations).
 *
 *   docker-peer.ts '<json ops>'
 *
 * The handlers are captured by replacing BaseTool.prototype.registerTool
 * before the tool initialises, so a call runs the BaseTool required-parameter
 * check (copied: it is module-private) and the handler inside
 * `withExecutionEnvironment(context)`, as BaseTool's execute does, without
 * the middleware. Each op is `{ tool, args, ctx?, isolation?, env? }`:
 * `isolation` sets `security.dockerIsolation` to `enforce`, `env` configures
 * one host execution environment of user `ctx.userId` over the op's
 * `projectPath` (`{ authority, hostServices }`). Answers: `{ action, result }`,
 * `{ action, notExecuted }` for a ToolNotExecutedError, `{ action, error }`
 * for anything else. Op `{ tool: '#manifest' }` answers the handlers' names,
 * descriptions, schemas and permission actions.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { getConfig } from '@/config';
import { ToolNotExecutedError } from '@/core/tool-execution-error';
import type { AgentContext } from '@/core/types';
import { closeDb, initializeDb } from '@/db/postgres';
import { withExecutionEnvironment } from '@/security/execution-environments';
import { BaseTool, type ToolExecutionOptions } from '@/tools/base-tool';
import { DockerTool } from '@/tools/docker';

type Execute = (args: Record<string, unknown>, context: AgentContext) => Promise<unknown>;
type Handler = { description: string; parameters: Record<string, unknown>; execute: Execute; options?: ToolExecutionOptions };
type Op = {
  tool: string; args: Record<string, unknown>;
  ctx?: { userId?: string; workspaceId?: string; projectPath?: string };
  isolation?: boolean; env?: { authority: string; hostServices: boolean };
};

const handlers = new Map<string, Handler>();
(BaseTool.prototype as unknown as { registerTool: unknown }).registerTool = function (
  name: string, description: string, parameters: Record<string, unknown>, execute: Execute, options?: ToolExecutionOptions,
): void {
  handlers.set(name, { description, parameters, execute, options });
};

function missingRequiredParams(parameters: Record<string, unknown>, args: Record<string, unknown>): string[] {
  const required = (parameters as { required?: unknown }).required;
  if (!Array.isArray(required)) return [];
  return required.filter((name): name is string => typeof name === 'string' && args?.[name] == null);
}

await initializeDb();
await new DockerTool().initialize();
const security = getConfig().security as { dockerIsolation: string; executionEnvironments: unknown[] };

const answers: unknown[] = [];
try {
  for (const op of JSON.parse(process.argv[2]) as Op[]) {
    if (op.tool === '#manifest') {
      answers.push([...handlers].map(([name, h]) => ({ name, description: h.description, parameters: h.parameters, action: h.options?.permissionAction })));
      continue;
    }
    const handler = handlers.get(op.tool);
    if (!handler) {
      answers.push({ error: `no handler ${op.tool}` });
      continue;
    }
    const p = handler.options?.permissionAction;
    const action = typeof p === 'function' ? p(op.args) : p || op.tool;
    const missing = missingRequiredParams(handler.parameters, op.args);
    if (missing.length > 0) {
      answers.push({ action, result: { error: `Missing required parameter${missing.length > 1 ? 's' : ''}: ${missing.join(', ')}` } });
      continue;
    }
    const ctx = op.ctx ?? {};
    const userId = ctx.userId ?? '11111111-1111-4111-8111-111111111111';
    security.dockerIsolation = op.isolation ? 'enforce' : 'off';
    security.executionEnvironments = op.env ? [{
      id: 'host1', name: 'Host', userId, backend: 'host', roots: [ctx.projectPath],
      authority: op.env.authority, hostServices: op.env.hostServices, hostIdentity: true,
    }] : [];
    const context = {
      id: 'agent-1', userId, sessionId: 's1', role: 'coding', status: 'running',
      workspaceId: ctx.workspaceId ?? null,
      metadata: ctx.projectPath ? { projectPath: ctx.projectPath } : {},
    } as unknown as AgentContext;
    try {
      answers.push({ action, result: await withExecutionEnvironment(context, () => handler.execute(op.args, context)) });
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      answers.push(err instanceof ToolNotExecutedError ? { action, notExecuted: message } : { action, error: message });
    }
  }
} finally {
  await closeDb();
}
process.stdout.write(`${JSON.stringify(answers)}\n`, () => process.exit(0));
