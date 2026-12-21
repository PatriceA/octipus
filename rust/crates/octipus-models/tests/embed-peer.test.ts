/**
 * Node side of tests/embed_parity.rs: runs every case of EMBED_CASES through
 * the real `LiteLLMClient.embed` (src/models/litellm-client.ts), the real
 * provider router, providers and `recordProviderUsage`, against the
 * conformance fake provider (FAKE_PROVIDER), and writes one JSON array of
 * answers to EMBED_OUT.
 *
 *   EMBED_CASES=<file> EMBED_OUT=<file> FAKE_PROVIDER=<url> LITELLM_URL=<url> \
 *     npx vitest run -c rust/crates/octipus-models/tests/embed.vitest.config.ts
 *
 * The services that are not native in Rust are the case's own, on both
 * sides: the registry's rows, the session's protection level (with the
 * `protection` module on), env vars and vault secrets, and the pricing rows
 * the cost tracker reads (its insert is captured, not written). The
 * providers' fixed hosts are rewritten to the fake by a fetch wrapper.
 * Each answer is `{ vectors | error, costRows }`.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readFileSync, writeFileSync } from 'node:fs';
import { test, vi } from 'vitest';

type Row = { name: string; provider: string; modelId: string; endpoint?: string | null; ownerUserId?: string | null; metadata?: unknown };
type Case = {
  name: string; texts: string[]; model?: string; topic?: string; rows?: Row[]; pricing?: unknown[];
  level?: number; envs?: Record<string, string>; secrets?: Record<string, string>; context?: Record<string, unknown>;
};
const state = vi.hoisted(() => ({ c: {} as Case, inserted: [] as unknown[] }));
const row = (r: Row | undefined) => (r ? { endpoint: null, ownerUserId: null, metadata: null, isEnabled: true, ...r } : null);

vi.mock('../../../../src/models/model-registry', () => ({
  getModelRegistry: () => ({
    getModel: async (n: string) => row(state.c.rows?.find((r) => r.name === n)),
    getModelForTopic: async (t: string) => (t === 'embedding' ? row(state.c.rows?.find((r) => r.name === state.c.topic)) : null),
    // Install rows only (no userId is passed on the embed path).
    getModelByModelId: async (id: string) => row(state.c.rows?.find((r) => r.modelId === id && !r.ownerUserId)),
  }),
}));
vi.mock('../../../../src/core/modules/registry', async (orig) => ({
  ...(await orig<Record<string, unknown>>()),
  isModuleOn: (id: string) => id === 'protection' && state.c.level !== undefined,
}));
vi.mock('../../../../src/core/protection/session-level', async (orig) => ({
  ...(await orig<Record<string, unknown>>()),
  loadSessionLevel: async () => {},
  sessionProtectionLevel: () => state.c.level ?? 1,
  currentContentLevel: () => undefined,
}));
vi.mock('../../../../src/security/vault', () => ({
  getVault: () => ({ getByName: async (_scope: string, name: string) => state.c.secrets?.[name] ?? null }),
}));
vi.mock('../../../../src/models/cost-tracker', async (orig) => {
  const real = await orig<typeof import('../../../../src/models/cost-tracker')>();
  const tracker = new real.CostTracker();
  const db = {
    select: () => ({ from: () => ({ where: async () => state.c.pricing ?? [] }) }),
    insert: () => ({ values: (v: Record<string, unknown>) => ({ returning: async () => { state.inserted.push(v); return [v]; } }) }),
  };
  Object.defineProperty(tracker, 'db', { get: () => db });
  return { ...real, getCostTracker: () => tracker };
});

const fake = process.env.FAKE_PROVIDER as string;
const realFetch = globalThis.fetch;
const HOSTS = /^https:\/\/(api\.openai\.com|generativelanguage\.googleapis\.com|api\.mistral\.ai|api\.z\.ai)/;
globalThis.fetch = ((input: RequestInfo | URL, init?: RequestInit) => {
  const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url;
  const rewritten = url.replace(HOSTS, fake);
  if (rewritten === url) return realFetch(input, init);
  return realFetch(input instanceof Request ? new Request(rewritten, input) : rewritten, init);
}) as typeof fetch;

test('embed peer', async () => {
  const { getLiteLLMClient } = await import('../../../../src/models/litellm-client');
  const cases = JSON.parse(readFileSync(process.env.EMBED_CASES as string, 'utf8')) as Case[];
  const answers: unknown[] = [];
  for (const c of cases) {
    state.c = c;
    state.inserted = [];
    for (const k of ['OPENAI_API_KEY', 'GEMINI_API_KEY', 'MISTRAL_API_KEY', 'ZAI_API_KEY']) delete process.env[k];
    for (const [k, v] of Object.entries(c.envs ?? {})) process.env[k] = v;
    const answer: Record<string, unknown> = {};
    try {
      answer.vectors = await getLiteLLMClient().embed(c.texts, c.model, c.context ?? {});
    } catch (err) {
      answer.error = err instanceof Error ? err.message : String(err);
    }
    answer.costRows = state.inserted.map((v) => {
      const r = JSON.parse(JSON.stringify(v)) as Record<string, unknown>;
      for (const k of ['sessionId', 'agentId', 'requestType', 'workspaceId']) r[k] ??= null;
      return r;
    });
    answers.push(answer);
  }
  writeFileSync(process.env.EMBED_OUT as string, JSON.stringify(answers));
});
