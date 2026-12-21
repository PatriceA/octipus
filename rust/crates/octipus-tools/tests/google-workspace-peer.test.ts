/**
 * Node side of tests/google_workspace_parity.rs: runs the ops in M365_OPS
 * through GoogleWorkspaceTool's own handlers (src/tools/google-workspace/*.ts)
 * against the fake Google APIs (FAKE_GRAPH, tests/fake-google.py) and writes one
 * JSON array of answers to M365_OUT.
 *
 *   M365_OPS=<file> M365_OUT=<file> FAKE_GRAPH=<url> \
 *     npx vitest run -c rust/crates/octipus-tools/tests/google-workspace.vitest.config.ts
 *
 * The OAuth manager is not native in Rust yet: both sides get the token
 * from the op's user (`u-none` has none, `u-empty` an empty string, `u-throw` fails, anyone else gets
 * `tok-<provider>`). Each `https://<host>.googleapis.com/...` URL is rewritten to
 * `<fake>/<host>.googleapis.com/...` by a fetch wrapper. Each answer is `{ action, result | notExecuted | error }`.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readFileSync, writeFileSync } from 'node:fs';
import { test, vi } from 'vitest';

vi.mock('../../../../src/security/oauth', () => ({
  OAUTH_VAULT_NAMES: { microsoft: { clientId: 'x' }, google: { clientId: 'x' } },
  getOAuthManager: () => ({
    getValidToken: async (userId: string, provider: string) => {
      if (userId === 'u-none') return null;
      if (userId === 'u-empty') return '';
      if (userId === 'u-throw') throw new Error('vault locked');
      return `tok-${provider}`;
    },
  }),
}));

const fake = process.env.FAKE_GRAPH as string;
const realFetch = globalThis.fetch;
globalThis.fetch = ((input: RequestInfo | URL, init?: RequestInit) => {
  const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url;
  const rewritten = url.replace(/^https:\/\/([a-z]+\.googleapis\.com)/, `${fake}/$1`);
  if (rewritten === url) return realFetch(input, init);
  return realFetch(input instanceof Request ? new Request(rewritten, input) : rewritten, init);
}) as typeof fetch;

test('google-workspace peer', async () => {
  const { BaseTool } = await import('../../../../src/tools/base-tool');
  const { ToolNotExecutedError } = await import('../../../../src/core/tool-execution-error');
  const { GoogleWorkspaceTool } = await import('../../../../src/tools/google-workspace');

  type Execute = (args: Record<string, unknown>, context: unknown) => Promise<unknown>;
  type Options = { permissionAction?: string; untrustedSource?: string };
  const handlers = new Map<string, { description: string; parameters: Record<string, unknown>; execute: Execute; options?: Options }>();
  (BaseTool.prototype as unknown as { registerTool: unknown }).registerTool = function (name: string, description: string, parameters: Record<string, unknown>, execute: Execute, options?: Options) {
    handlers.set(name, { description, parameters, execute, options });
  };
  await new GoogleWorkspaceTool().initialize();

  const answers: unknown[] = [];
  const ops = JSON.parse(readFileSync(process.env.M365_OPS as string, 'utf8')) as Array<{ tool: string; args: Record<string, unknown>; user?: string }>;
  for (const op of ops) {
    if (op.tool === '#manifest') {
      const tool = new GoogleWorkspaceTool();
      answers.push({
        permissions: tool.getManifest().permissions,
        handlers: [...handlers].map(([name, h]) => ({ name, description: h.description, parameters: h.parameters, action: h.options?.permissionAction, untrustedSource: h.options?.untrustedSource })),
      });
      continue;
    }
    const h = handlers.get(op.tool);
    if (!h) { answers.push({ result: { error: `Tool 'google-workspace__${op.tool}' not found` } }); continue; }
    const required = (h.parameters.required as string[]).filter((n) => op.args[n] == null);
    if (required.length) {
      answers.push({ action: h.options?.permissionAction, result: { error: `Missing required parameter${required.length > 1 ? 's' : ''}: ${required.join(', ')}` } });
      continue;
    }
    const context = { id: 'agent-1', userId: op.user ?? 'u-1', sessionId: 's1', role: 'general', metadata: {} };
    const answer: Record<string, unknown> = { action: h.options?.permissionAction };
    try {
      answer.result = await h.execute(op.args, context);
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      if (err instanceof ToolNotExecutedError) answer.notExecuted = message; else answer.error = message;
    }
    answers.push(JSON.parse(JSON.stringify(answer)));
  }
  writeFileSync(process.env.M365_OUT as string, JSON.stringify(answers));
}, 120_000);
