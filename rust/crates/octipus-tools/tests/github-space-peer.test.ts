/**
 * Node side of tests/github_space_parity.rs: runs the ops in GH_SPACE_OPS
 * through the github tool's own handlers (src/tools/github/index.ts) as a
 * space turn or a turn in an execution environment, and writes one JSON
 * array of answers to GH_SPACE_OUT. `gh` is whatever PATH finds (the
 * test's fake).
 *
 *   GH_SPACE_OPS=<file> GH_SPACE_OUT=<file> \
 *     npx vitest run -c rust/crates/octipus-tools/tests/github-space.vitest.config.ts
 *
 * What Rust's caller resolves is the op's, on both sides: the space's
 * token (`spaceGithubToken`), the member (`userRepository.findById`), the
 * selected environment (`executionEnvironmentFor`) and its vault bindings
 * (`getVault().getByNameAuthorized`). Op: `{ tool, args, space?, user?,
 * environment?, secrets?, policy? }`; answers as tests/github-peer.ts.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readFileSync, writeFileSync } from 'node:fs';
import { test, vi } from 'vitest';

type Op = {
  tool: string; args: Record<string, unknown>; policy?: unknown;
  space?: { workspaceId: string; role: string; token: string | null };
  user?: { username: string; email: string | null } | null;
  environment?: Record<string, unknown>; secrets?: Record<string, string>;
};
const state = vi.hoisted(() => ({ op: null as unknown as Op }));

vi.mock('../../../../src/core/spaces/github-token', () => ({
  spaceGithubToken: async () => state.op.space?.token ?? null,
}));
vi.mock('../../../../src/db/repositories/user-repository', () => ({
  userRepository: { findById: async () => state.op.user ?? null },
}));
vi.mock('../../../../src/security/execution-environments', async (importOriginal) => ({
  ...(await importOriginal<object>()),
  executionEnvironmentFor: () => state.op.environment,
}));
vi.mock('../../../../src/security/vault', async (importOriginal) => ({
  ...(await importOriginal<object>()),
  getVault: () => ({ getByNameAuthorized: async (_: unknown, name: string) => state.op.secrets?.[name] ?? null }),
}));

test('github in spaces and execution environments', async () => {
  const { getConfig } = await import('../../../../src/config');
  const { ToolNotExecutedError } = await import('../../../../src/core/tool-execution-error');
  const { withEgressSubject } = await import('../../../../src/security/egress-policy');
  const { DEFAULT_EGRESS_POLICY, egressPolicySchema } = await import('../../../../src/shared/egress-policy');
  const { BaseTool } = await import('../../../../src/tools/base-tool');
  const { GitHubTool } = await import('../../../../src/tools/github');
  type Execute = (args: Record<string, unknown>, context: unknown) => Promise<unknown>;
  const handlers = new Map<string, Execute>();
  (BaseTool.prototype as unknown as { registerTool: unknown }).registerTool = function (name: string, _d: string, _p: unknown, execute: Execute): void {
    handlers.set(name, execute);
  };
  await new GitHubTool().initialize();
  const security = getConfig().security as { egressPolicy: unknown };

  const answers: unknown[] = [];
  for (const op of JSON.parse(readFileSync(process.env.GH_SPACE_OPS!, 'utf8')) as Op[]) {
    state.op = op;
    const context = {
      id: 'agent-1', userId: 'u1', sessionId: 's1', role: 'coding', status: 'running', metadata: {},
      ...(op.space ? { workspaceId: op.space.workspaceId, space: { workspaceId: op.space.workspaceId, role: op.space.role, scope: null } } : {}),
    };
    security.egressPolicy = op.policy ? egressPolicySchema.parse(op.policy) : DEFAULT_EGRESS_POLICY;
    const run = () => handlers.get(op.tool)!(op.args, context);
    try {
      answers.push({ result: await (op.policy ? withEgressSubject({ tool: 'github' }, run) : run()) });
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      answers.push(err instanceof ToolNotExecutedError ? { notExecuted: message } : { error: message });
    }
  }
  writeFileSync(process.env.GH_SPACE_OUT!, JSON.stringify(answers));
});
