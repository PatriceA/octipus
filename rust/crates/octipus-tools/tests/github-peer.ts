/**
 * Node side of tests/github_parity.rs: runs the ops in argv[2] through the
 * github tool's own handlers (src/tools/github/index.ts) and prints one JSON
 * array of answers. `gh` is whatever the caller's PATH finds (the test's
 * fake).
 *
 *   github-peer.ts '<json ops>'
 *
 * GitHubTool wraps every handler in its own `registerTool` override (the
 * argument rules and the egress judgement of the repo's host), which then
 * calls BaseTool's. The wrapped handler is captured by replacing
 * BaseTool.prototype.registerTool before the tool initialises, so a call
 * runs the BaseTool required-parameter check (copied: it is module-private),
 * the wrapper and the handler, without the middleware. Each op is
 * `{ tool, args, policy? }`; with `policy` the call runs as a tool call
 * (`withEgressSubject({ tool: 'github' })`) under that egress policy.
 * Answers: `{ action, result }`, `{ action, notExecuted }` for a
 * ToolNotExecutedError, `{ action, error }` for anything else. Op
 * `{ tool: '#manifest' }` answers the handlers' names, descriptions,
 * schemas and permission actions.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { getConfig } from '@/config';
import { ToolNotExecutedError } from '@/core/tool-execution-error';
import type { AgentContext } from '@/core/types';
import { withEgressSubject } from '@/security/egress-policy';
import { DEFAULT_EGRESS_POLICY, egressPolicySchema } from '@/shared/egress-policy';
import { BaseTool, type ToolExecutionOptions } from '@/tools/base-tool';
import { GitHubTool } from '@/tools/github';

type Execute = (args: Record<string, unknown>, context: AgentContext) => Promise<unknown>;
type Handler = { description: string; parameters: Record<string, unknown>; execute: Execute; options?: ToolExecutionOptions };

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

await new GitHubTool().initialize();
const security = getConfig().security as { egressPolicy: unknown };
const context = { id: 'agent-1', userId: 'u1', sessionId: 's1', role: 'coding', status: 'running', metadata: {} } as unknown as AgentContext;

const answers: unknown[] = [];
for (const op of JSON.parse(process.argv[2]) as Array<{ tool: string; args: Record<string, unknown>; policy?: unknown }>) {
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
  security.egressPolicy = op.policy ? egressPolicySchema.parse(op.policy) : DEFAULT_EGRESS_POLICY;
  const run = () => handler.execute(op.args, context);
  try {
    answers.push({ action, result: await (op.policy ? withEgressSubject({ tool: 'github' }, run) : run()) });
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    answers.push(err instanceof ToolNotExecutedError ? { action, notExecuted: message } : { action, error: message });
  }
}
// A refusal's audit write may hold the event loop open (no database here),
// so exit — but only once the answer (a 200k diff among it) left the pipe.
process.stdout.write(`${JSON.stringify(answers)}\n`, () => process.exit(0));
