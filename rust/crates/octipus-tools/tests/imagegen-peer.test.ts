/**
 * Node side of tests/imagegen_parity.rs: runs the ops in IMAGEGEN_OPS
 * through ImageGenTool's own handler (src/tools/imagegen/index.ts), the real
 * Image generation lane (src/models/image-generation.ts) and the real
 * providers' `generateImage` (OpenAI, OpenRouter, Gemini, LiteLLM) against
 * the fake provider (FAKE_PROVIDER, tests/fake-image-provider.py), and writes
 * one JSON array of answers to IMAGEGEN_OUT.
 *
 *   IMAGEGEN_OPS=<file> IMAGEGEN_OUT=<file> FAKE_PROVIDER=<url> \
 *     npx vitest run -c rust/crates/octipus-tools/tests/imagegen.vitest.config.ts
 *
 * The lane's services that are not native in Rust yet are the op's `env`,
 * on both sides: the topic rows, the protection level and which rows run
 * locally, the spend check, the row keys; usage records are captured. The
 * providers' fixed hosts are rewritten to the fake by a fetch wrapper.
 * Each answer is `{ action, result | notExecuted | error, usage, media }`.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readFileSync, writeFileSync } from 'node:fs';
import { test, vi } from 'vitest';

type Env = {
  primary?: unknown; backup?: unknown; localOnly?: number; local?: string[];
  spend?: string; keys?: Record<string, string | { error: string }>;
};
const state = vi.hoisted(() => ({ env: {} as Env, usage: [] as unknown[] }));

vi.mock('../../../../src/models/model-registry', () => ({
  getModelRegistry: () => ({ getModelForTopic: async () => state.env.primary ?? null, getBackupModelForTopic: async () => state.env.backup ?? null }),
}));
vi.mock('../../../../src/models/model-key', () => ({
  resolveModelKey: async (row: { name: string }) => {
    const key = state.env.keys?.[row.name];
    if (key && typeof key === 'object') throw new Error(key.error);
    return key;
  },
}));
vi.mock('../../../../src/models/providers/instrumented', () => ({
  recordProviderUsage: async (req: Record<string, unknown>, provider: string, resp: { usage: { reportedCost?: number } }, failed: boolean) => {
    state.usage.push({
      model: req.model, modelConfigName: req.modelConfigName, requestType: req.requestType, provider,
      userId: req.userId, sessionId: req.sessionId, agentId: req.agentId, workspaceId: req.workspaceId, funding: req.funding,
      accountingMetadata: req.accountingMetadata, reportedCost: resp.usage.reportedCost, failed,
    });
  },
}));
vi.mock('../../../../src/core/protection/routing', () => ({
  localOnlyLevel: async () => state.env.localOnly,
  runsLocally: async (row: { name: string }) => (state.env.local ?? []).includes(row.name),
}));
vi.mock('../../../../src/security/spend-budgets', async () => {
  const { SpendBudgetExceededError } = await import('../../../../src/security/spend-budget-error');
  return {
    checkSpend: async () => {
      if (state.env.spend) throw new SpendBudgetExceededError({ scopeKind: 'user', scopeRef: null, period: 'day', spentUsd: 5, limitUsd: 5 } as never);
      return [];
    },
  };
});
vi.mock('../../../../src/models/providers', async () => {
  const { OpenAIProvider } = await import('../../../../src/models/providers/openai-provider');
  const { OpenRouterProvider } = await import('../../../../src/models/providers/openrouter-provider');
  const { GeminiProvider } = await import('../../../../src/models/providers/gemini-provider');
  const { LiteLLMProvider } = await import('../../../../src/models/providers/litellm-provider');
  const providers: Record<string, unknown> = {
    openai: new OpenAIProvider(), openrouter: new OpenRouterProvider(), gemini: new GeminiProvider(), litellm: new LiteLLMProvider(),
  };
  return { getProviderRouter: () => ({ getProviderByName: (n: string) => providers[n] }) };
});

const fake = process.env.FAKE_PROVIDER as string;
const realFetch = globalThis.fetch;
globalThis.fetch = ((input: RequestInfo | URL, init?: RequestInit) => {
  const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url;
  const rewritten = url.replace(/^https:\/\/(api\.openai\.com|openrouter\.ai|generativelanguage\.googleapis\.com)/, fake);
  if (rewritten === url) return realFetch(input, init);
  return realFetch(input instanceof Request ? new Request(rewritten, input) : rewritten, init);
}) as typeof fetch;

test('imagegen peer', async () => {
  const { BaseTool } = await import('../../../../src/tools/base-tool');
  const { ToolNotExecutedError } = await import('../../../../src/core/tool-execution-error');
  const { runWithContext } = await import('../../../../src/core/run-context');
  const { takeTurnMedia } = await import('../../../../src/core/media/turn-media');
  const { ImageGenTool } = await import('../../../../src/tools/imagegen');

  type Execute = (args: Record<string, unknown>, context: unknown) => Promise<unknown>;
  const handlers = new Map<string, { description: string; parameters: Record<string, unknown>; execute: Execute; options?: { permissionAction?: string } }>();
  (BaseTool.prototype as unknown as { registerTool: unknown }).registerTool = function (name: string, description: string, parameters: Record<string, unknown>, execute: Execute, options?: { permissionAction?: string }) {
    handlers.set(name, { description, parameters, execute, options });
  };
  await new ImageGenTool().initialize();

  const answers: unknown[] = [];
  const ops = JSON.parse(readFileSync(process.env.IMAGEGEN_OPS as string, 'utf8')) as Array<{ tool: string; args: Record<string, unknown>; env?: Env; funding?: string; runId?: string }>;
  for (const op of ops) {
    if (op.tool === '#manifest') {
      answers.push([...handlers].map(([name, h]) => ({ name, description: h.description, parameters: h.parameters, action: h.options?.permissionAction })));
      continue;
    }
    const h = handlers.get(op.tool);
    if (!h) { answers.push({ error: `no handler ${op.tool}` }); continue; }
    const required = (h.parameters.required as string[]).filter((n) => op.args[n] == null);
    if (required.length) { answers.push({ action: h.options?.permissionAction, result: { error: `Missing required parameter: ${required.join(', ')}` } }); continue; }
    state.env = op.env ?? {};
    state.usage = [];
    const context = { id: 'agent-1', userId: '11111111-2222-3333-4444-555555555555', sessionId: 's1', role: 'general', funding: op.funding, workspaceId: null, metadata: {} };
    const runId = op.runId ?? 'run_parity';
    const answer: Record<string, unknown> = { action: h.options?.permissionAction };
    try {
      answer.result = await runWithContext({ runId } as never, () => h.execute(op.args, context));
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      if (err instanceof ToolNotExecutedError) answer.notExecuted = message; else answer.error = message;
    }
    answer.usage = state.usage;
    answer.media = takeTurnMedia(runId);
    answers.push(JSON.parse(JSON.stringify(answer)));
  }
  writeFileSync(process.env.IMAGEGEN_OUT as string, JSON.stringify(answers));
}, 120_000);
