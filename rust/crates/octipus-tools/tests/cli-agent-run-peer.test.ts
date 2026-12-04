/**
 * Node side of tests/cli_agent_run_parity.rs: runs each scenario through
 * Node's own CLIAgentWorker.run (src/core/cli-agent-worker.ts) — the real
 * run layer, worker, argument builder, parser and session store — with its
 * repositories, tool executor, detached-child manager, skill registry,
 * inline-UI storage and the run-scoped bridge server mocked, against the fake
 * vendor CLI (tests/fake-cli-worker.sh). Writes one JSON array of traces.
 *
 *   RUN_INPUT=<file> RUN_OUT=<file> npx vitest run -c rust/crates/octipus-tools/tests/cli-agent-run.vitest.config.ts
 *
 * The mocks stand for what RunHost abstracts on the Rust side
 * (rust/crates/octipus-tools/src/cli_agent/agent_run.rs); keep the two in
 * step. Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { appendFileSync, existsSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { test, vi } from 'vitest';

type Scenario = Record<string, any>;

const fx = vi.hoisted(() => ({
  s: {} as Record<string, any>,
  root: '',
  sessions: new Map<string, { id: string; userId: string; context: Record<string, any> }>(),
  log: {} as Record<string, unknown[]>,
  quotaExhausted: false,
  bridge: undefined as any,
  waitCb: undefined as undefined | ((agentId: string, waiting: boolean, requestId?: string) => void),
  pending: [] as Array<{ childId: string; topic: string }>,
  signal: undefined as AbortSignal | undefined,
}));

const SKILL_INDEX = 'Available skills (call `get_skill` with the id to load the full spec):\n- `s1` **Testing** — Write tests first.';

const push = (key: string, value: unknown) => { (fx.log[key] ??= []).push(value); };
const withoutDuration = (o: Record<string, unknown>) => { const { durationMs: _d, ...rest } = o; return rest; };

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
vi.mock('../../../../src/core/cli-runtime-info', async (orig) => ({
  ...(await orig<typeof import('../../../../src/core/cli-runtime-info')>()),
  codexRuntimeInfo: async () => fx.s.codexInfo ?? {},
}));
vi.mock('../../../../src/db/repositories/session-kind', async (orig) => ({ ...(await orig<typeof import('../../../../src/db/repositories/session-kind')>()), isRoomSession: async () => fx.s.room === true }));
vi.mock('../../../../src/config', async (orig) => {
  const real = await orig<typeof import('../../../../src/config')>();
  return { ...real, getConfig: () => { const c = real.getConfig(); return { ...c, agent: { ...c.agent, cliShellGuard: false, promptDumps: true } }; } };
});
vi.mock('../../../../src/db/repositories/session-repository', () => ({
  sessionRepository: {
    findById: async (id: string) => { const row = fx.sessions.get(id); return row ? { ...row, context: structuredClone(row.context) } : undefined; },
    setContextKeyIfGeneration: async (id: string, generation: string, path: string[], value: unknown) => {
      push('sessionWrites', { key: path[1], record: value ?? null });
      const row = fx.sessions.get(id);
      if (!row || (row.context.conversationGeneration ?? row.context.clearedAt ?? '') !== generation) return false;
      const map = { ...row.context.cliSessions };
      if (value === undefined) delete map[path[1]]; else map[path[1]] = value;
      row.context.cliSessions = map;
      return true;
    },
    setContextKey: async (id: string, path: string[], value: unknown) => {
      push('sessionWrites', { key: path[1], record: value ?? null });
      const row = fx.sessions.get(id);
      if (!row) return;
      const map = { ...row.context.cliSessions };
      if (value === undefined) delete map[path[1]]; else map[path[1]] = value;
      row.context.cliSessions = map;
    },
    incrementMessageCount: async () => {},
  },
}));
vi.mock('../../../../src/db/repositories/message-repository', () => ({
  messageRepository: {
    mergeMetadata: async () => {},
    create: async (row: { role: string; content: string }) => {
      push('userMessages', { role: row.role, content: row.content });
      return { id: 'm-user', createdAt: new Date('2001-01-01T00:00:05.000Z') };
    },
    findContextMessages: async () => [],
  },
}));
vi.mock('../../../../src/db/repositories/agent-repository', () => ({
  agentRepository: {
    updateStatus: async (_id: string, patch: Record<string, unknown>) => { push('status', withoutDuration(patch)); },
    mergeMetadata: async (_id: string, patch: Record<string, unknown>) => {
      const { promptComposition: _omitted, ...rest } = patch;
      push('metadata', structuredClone(rest));
    },
  },
}));
vi.mock('../../../../src/db/repositories/audit-repository', () => ({
  auditRepository: {
    logAgentCompleted: async (_u: string, _s: string, _a: string, details: Record<string, unknown>) => { push('audit', { completed: true, ...withoutDuration(details) }); },
    logAgentFailed: async (_u: string, _s: string, _a: string, details: Record<string, unknown>) => { push('audit', { completed: false, ...details }); },
  },
}));
vi.mock('../../../../src/core/agent-task-recorder', () => ({ recordAgentCompletion: async (record: unknown) => { push('completion', record); } }));
vi.mock('../../../../src/db/repositories/work-plan-repository', () => ({
  workPlanRepository: { read: async () => structuredClone(fx.s.workPlan ?? { revision: 0, current: null }) },
}));
vi.mock('../../../../src/security/permissions', () => ({
  getPermissionManager: () => ({
    cancelWaits: () => {},
    onWaitStateChange: (cb: (agentId: string, waiting: boolean, requestId?: string) => void) => { fx.waitCb = cb; return () => { fx.waitCb = undefined; }; },
  }),
}));
vi.mock('../../../../src/core/rooms/access', () => ({ canActInSession: async () => true }));
vi.mock('../../../../src/core/session-history', async (orig) => {
  const { sessionGeneration } = await import('../../../../src/db/schema/sessions');
  return {
    ...(await orig<typeof import('../../../../src/core/session-history')>()),
    withSessionConversation: async <T>(_id: string, fn: () => Promise<T>) => fn(),
    readSessionHistory: async (id: string) => {
      const session = fx.sessions.get(id);
      return { messages: [], generation: sessionGeneration(session?.context as never), session: { context: structuredClone(session?.context) } };
    },
  };
});
vi.mock('../../../../src/core/agent/activity-tools', () => ({ createAgentActivityTools: () => [] }));
vi.mock('../../../../src/tools/tool-discovery', async (orig) => ({ ...(await orig<typeof import('../../../../src/tools/tool-discovery')>()), buildToolDiscoveryHandlers: () => [] }));
vi.mock('../../../../src/skills/registry', () => ({ getSkillRegistry: () => ({ buildPromptSummary: async () => SKILL_INDEX }) }));
vi.mock('../../../../src/skills/discovery', () => ({ fetchActiveSkillIdsForTopic: async () => ['s1'] }));
vi.mock('../../../../src/core/swarm/node-repository', () => ({
  swarmNodeRepository: { markCollected: async (id: string) => { push('detached', { markCollected: id }); } },
}));
vi.mock('../../../../src/core/inline-ui/extract', async (orig) => ({
  ...(await orig<typeof import('../../../../src/core/inline-ui/extract')>()),
  inlineUiRepairMessage: async (text: string) => { push('inlineUi', { repair: text }); return text.includes('octi-ui broken') ? 'SYSTEM: Your reply\'s interactive answer cannot be shown as written.' : null; },
  storeInlineUiBlocks: async (text: string) => { push('inlineUi', { store: text }); return { text: text.replace('[ui-ok]', '[[octi-ui:ui-1|View]]') }; },
}));
vi.mock('../../../../src/core/agent-worker/detached-child-manager', () => ({
  DetachedChildManager: class {
    count() { return fx.pending.length; }
    list() { return fx.pending.map(p => ({ ...p, startedAt: Date.now() })); }
    takeNotices() { const n = fx.s.notices ?? []; fx.s.notices = []; return n; }
    computeAutoCollectTimeoutMs() { return 1234; }
    async collectAll(ms: number) { push('detached', { collectAll: ms }); fx.pending = []; return structuredClone(fx.s.collected ?? []); }
    cancelAll(reason: string) { push('detached', { cancelAll: reason, pending: fx.pending.length }); fx.pending = []; }
    redeliverLast() { push('detached', 'redeliverLast'); return 0; }
    interruptWaits() { push('detached', 'interruptWaits'); }
    registerPendingChild() {}
  },
}));
vi.mock('../../../../src/core/cli-tool-bridge', async (orig) => ({
  ...(await orig<typeof import('../../../../src/core/cli-tool-bridge')>()),
  startCliToolBridge: async (opts: unknown) => {
    fx.bridge = opts;
    push('bridge', 'started');
    return {
      url: 'http://127.0.0.1:4555', key: 'cap-key', toolNames: () => [],
      setApprovalWaiting: (waiting: boolean) => { push('bridge', { approvalWaiting: waiting }); },
      endApprovalWait: (reason: string) => { push('bridge', { endApprovalWait: reason }); return fx.s.bridgeEndsWait === true; },
      close: async () => { push('bridge', 'closed'); },
    };
  },
}));
vi.mock('../../../../src/core/tool-executor', async (orig) => {
  const real = await orig<typeof import('../../../../src/core/tool-executor')>();
  const { emptyCounters } = await import('../../../../src/core/swarm/receipt');
  class FakeExecutor {
    tools = new Map<string, any>();
    toolsDisabled = false;
    remoteHarness = false;
    constructor(_context: unknown, private readonly emit: (type: string, data: unknown) => void, _hooks?: unknown, signal?: AbortSignal) { fx.signal = signal; }
    registerTool(tool: any) { this.tools.set(tool.name, tool); }
    registerTools(tools: any[]) { for (const tool of tools) this.registerTool(tool); }
    getTools() { return this.tools; }
    isToolBlocked() { return false; }
    isExecuting() { return false; }
    getSideEffectCounters() { return structuredClone(fx.s.nativeCounters ?? emptyCounters()); }
    async handleToolCalls(calls: Array<{ id: string; name: string; arguments: Record<string, unknown> }>) {
      const out = [];
      for (const call of calls) {
        push('toolCalls', { name: call.name, arguments: call.arguments });
        const fault = fx.s.toolFaults?.[call.name];
        if (fault) throw fault.approval ? new real.ToolApprovalNotGrantedError(fault.message) : new Error(fault.message);
        try {
          const result = await this.tools.get(call.name).execute(call.arguments);
          this.emit('observation', { results: [{ toolCallId: call.id }] });
          out.push({ role: 'tool', content: String(result), toolCallId: call.id });
        } catch (err) {
          this.emit('observation', { results: [{ toolCallId: call.id, error: (err as Error).message }] });
          out.push({ role: 'tool', content: `Error: ${(err as Error).message}`, toolCallId: call.id });
        }
      }
      return out;
    }
  }
  return { ...real, ToolExecutor: FakeExecutor };
});

import { CLIAgentWorker } from '../../../../src/core/cli-agent-worker';
import { resolveCliMcpEntry } from '../../../../src/core/cli-adapters';

// The approval wait gives up after 5 minutes; the scenarios shorten it.
const realSetTimeout = globalThis.setTimeout;
globalThis.setTimeout = ((fn: (...a: unknown[]) => void, ms?: number, ...args: unknown[]) =>
  realSetTimeout(fn, ms === 5 * 60_000 ? (fx.s.approvalTimeoutMs ?? ms) : ms, ...args)) as typeof setTimeout;

async function act(worker: CLIAgentWorker, agentId: string, t: Record<string, any>): Promise<void> {
  if (t.steer) worker.steer({ role: 'user', content: t.steer, timestamp: new Date() } as never);
  if (t.stop) worker.stop();
  if (t.approval) fx.waitCb?.(agentId, t.approval === 'wait', t.requestId);
  if (t.resolveAfterMs !== undefined) {
    await new Promise(resolve => setTimeout(resolve, t.resolveAfterMs));
    fx.waitCb?.(agentId, false);
  }
  if (t.append) {
    await new Promise(resolve => setTimeout(resolve, t.append.afterMs ?? 0));
    appendFileSync(join(fx.root, t.append.path), `${t.append.line}\n`);
  }
  if (t.sleepMs !== undefined) await new Promise(resolve => setTimeout(resolve, t.sleepMs));
  if (t.stopAfterMs !== undefined) setTimeout(() => worker.stop(), t.stopAfterMs);
  let last: any;
  for (const call of t.bridge ?? []) {
    const args = { ...call.args };
    if (call.ackLast) args.acknowledgeGuidanceIds = JSON.parse(last.content.find((c: { text: string }) => c.text.startsWith('{')).text).guidanceItems.map((i: { id: string }) => i.id);
    try { last = await fx.bridge.execute(call.name, args); push('bridgeCalls', { name: call.name, result: last }); }
    catch (err) { push('bridgeCalls', { name: call.name, error: (err as Error).message }); }
  }
  if (t.touch) writeFileSync(join(fx.root, t.touch), '');
}

async function runScenario(s: Scenario): Promise<Record<string, unknown>> {
  fx.s = structuredClone(s);
  fx.root = join(process.env.RUN_ROOT!, s.name);
  fx.log = {};
  fx.quotaExhausted = false;
  fx.pending = structuredClone(s.detached ?? []);
  process.env.PATH = `${join(fx.root, 'bin')}:${basePath}`;
  const work = join(fx.root, 'work');
  const sessionId = `session-${s.name}`;
  fx.sessions.set(sessionId, { id: sessionId, userId: 'u', context: { devMode: true, projectPath: work, ...(s.sessionContext ?? {}) } });
  const agentId = `agent-${s.name}`;
  const context = {
    space: null, trigger: 'user', funding: 'own', id: agentId, sessionId, userId: 'u', workspaceId: 'w',
    root: s.root !== false, model: s.model, role: s.role ?? 'general', topic: 'general', status: 'idle',
    createdAt: new Date(), updatedAt: new Date(),
    metadata: { ...(s.resumeKey ? { resumeKey: s.resumeKey } : {}), ...(s.inlineUiOffered ? { inlineUiOffered: true } : {}) },
  };
  const worker = new CLIAgentWorker(context as never, {
    maxIterations: s.maxIterations ?? 10, maxTokenBudget: 0, timeout: s.timeoutMs ?? 600_000, contextWindowSize: 32_000,
  } as never);
  for (const tool of s.tools ?? []) worker.registerTool({ ...tool, execute: async () => {
    // A slow tool honours the executor's abort signal, as real tools do.
    const delay = s.toolDelays?.[tool.name];
    if (delay !== undefined) {
      await new Promise<void>((resolve, reject) => {
        const signal = fx.signal!;
        const cancel = () => { clearTimeout(timer); reject(new Error('Tool execution cancelled')); };
        const timer = setTimeout(() => { signal.removeEventListener('abort', cancel); resolve(); }, delay);
        if (signal.aborted) cancel(); else signal.addEventListener('abort', cancel, { once: true });
      });
      push('toolEffects', tool.name);
    }
    return s.toolResults?.[tool.name] ?? 'ok';
  } });
  const w = worker as any;
  const events: unknown[] = [];
  const triggers = [...(s.triggers ?? [])];
  const actions: Promise<void>[] = [];
  worker.onEvent(event => {
    events.push({ type: event.type, data: event.data });
    const text = JSON.stringify(event.data);
    const at = triggers.findIndex(t => text.includes(t.when));
    if (at < 0) return;
    const [t] = triggers.splice(at, 1);
    actions.push(act(worker, agentId, t));
  });
  for (const content of s.systemMessages ?? []) worker.addSystemMessage(content);
  let outcome: Record<string, unknown>;
  try { outcome = { result: await worker.run(s.userMessage) }; }
  catch (err) { outcome = { error: (err as Error).message }; }
  await Promise.all(actions);
  return {
    name: s.name, outcome, events, log: fx.log,
    cliSessions: fx.sessions.get(sessionId)?.context.cliSessions ?? null,
    state: {
      messages: w.messages.filter((m: { role: string }) => m.role !== 'system').map((m: { role: string; content: string }) => ({ role: m.role, content: m.content })),
      steeringQueue: w.steeringQueue.map((m: { role: string; content: string }) => ({ role: m.role, content: m.content })),
      pendingGuidance: w.pendingGuidanceCount(),
      status: context.status, iteration: w.iteration, maxIterations: w.config.maxIterations,
      totalTokens: w.totalTokens, billableTokens: w.billableTokensUsed,
      aborted: w.aborted, runError: w.runError,
    },
    counters: worker.getSideEffectCounters(),
  };
}

const basePath = process.env.PATH ?? '';

test('cli agent run peer', async () => {
  const scenarios = JSON.parse(readFileSync(process.env.RUN_INPUT!, 'utf8')) as Scenario[];
  const traces = [];
  for (const s of scenarios) traces.push(await runScenario(s));
  const entry = resolveCliMcpEntry();
  const helper = entry.replace(/index\.js$/, 'agent-bridge-client.js');
  writeFileSync(process.env.RUN_OUT!, JSON.stringify({ node: process.execPath, entry, helper, helperBuilt: existsSync(helper), traces }));
});
