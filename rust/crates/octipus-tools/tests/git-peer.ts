/**
 * Node side of tests/git_parity.rs: runs the ops in argv[2] through the git
 * tool's own handlers (src/tools/git/index.ts) and prints one JSON array of
 * answers.
 *
 *   git-peer.ts '<json ops>'
 *
 * Each op is `{ tool, args, policy? }`. With `policy` the call runs as a tool
 * call (`withEgressSubject({ tool: 'git' })`) under that egress policy, as
 * git-egress.test.ts does. The handlers are captured where GitTool registers
 * them, so the call runs the BaseTool required-parameter check (copied: it
 * is module-private) and the handler, without the middleware. Answers:
 * `{ action, result }`, `{ action, notExecuted }` for a ToolNotExecutedError,
 * `{ action, error }` for anything else; `action` is the permission action
 * the call is checked against. Op `{ tool: '#manifest' }` answers the
 * handlers' names, descriptions and schemas.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { getConfig } from '@/config';
import { ToolNotExecutedError } from '@/core/tool-execution-error';
import type { AgentContext } from '@/core/types';
import { withEgressSubject } from '@/security/egress-policy';
import { DEFAULT_EGRESS_POLICY, egressPolicySchema } from '@/shared/egress-policy';
import type { ToolExecutionOptions } from '@/tools/base-tool';
import { GitTool } from '@/tools/git';

type Handler = { description: string; parameters: Record<string, unknown>; execute: (args: Record<string, unknown>, context: AgentContext) => Promise<unknown>; options?: ToolExecutionOptions };

class Probe extends GitTool {
  readonly handlers = new Map<string, Handler>();
  protected override registerTool(name: string, description: string, parameters: Record<string, unknown>, execute: Handler['execute'], options?: ToolExecutionOptions): void {
    this.handlers.set(name, { description, parameters, execute, options });
  }
}

function missingRequiredParams(parameters: Record<string, unknown>, args: Record<string, unknown>): string[] {
  const required = (parameters as { required?: unknown }).required;
  if (!Array.isArray(required)) return [];
  return required.filter((name): name is string => typeof name === 'string' && args?.[name] == null);
}

const probe = new Probe();
await probe.initialize();
const security = getConfig().security as { egressPolicy: unknown };
const context = { id: 'agent-1', userId: 'u1', sessionId: 's1', role: 'coding', status: 'running', metadata: {} } as unknown as AgentContext;

const answers: unknown[] = [];
for (const op of JSON.parse(process.argv[2]) as Array<{ tool: string; args: Record<string, unknown>; policy?: unknown }>) {
  if (op.tool === '#manifest') {
    answers.push([...probe.handlers].map(([name, h]) => ({ name, description: h.description, parameters: h.parameters })));
    continue;
  }
  const handler = probe.handlers.get(op.tool);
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
  security.egressPolicy = op.policy ? egressPolicySchema.parse(op.policy) : DEFAULT_EGRESS_POLICY;
  const run = () => handler.execute(op.args, context);
  try {
    answers.push({ action, result: await (op.policy ? withEgressSubject({ tool: 'git' }, run) : run()) });
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    answers.push(err instanceof ToolNotExecutedError ? { action, notExecuted: message } : { action, error: message });
  }
}
// A piped stdout write is async: wait for it before process.exit truncates it.
await new Promise((resolve) => process.stdout.write(`${JSON.stringify(answers)}\n`, resolve));
// A refusal's audit write may hold the event loop open (no database here).
await new Promise((resolve) => process.stdout.write('', resolve));
process.exit(0);
