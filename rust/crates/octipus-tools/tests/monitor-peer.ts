/**
 * Node side of tests/monitor_parity.rs: runs the ops in argv[2] through the
 * monitor tool's own handlers (src/tools/monitor/index.ts over
 * MonitorService and MonitorRepository) against DATABASE_URL and prints one
 * JSON object: `{ answers, meta }`.
 *
 *   monitor-peer.ts '<json ops>'
 *
 * Each op is `{ tool, args, ctx: { userId, sessionId, role } }`. Handlers are
 * captured at registration, so a call runs BaseTool's required-parameter
 * check (copied: it is module-private) and the handler, without the
 * middleware (its parity is tests/executor_parity.rs). Answers: `{ result }`
 * or `{ error }`. `meta` is what the group declares: handlers (description,
 * parameters, permission action) and manifest permissions.
 *
 * The roles are seeded and loaded as at boot (`seedRoles`, `loadRolesFromDb`),
 * and the probe registry holds the scheduling and browser-ext groups.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { closeDb, initializeDb } from '@/db/postgres';
import type { AgentContext } from '@/core/types';
import { loadRolesFromDb, seedRoles } from '@/db/seed-roles';
import { getToolRegistry } from '@/tools/registry';
import { SchedulingTool } from '@/tools/scheduling';
import { BrowserExtTool } from '@/tools/browser-ext';
import { MonitorTool } from '@/tools/monitor';

type Execute = (args: Record<string, unknown>, context: AgentContext) => Promise<unknown>;
type Handler = { description: string; parameters: Record<string, unknown>; permissionAction?: unknown; execute: Execute };

class Probe extends MonitorTool {
  readonly handlers = new Map<string, Handler>();
  protected override registerTool(name: string, description: string, parameters: Record<string, unknown>, execute: Execute, options?: { permissionAction?: unknown }): void {
    this.handlers.set(name, { description, parameters, permissionAction: options?.permissionAction, execute });
  }
}

/** base-tool.ts `missingRequiredParams` (module-private there). */
function missingRequiredParams(parameters: Record<string, unknown>, args: Record<string, unknown>): string[] {
  const required = (parameters as { required?: unknown }).required;
  if (!Array.isArray(required)) return [];
  return required.filter((name): name is string => typeof name === 'string' && args?.[name] == null);
}

await initializeDb();
await seedRoles();
await loadRolesFromDb();
await getToolRegistry().register(new SchedulingTool());
await getToolRegistry().register(new BrowserExtTool());
const probe = new Probe();
await probe.initialize();

const answers: unknown[] = [];
try {
  for (const op of JSON.parse(process.argv[2]) as Array<{ tool: string; args: Record<string, unknown>; ctx: { userId: string; sessionId: string; role: string } }>) {
    const handler = probe.handlers.get(op.tool);
    if (!handler) {
      answers.push({ result: { error: `Tool 'monitor__${op.tool}' not found` } });
      continue;
    }
    const missing = missingRequiredParams(handler.parameters, op.args);
    if (missing.length > 0) {
      answers.push({ result: { error: `Missing required parameter${missing.length > 1 ? 's' : ''}: ${missing.join(', ')}` } });
      continue;
    }
    const context = { id: 'agent-1', userId: op.ctx.userId, sessionId: op.ctx.sessionId, role: op.ctx.role, workspaceId: null, metadata: {} } as unknown as AgentContext;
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
const meta = {
  handlers: [...probe.handlers].map(([name, h]) => ({ name, description: h.description, parameters: h.parameters, permissionAction: h.permissionAction })),
  permissions: probe.getManifest().permissions.map(p => ({ action: p.action, description: p.description, defaultLevel: p.defaultLevel })),
};
console.log(JSON.stringify({ answers, meta }));
// Exit once stdout has drained: under load a pipe holds as little as 8 KiB.
process.stdout.write('', () => process.exit(0));
