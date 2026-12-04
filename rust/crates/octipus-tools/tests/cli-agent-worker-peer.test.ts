/**
 * Node side of tests/cli_agent_worker_parity.rs: runs each scenario through
 * Node's own CLIAgentWorker.executeCLI (src/core/cli-agent-worker.ts) — the
 * real worker class, argument builder, parser, session store and steering
 * code — with its repositories and services mocked, against the fake vendor
 * CLI (tests/fake-cli-worker.sh). Writes one JSON array of traces.
 *
 *   WORKER_INPUT=<file> WORKER_OUT=<file> npx vitest run -c rust/crates/octipus-tools/tests/cli-agent-worker.vitest.config.ts
 *
 * The mocks stand for what WorkerHost abstracts on the Rust side
 * (rust/crates/octipus-tools/src/cli_agent/worker.rs); keep the two in step.
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { existsSync, readdirSync, readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test, vi } from 'vitest';

type Scenario = Record<string, any>;
type Log = Record<string, unknown[]>;

const fx = vi.hoisted(() => ({
  s: {} as Record<string, any>,
  root: '',
  sessions: new Map<string, { id: string; userId: string; workspaceId?: string; context: Record<string, any> }>(),
  log: {} as Record<string, unknown[]>,
  quotaExhausted: false,
}));

const push = (key: string, value: unknown) => { (fx.log[key] ??= []).push(value); };

vi.mock('../../../../src/models/model-registry', () => ({
  getModelRegistry: () => ({
    getModel: async () => ({ name: 'cli-row', provider: 'cli', modelId: fx.s.model, metadata: { cliAgent: fx.s.settings ?? {} } }),
    getModelByModelId: async () => null,
  }),
}));
vi.mock('../../../../src/models/providers/instrumented', async (orig) => ({
  ...(await orig<typeof import('../../../../src/models/providers/instrumented')>()),
  assertRowServesCall: async () => {},
  recordProviderUsage: async (opts: { modelConfigName?: string }, _provider: string, result: { model: string; usage: unknown }, incomplete?: boolean) => {
    push('usage', { record: { model: result.model, usage: result.usage, ...(opts.modelConfigName ? { modelConfigName: opts.modelConfigName } : {}) }, incomplete: !!incomplete });
  },
}));
vi.mock('../../../../src/core/protection/routing', async (orig) => ({ ...(await orig<typeof import('../../../../src/core/protection/routing')>()), assertMayLeave: async () => {} }));
vi.mock('../../../../src/models/quota-tracker', () => ({
  cliQuotaKey: (provider: string, owner: { userId: string } | null) => owner ? `${provider}:user:${owner.userId}` : provider,
  getQuotaTracker: () => ({
    getStatus: async () => ({ exhausted: fx.quotaExhausted, resetsAt: fx.s.quotaResetsAt ? new Date(fx.s.quotaResetsAt) : undefined }),
    markExhausted: async (key: string, resetsAt?: Date) => { push('quota', { key, resetsAt: resetsAt?.toISOString() ?? null }); },
  }),
}));
vi.mock('../../../../src/security/spend-budgets', () => ({ checkSpend: async () => {} }));
vi.mock('../../../../src/security/egress-coverage', async (orig) => ({ ...(await orig<typeof import('../../../../src/security/egress-coverage')>()), cliNativeToolsRefusal: () => null }));
vi.mock('../../../../src/security/credential-redaction', async (orig) => ({
  ...(await orig<typeof import('../../../../src/security/credential-redaction')>()),
  redactAgentDiagnostics: async (_u: string, _w: string, data: unknown) => data,
}));
vi.mock('../../../../src/security/environment-credentials', async () => {
  const { redactCredentialData } = await import('../../../../src/security/credential-redaction');
  return {
    MIN_INHERITED_SECRET_LENGTH: 8,
    environmentCredentialOptions: async (_c: unknown, options: { env?: Record<string, string> }) => ({
      options: { ...options, env: { ...options.env } },
      maskError: (e: unknown) => e,
      mask: <R>(v: R): R => ((fx.s.secrets ?? []).length ? redactCredentialData(v, fx.s.secrets) as R : v),
    }),
  };
});
vi.mock('../../../../src/security/environment-identity', async (orig) => ({
  ...(await orig<typeof import('../../../../src/security/environment-identity')>()),
  nativeCliEnvironment: (_c: unknown, env: Record<string, string>) => env,
}));
// openSpaceToolHome's principal, token and member lookups are the caller's on
// the Rust side (SpaceRun); the tool home itself is the real one.
vi.mock('../../../../src/security/space-tool-env', async (orig) => {
  const real = await orig<typeof import('../../../../src/security/space-tool-env')>();
  return { ...real, openSpaceToolHome: async (c: { space: { workspaceId: string } }) =>
    real.createSpaceToolHome(c.space.workspaceId, { githubToken: fx.s.space.mayWrite ? fx.s.space.token ?? null : null, ...(fx.s.space.author ? { author: fx.s.space.author } : {}) }) };
});
vi.mock('../../../../src/security/build-caches', () => ({ personalBuildCaches: () => ({ paths: [], env: {} }) }));
vi.mock('../../../../src/security/flow-guard', async (orig) => ({
  ...(await orig<typeof import('../../../../src/security/flow-guard')>()),
  observeFlow: (_s: string, o: { toolId: string; action: string; args?: unknown }) => { push('flow', { toolId: o.toolId, action: o.action, args: o.args ?? null }); },
}));
vi.mock('../../../../src/core/cli-executable', () => ({ configuredCliBinary: (b: string) => join(fx.root, 'bin', b) }));
vi.mock('../../../../src/core/cli-permissions', () => ({
  answerCliPermissionRequest: async (event: { request_id?: string }) => {
    if (fx.s.permissionError) throw new Error(fx.s.permissionError);
    return { type: 'control_response', response: { subtype: 'success', request_id: event.request_id, response: fx.s.permission ?? { behavior: 'deny', message: 'no' } } };
  },
}));
vi.mock('../../../../src/core/agent/service', () => ({
  getAgentService: () => ({ sendStatusUpdate: async (text: string, _c: unknown, kind: string, _x: unknown, generation: string) => { push('commentary', { text, kind, generation }); } }),
}));
vi.mock('../../../../src/core/prompt-dumps', () => ({ writePromptDump: (name: string, body: string) => { push('dumps', { name, body }); } }));
vi.mock('../../../../src/core/cli-runtime-info', () => ({
  codexRuntimeInfo: async () => fx.s.codexInfo ?? {},
  codexContextReader: () => async () => undefined,
}));
vi.mock('../../../../src/db/repositories/session-kind', async (orig) => ({ ...(await orig<typeof import('../../../../src/db/repositories/session-kind')>()), isRoomSession: async () => fx.s.room === true }));
vi.mock('../../../../src/config', async (orig) => {
  const real = await orig<typeof import('../../../../src/config')>();
  return { ...real, getConfig: () => { const c = real.getConfig(); return { ...c, agent: { ...c.agent, cliShellGuard: false, promptDumps: true } }; } };
});
vi.mock('../../../../src/db/repositories/session-repository', () => ({
  sessionRepository: {
    findById: async (id: string) => { const row = fx.sessions.get(id); return row ? { ...row, context: structuredClone(row.context) } : undefined; },
    setContextKey: async (id: string, path: string[], value: unknown) => {
      push('sessionWrites', { key: path[1], record: value ?? null });
      const row = fx.sessions.get(id);
      if (!row) return;
      const map = { ...row.context.cliSessions };
      if (value === undefined) delete map[path[1]]; else map[path[1]] = value;
      row.context.cliSessions = map;
    },
    setContextKeyIfGeneration: async (id: string, generation: string, path: string[], value: unknown) => {
      push('sessionWrites', { key: path[1], record: value ?? null });
      const row = fx.sessions.get(id);
      if (!row || (row.context.conversationGeneration ?? row.context.clearedAt ?? '') !== generation) return false;
      const map = { ...row.context.cliSessions };
      if (value === undefined) delete map[path[1]]; else map[path[1]] = value;
      row.context.cliSessions = map;
      return true;
    },
    incrementMessageCount: async () => {},
  },
}));
vi.mock('../../../../src/db/repositories/message-repository', () => ({
  messageRepository: {
    mergeMetadata: async () => {},
    findContextMessages: async (_id: string, _cleared?: string, after?: { createdAt: string }) =>
      (fx.s.contextRows ?? []).filter((r: { createdAt: string }) => !after || r.createdAt > after.createdAt)
        .map((r: { id: string; role: string; content: string; createdAt: string }) => ({ ...r, createdAt: new Date(r.createdAt), metadata: {} })),
  },
}));
vi.mock('../../../../src/db/repositories/agent-repository', () => ({
  agentRepository: {
    updateStatus: async () => {},
    mergeMetadata: async (_id: string, patch: Record<string, unknown>) => {
      const { promptComposition: _omitted, ...rest } = patch;
      push('metadata', structuredClone(rest));
    },
  },
}));
vi.mock('../../../../src/security/permissions', () => ({ getPermissionManager: () => ({ cancelWaits: () => {}, onWaitStateChange: () => () => {} }) }));

import { CLIAgentWorker } from '../../../../src/core/cli-agent-worker';
import { releaseCliSessions } from '../../../../src/core/cli-session-store';
import { resolveCliMcpEntry } from '../../../../src/core/cli-adapters';
import { sessionGeneration } from '../../../../src/db/schema/sessions';

async function runScenario(s: Scenario): Promise<Record<string, unknown>> {
  fx.s = s;
  fx.root = join(process.env.WORKER_ROOT!, s.name);
  fx.log = {};
  fx.quotaExhausted = s.quotaExhausted === true;
  // Codex MCP discovery runs `codex` from PATH: the scenario's fake first.
  process.env.PATH = `${join(fx.root, 'bin')}:${basePath}`;
  const work = join(fx.root, 'work');
  const sessionId = `session-${s.name}`;
  // A space session belongs to the space's workspace (WorkspaceFS.forSession).
  fx.sessions.set(sessionId, { id: sessionId, userId: 'u', ...(s.space ? { workspaceId: s.space.workspaceId } : {}), context: { devMode: true, projectPath: work, ...(s.sessionContext ?? {}) } });
  const context = {
    space: s.space ? { workspaceId: s.space.workspaceId, role: 'member', scope: null } : null, trigger: 'user', funding: 'own', id: `agent-${s.name}`, sessionId, userId: 'u', workspaceId: 'w',
    root: s.root !== false, model: s.model, role: s.role ?? 'general', topic: 'general', status: 'running',
    createdAt: new Date(), updatedAt: new Date(), metadata: { ...(s.resumeKey ? { resumeKey: s.resumeKey } : {}) },
  };
  const worker = new CLIAgentWorker(context as never, {
    maxIterations: s.maxIterations ?? 10, maxTokenBudget: s.maxTokenBudget ?? 0, timeout: s.timeoutMs ?? 60_000, contextWindowSize: s.contextWindowSize ?? 32_000,
  } as never);
  for (const tool of s.tools ?? []) worker.registerTool({ ...tool, execute: async () => '' });
  const w = worker as any;
  const events: unknown[] = [];
  const triggers = [...(s.triggers ?? [])];
  worker.onEvent(event => {
    events.push({ type: event.type, data: event.data });
    const text = JSON.stringify(event.data);
    const at = triggers.findIndex(t => text.includes(t.when));
    if (at < 0) return;
    const [t] = triggers.splice(at, 1);
    if (t.steer) worker.steer({ role: 'user', content: t.steer, timestamp: new Date() } as never);
    if (t.stop) worker.stop();
  });
  w.systemMessages = [...(s.systemMessages ?? [])];
  w.messages = (s.systemMessages ?? []).map((content: string) => ({ role: 'system', content, timestamp: new Date() }));
  w.generation = sessionGeneration(fx.sessions.get(sessionId)?.context);
  // The bridge's tool list is all a muse run reads from it (prepareMuseHome).
  if (s.bridgeTools) w.bridge = { toolNames: () => s.bridgeTools };
  if (s.connection) w.connection = { url: 'http://127.0.0.1:4555', key: 'cap-key', conversationId: sessionId, planMode: false, maxIterations: s.maxIterations ?? 10 };
  // Node's steering-interrupt acknowledgement timeout is a fixed 30 s; the
  // scenario shortens it (Rust: WorkerSetup.interrupt_ack).
  const realSetTimeout = globalThis.setTimeout;
  if (s.interruptAckMs) {
    globalThis.setTimeout = ((fn: () => void, ms?: number, ...rest: unknown[]) =>
      realSetTimeout(fn, ms === 30_000 ? s.interruptAckMs : ms, ...rest)) as typeof setTimeout;
  }
  // run() starts the active clock; without it the hard timeout reads 0 as the start.
  w.runStartedAt = Date.now();
  const turns: unknown[] = [];
  for (const turn of s.turns) {
    w.turnStart = w.messages.length;
    for (const m of turn.messages) w.messages.push({ ...m, timestamp: new Date() });
    w.userCursor = turn.userCursor;
    try {
      const result = await w.executeCLI();
      turns.push({ result });
      w.messages.push({ role: 'assistant', content: result, timestamp: new Date() });
    } catch (err) {
      const e = err as Error & { cliDiagnostics?: unknown; metadata?: { resetsAt?: string } };
      turns.push({ error: { name: e.name, message: e.message,
        ...(e.metadata?.resetsAt !== undefined ? { resetsAt: e.metadata.resetsAt } : {}),
        ...(e.cliDiagnostics ? { diagnostics: e.cliDiagnostics } : {}) } });
    }
  }
  globalThis.setTimeout = realSetTimeout;
  // run()'s finally: the last launch's muse home and config files go.
  w.launchCleanup?.();
  w.launchCleanup = undefined;
  releaseCliSessions(context.id);
  const counters = w.parser?.getSideEffectCounters() ?? null;
  return {
    name: s.name, turns, events, log: fx.log,
    cliSessions: fx.sessions.get(sessionId)?.context.cliSessions ?? null,
    state: {
      messages: w.messages.filter((m: { role: string }) => m.role !== 'system').map((m: { role: string; content: string }) => ({ role: m.role, content: m.content })),
      steeringQueue: w.steeringQueue.map((m: { role: string; content: string }) => ({ role: m.role, content: m.content })),
      iteration: w.iteration, maxIterations: w.config.maxIterations, totalTokens: w.totalTokens, billableTokens: w.billableTokensUsed,
      aborted: w.aborted, budgetExceeded: w.budgetExceeded, abortReason: w.abortReason, runError: w.runError,
      metadata: { cliRun: context.metadata.cliRun ?? null, cliContext: (context.metadata as Record<string, unknown>).cliContext ?? null },
      diagnostics: worker.getExecutionDiagnostics(),
    },
    counters,
    tmpLeft: tmpLeft(),
  };
}

/** Per-launch vendor scratch (muse home, VIBE_HOME, grok home) left in `<tmp>/octipus-cli`. */
function tmpLeft(): string[] {
  const dir = join(tmpdir(), 'octipus-cli');
  return existsSync(dir) ? readdirSync(dir).filter(n => /^(?:muse-home|vibe-home|grok)-/.test(n)).sort() : [];
}

const basePath = process.env.PATH ?? '';

test('cli agent worker peer', async () => {
  const scenarios = JSON.parse(readFileSync(process.env.WORKER_INPUT!, 'utf8')) as Scenario[];
  const traces = [];
  for (const s of scenarios) traces.push(await runScenario(s));
  writeFileSync(process.env.WORKER_OUT!, JSON.stringify({ node: process.execPath, entry: resolveCliMcpEntry(), traces }));
});
