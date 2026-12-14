/**
 * Node side of tests/artifacts_tool_parity.rs: runs the ops in argv[2]
 * through the artifacts tool's own handlers (src/tools/artifacts/index.ts)
 * against DATABASE_URL and prints one JSON object
 * `{ schemas, permissions, answers }`.
 *
 *   artifacts-tool-peer.ts '<json ops>'
 *
 * Each op is `{ tool, args, ctx: { userId, workspaceId, space? } }`. Handlers
 * are captured at registration, so a call runs BaseTool's required-parameter
 * check (copied: it is module-private) and the handler, without the
 * middleware (its parity is tests/executor_parity.rs). Answers: `{ result }`
 * or `{ error }`. ARTIFACT_BUNDLES_DIR is the bundles root and PUBLIC_URL the
 * link base (the settings service is not running).
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { closeDb, initializeDb } from '@/db/postgres';
import type { AgentContext } from '@/core/types';
import { ArtifactsTool } from '@/tools/artifacts';

type Handler = {
  description: string;
  parameters: Record<string, unknown>;
  options?: { permissionAction?: string };
  execute: (args: Record<string, unknown>, context: AgentContext) => Promise<unknown>;
};

class Probe extends ArtifactsTool {
  readonly handlers = new Map<string, Handler>();
  protected override registerTool(
    name: string,
    description: string,
    parameters: Record<string, unknown>,
    execute: Handler['execute'],
    options?: Handler['options'],
  ): void {
    this.handlers.set(name, { description, parameters, execute, options });
  }
}

/** base-tool.ts `missingRequiredParams` (module-private there). */
function missingRequiredParams(parameters: Record<string, unknown>, args: Record<string, unknown>): string[] {
  const required = (parameters as { required?: unknown }).required;
  if (!Array.isArray(required)) return [];
  return required.filter((name): name is string => typeof name === 'string' && args?.[name] == null);
}

type Op = { tool: string; args: Record<string, unknown>; ctx: { userId: string; workspaceId: string | null; space?: unknown } };

await initializeDb();
const probe = new Probe();
await probe.initialize();

const schemas = [...probe.handlers].map(([name, h]) => ({
  name,
  description: h.description,
  parameters: h.parameters,
  permissionAction: h.options?.permissionAction,
}));
const answers: unknown[] = [];
try {
  for (const op of JSON.parse(process.argv[2]) as Op[]) {
    const handler = probe.handlers.get(op.tool);
    if (!handler) {
      answers.push({ result: { error: `Tool 'artifacts__${op.tool}' not found` } });
      continue;
    }
    const missing = missingRequiredParams(handler.parameters, op.args);
    if (missing.length > 0) {
      answers.push({ result: { error: `Missing required parameter${missing.length > 1 ? 's' : ''}: ${missing.join(', ')}` } });
      continue;
    }
    const context = {
      id: 'agent-1',
      userId: op.ctx.userId,
      sessionId: '',
      role: 'general',
      workspaceId: op.ctx.workspaceId,
      ...(op.ctx.space ? { space: op.ctx.space } : {}),
      metadata: {},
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
// A piped stdout write is async: wait for it before process.exit truncates it.
await new Promise((resolve) => process.stdout.write(`${JSON.stringify({ schemas, permissions: probe.getManifest().permissions, answers })}\n`, resolve));
process.exit(0);
