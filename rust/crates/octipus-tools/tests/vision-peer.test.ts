/**
 * Node side of tests/vision_parity.rs: runs the ops in VISION_OPS through
 * VisionTool's own handlers (src/tools/vision/index.ts), the real media
 * normalizer (sharp), the real `resolveMedia('see')` and the real
 * `LiteLLMClient.completeVision` against the fake provider (FAKE_PROVIDER,
 * tests/fake-vision-provider.py), and writes one JSON array of answers to
 * VISION_OUT.
 *
 *   VISION_OPS=<file> VISION_OUT=<file> FAKE_PROVIDER=<url> \
 *     npx vitest run -c rust/crates/octipus-tools/tests/vision.vitest.config.ts
 *
 * The services that are not native in Rust yet are the op's `env`, on both
 * sides: the registry's rows (agent rows, topic rows, the default), the
 * protection routing answers, vault secrets and env vars, `media.imageInput`,
 * the guarded fetch (plain fetch here: the fake is on loopback) and the
 * document processor; usage records and extractText calls are captured.
 * The providers' fixed hosts are rewritten to the fake by a fetch wrapper.
 * Each answer is `{ action, result | notExecuted | error, usage, extract }`.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readFileSync, writeFileSync } from 'node:fs';
import { test, vi } from 'vitest';

type Env = {
  rows?: Record<string, unknown>; topics?: Record<string, unknown>; default?: unknown;
  localInstead?: Record<string, unknown>; localError?: string; leaveError?: string;
  secrets?: Record<string, string>; envs?: Record<string, string>; imageInput?: string;
  docText?: string; docError?: string;
};
const state = vi.hoisted(() => ({ env: {} as Env, usage: [] as unknown[], extract: [] as unknown[] }));

vi.mock('../../../../src/models/model-registry', () => ({
  getModelRegistry: () => ({
    // Any row of the op by name (agent rows, lane rows, the default, local stand-ins).
    getModel: async (n: string) => [
      ...Object.values(state.env.rows ?? {}), ...Object.values(state.env.topics ?? {}), state.env.default, ...Object.values(state.env.localInstead ?? {}),
    ].find((r) => (r as { name?: string } | undefined)?.name === n) ?? null,
    getModelForTopic: async (lane: string) => state.env.topics?.[lane] ?? null,
    getDefaultModel: async () => state.env.default ?? null,
  }),
}));
vi.mock('../../../../src/core/protection/routing', () => {
  class ProtectionRoutingError extends Error {}
  return {
    ProtectionRoutingError,
    localRowInstead: async (row: { name: string }) => {
      if (state.env.localError) throw new ProtectionRoutingError(state.env.localError);
      return state.env.localInstead?.[row.name] ?? row;
    },
    assertMayLeave: async () => { if (state.env.leaveError) throw new Error(state.env.leaveError); },
  };
});
vi.mock('../../../../src/core/agent/model-selector', () => ({ modelCandidates: async () => ({ defaultModel: null, rows: [] }) }));
vi.mock('../../../../src/security/vault', () => ({
  getVault: () => ({ getByName: async (_scope: string, name: string) => state.env.secrets?.[name] ?? null }),
}));
vi.mock('../../../../src/models/providers', () => {
  const names = ['ollama', 'openai', 'anthropic', 'gemini', 'deepseek', 'openrouter', 'mistral', 'zai', 'moonshot', 'groq', 'litellm'];
  return { getProviderRouter: () => ({ getAllProviders: () => names.map((name) => ({ name })), getProvider: () => ({ name: 'litellm' }) }) };
});
vi.mock('../../../../src/models/providers/instrumented', async (orig) => ({
  ...(await orig<Record<string, unknown>>()),
  currentUsageSessionId: () => undefined,
  recordProviderUsage: async (req: Record<string, unknown>, provider: string, resp: { model?: string; requestId?: string; usage: unknown }, failed?: boolean) => {
    state.usage.push({
      model: req.model, modelConfigName: req.modelConfigName, requestType: req.requestType, provider, mimeType: req.mimeType,
      responseModel: resp.model, requestId: resp.requestId, usage: resp.usage,
      userId: req.userId, sessionId: req.sessionId, agentId: req.agentId, workspaceId: req.workspaceId, funding: req.funding, failed: !!failed,
    });
  },
}));
vi.mock('../../../../src/config', async (orig) => {
  const real = await orig<typeof import('../../../../src/config')>();
  return {
    ...real,
    getConfig: () => {
      const c = real.getConfig();
      return { ...c, media: { ...c.media, imageInput: state.env.imageInput }, ollama: { ...c.ollama, url: `${process.env.FAKE_PROVIDER}/ollama` } };
    },
  };
});
vi.mock('../../../../src/utils/sanitize', async (orig) => ({
  ...(await orig<Record<string, unknown>>()),
  fetchGuarded: (url: string, init?: RequestInit) => fetch(url, init),
}));
vi.mock('../../../../src/core/documents/processor', () => ({
  documentProcessor: {
    extractText: async (_path: string, mimeType: string, name: string, ctx: unknown) => {
      state.extract.push({ mimeType, name, ctx });
      if (state.env.docError) throw new Error(state.env.docError);
      return state.env.docText ?? '';
    },
  },
}));

const fake = process.env.FAKE_PROVIDER as string;
const realFetch = globalThis.fetch;
const HOSTS = /^https:\/\/(api\.openai\.com|api\.anthropic\.com|generativelanguage\.googleapis\.com|api\.deepseek\.com|openrouter\.ai|api\.mistral\.ai|api\.z\.ai|api\.moonshot\.ai)/;
globalThis.fetch = ((input: RequestInfo | URL, init?: RequestInit) => {
  const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url;
  const rewritten = url.replace(HOSTS, fake);
  if (rewritten === url) return realFetch(input, init);
  return realFetch(input instanceof Request ? new Request(rewritten, input) : rewritten, init);
}) as typeof fetch;

test('vision peer', async () => {
  const { BaseTool } = await import('../../../../src/tools/base-tool');
  const { ToolNotExecutedError } = await import('../../../../src/core/tool-execution-error');
  const { VisionTool } = await import('../../../../src/tools/vision');

  type Execute = (args: Record<string, unknown>, context: unknown) => Promise<unknown>;
  const handlers = new Map<string, { description: string; parameters: Record<string, unknown>; execute: Execute; options?: { permissionAction?: string } }>();
  (BaseTool.prototype as unknown as { registerTool: unknown }).registerTool = function (name: string, description: string, parameters: Record<string, unknown>, execute: Execute, options?: { permissionAction?: string }) {
    handlers.set(name, { description, parameters, execute, options });
  };
  await new VisionTool().initialize();

  const answers: unknown[] = [];
  const ops = JSON.parse(readFileSync(process.env.VISION_OPS as string, 'utf8')) as Array<{ tool: string; args: Record<string, unknown>; env?: Env; model?: string; agent?: string; funding?: string }>;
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
    state.extract = [];
    for (const [k, v] of Object.entries(state.env.envs ?? {})) process.env[k] = v;
    const context = { id: op.agent ?? 'agent-1', userId: '11111111-2222-3333-4444-555555555555', sessionId: 's1', modelName: op.model, role: 'general', funding: op.funding, workspaceId: null, metadata: {} };
    const answer: Record<string, unknown> = { action: h.options?.permissionAction };
    try {
      answer.result = await h.execute(op.args, context);
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      if (err instanceof ToolNotExecutedError) answer.notExecuted = message; else answer.error = message;
    }
    for (const k of Object.keys(state.env.envs ?? {})) delete process.env[k];
    answer.usage = state.usage;
    answer.extract = state.extract;
    answers.push(JSON.parse(JSON.stringify(answer)));
  }
  writeFileSync(process.env.VISION_OUT as string, JSON.stringify(answers));
}, 300_000);
