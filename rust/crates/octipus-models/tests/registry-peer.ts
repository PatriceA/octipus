/**
 * Node side of tests/registry_pg.rs, over tests/fixtures/registry-parity.json.
 *
 *   registry-peer.ts <fixture> turns <userId> <ownerId> <sessionId>
 *       logs every turn through CostTracker.logUsageWithCost (agentId = turn
 *       index unless the turn sets one), against DATABASE_URL;
 *   registry-peer.ts <fixture> stats <userId> <sessionId> <since>
 *       prints the usage aggregates of the seeded rows;
 *   registry-peer.ts <fixture> pure
 *       prints applyProviderSettings, resolveModelKey and the providers'
 *       getApiKey for every case, with the vault replaced by the fixture's map.
 *
 * The result is one JSON object on the last stdout line. Deleted with src/ in phase 6.
 */
import { readFileSync } from 'node:fs';

const [, , fixturePath, mode, ...args] = process.argv;
const fx = JSON.parse(readFileSync(fixturePath, 'utf8'));
const attempt = async <T>(f: () => Promise<T> | T) => {
  try {
    return { ok: (await f()) ?? null };
  } catch (err) {
    return { error: (err as Error).message };
  }
};

const TOOLS: Record<string, unknown> = {
  strict: { type: 'object', properties: { q: { type: 'string' } }, required: ['q'], additionalProperties: false },
  loose: { type: 'object', properties: { q: { type: 'string' }, n: { type: 'integer' } }, required: ['q'] },
  nested: {
    type: 'object',
    properties: { o: { type: 'object', properties: { a: { type: ['string', 'null'] } }, required: ['a'], additionalProperties: false } },
    required: ['o'],
    additionalProperties: false,
  },
};

async function turns() {
  const { initializeDb, closeDb } = await import('@/db/postgres');
  const { initializeStorage } = await import('@/db/storage');
  const { getCostTracker } = await import('@/models/cost-tracker');
  const [userId, ownerId, sessionId] = args;
  await initializeDb();
  initializeStorage({ mode: 'embedded' });
  const fill = (v: unknown) => JSON.parse(JSON.stringify(v).replaceAll('SESSION', sessionId).replaceAll('OWNER', ownerId));
  for (const [i, t] of (fx.turns as any[]).entries()) {
    const options = fill(t.options);
    await getCostTracker().logUsageWithCost(userId, fill(t.model), t.input, t.output, { agentId: String(i), ...options });
  }
  await closeDb();
  return {};
}

async function stats() {
  const { initializeDb, closeDb } = await import('@/db/postgres');
  const { initializeStorage } = await import('@/db/storage');
  const { getCostTracker } = await import('@/models/cost-tracker');
  const [userId, sessionId, since] = args;
  await initializeDb();
  initializeStorage({ mode: 'embedded' });
  const t = getCostTracker();
  const out = {
    user: await t.getUserStats(userId),
    userSince: await t.getUserStats(userId, new Date(since)),
    byModel: await t.getUserStatsByModel(userId),
    byModelSince: await t.getUserStatsByModel(userId, new Date(since)),
    daily: await t.getDailyUsage(userId, 30),
    daily3: await t.getDailyUsage(userId, 3),
    session: await t.getSessionStats(sessionId),
    global: await t.getGlobalStats(),
    globalSince: await t.getGlobalStats(new Date(since)),
    nobody: await t.getUserStats('00000000-0000-0000-0000-00000000dead'),
  };
  await closeDb();
  return out;
}

async function pure() {
  const { applyProviderSettings } = await import('@/models/provider-options');
  const { resolveModelKey } = await import('@/models/model-key');
  const { withSponsor } = await import('@/models/providers/instrumented');
  const { getVault } = await import('@/security/vault');
  const { OpenAIProvider } = await import('@/models/providers/openai-provider');
  const { GrokProvider } = await import('@/models/providers/grok-provider');
  const { MistralProvider } = await import('@/models/providers/mistral-provider');

  const vault = getVault() as any;
  vault.getByName = async (owner: string, name: string) => {
    if ((fx.vaultBroken as string[]).includes(name)) throw new Error(`vault unreadable: ${name}`);
    return fx.vault[`${owner}/${name}`] ?? null;
  };

  const settings = [];
  for (const c of fx.settings as any[]) {
    const prev = process.env.ANTHROPIC_NATIVE_MESSAGES;
    process.env.ANTHROPIC_NATIVE_MESSAGES = c.anthropicNative === false ? '0' : '1';
    const options: any = {
      model: c.model, messages: [], maxTokens: c.maxTokens, extraBody: c.extraBody, cachePolicy: c.cachePolicy,
      sessionId: c.sessionId, userId: c.userId,
      tools: (c.tools ?? []).map((name: string) => ({ type: 'function', function: { name, description: name, parameters: TOOLS[name] } })),
    };
    settings.push(await attempt(() => {
      const r = applyProviderSettings(options, c.provider, c.settings);
      return { extraBody: r.extraBody, cachePolicy: r.cachePolicy ?? null, strict: (r.tools ?? []).map((t: any) => t.function.strict === true) };
    }));
    process.env.ANTHROPIC_NATIVE_MESSAGES = prev;
  }

  const keys = [];
  for (const c of fx.keys as any[]) {
    keys.push(await attempt(() => withSponsor(c.sponsor ?? null, () => resolveModelKey(c.row, c.requester))));
  }

  const ctors: Record<string, new () => any> = { openai: OpenAIProvider, grok: GrokProvider, mistral: MistralProvider };
  const providerKeys = [];
  for (const c of fx.providerKeys as any[]) {
    const saved = { ...process.env };
    for (const v of ['OPENAI_API_KEY', 'XAI_API_KEY', 'MISTRAL_API_KEY']) delete process.env[v];
    Object.assign(process.env, c.env);
    providerKeys.push(await attempt(() => new ctors[c.provider]().getApiKey()));
    process.env = saved;
  }
  return { settings, keys, providerKeys };
}

const result = mode === 'turns' ? await turns() : mode === 'stats' ? await stats() : await pure();
console.log(JSON.stringify(result));
// Exit once stdout has drained: under load a pipe holds as little as 8 KiB.
process.stdout.write('', () => process.exit(0));
