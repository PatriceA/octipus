/**
 * Node side of tests/environment_runtime_parity.rs: runs the ops in
 * ENV_RUNTIME_OPS through the github, git, shell and filesystem tools' own
 * handlers (src/tools/{github,git,shell,filesystem}) as a turn in an SSH or sandbox execution
 * environment, and writes one JSON array of answers to ENV_RUNTIME_OUT.
 * `gh` and `ssh` are whatever PATH finds (the test's fakes); the sandbox is
 * the host's bubblewrap.
 *
 *   ENV_RUNTIME_OPS=<file> ENV_RUNTIME_OUT=<file> \
 *     npx vitest run -c rust/crates/octipus-tools/tests/environment-runtime.vitest.config.ts
 *
 * What Rust's caller resolves is the op's, on both sides: the selected
 * environment (`executionEnvironmentFor`) and its vault bindings
 * (`getVault().getByNameAuthorized`). Op: `{ group, tool, args,
 * environment, secrets }`.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readFileSync, writeFileSync } from 'node:fs';
import { test, vi } from 'vitest';

type Op = {
  group: 'github' | 'git' | 'shell' | 'filesystem'; tool: string; args: Record<string, unknown>;
  environment: Record<string, unknown>; secrets?: Record<string, string>; userId: string;
};
const state = vi.hoisted(() => ({ op: null as unknown as Op }));

vi.mock('../../../../src/security/execution-environments', async (importOriginal) => ({
  ...(await importOriginal<object>()),
  executionEnvironmentFor: () => state.op.environment,
}));
vi.mock('../../../../src/security/vault', async (importOriginal) => ({
  ...(await importOriginal<object>()),
  getVault: () => ({ getByNameAuthorized: async (_: unknown, name: string) => state.op.secrets?.[name] ?? null }),
}));

test('github, git and shell in SSH and sandbox environments', async () => {
  const { ToolNotExecutedError, isToolNotExecutedResult } = await import('../../../../src/core/tool-execution-error');
  const { BaseTool } = await import('../../../../src/tools/base-tool');
  const { GitHubTool } = await import('../../../../src/tools/github');
  const { GitTool } = await import('../../../../src/tools/git');
  const { ShellTool } = await import('../../../../src/tools/shell');
  const { FilesystemTool } = await import('../../../../src/tools/filesystem');
  type Execute = (args: Record<string, unknown>, context: unknown) => Promise<unknown>;
  const handlers = new Map<string, Execute>();
  let group = '';
  (BaseTool.prototype as unknown as { registerTool: unknown }).registerTool = function (name: string, _d: string, _p: unknown, execute: Execute): void {
    handlers.set(`${group}:${name}`, execute);
  };
  for (const [id, tool] of [['github', new GitHubTool()], ['git', new GitTool()], ['shell', new ShellTool()], ['filesystem', new FilesystemTool()]] as const) {
    group = id;
    await (tool as unknown as { initialize(): Promise<void> }).initialize();
  }

  const answers: unknown[] = [];
  for (const op of JSON.parse(readFileSync(process.env.ENV_RUNTIME_OPS!, 'utf8')) as Op[]) {
    state.op = op;
    const context = { id: 'agent-1', userId: op.userId, sessionId: 's1', role: 'coding', status: 'running', metadata: {} };
    try {
      answers.push({ result: await handlers.get(`${op.group}:${op.tool}`)!(op.args, context) });
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      // As the executor reads it: a refusal marked for this tool id is not executed.
      const notExecuted = err instanceof ToolNotExecutedError || isToolNotExecutedResult(op.group, err);
      answers.push(notExecuted ? { notExecuted: message } : { error: message });
    }
  }
  writeFileSync(process.env.ENV_RUNTIME_OUT!, JSON.stringify(answers));
});
