/**
 * Node side of tests/voice_parity.rs: runs the ops in VOICE_OPS through
 * VoiceCallTool's own handlers (src/tools/voice/index.ts) and writes one
 * JSON array of answers to VOICE_OUT.
 *
 *   VOICE_OPS=<file> VOICE_OUT=<file> \
 *     npx vitest run -c rust/crates/octipus-tools/tests/voice.vitest.config.ts
 *
 * `getTelephonyProvider`, `getCallManager` and the settings service are the
 * fake both sides share (its twin is `Host` in tests/voice_parity.rs): the
 * op's `env` names the provider (or that it is missing or throws), the
 * session `initiateCall` returns or its error, `endCall`'s error, the calls
 * already held, and what happens while `waitForEnd` waits (status events with
 * their times, the conversation history, the call vanishing). Status changes
 * follow `CallManager.updateStatus` (answeredAt, endedAt). Every service call
 * is logged. Each answer is `{ action, result | error, log, calls }`, `calls`
 * being the manager's records after the op (times as epoch ms).
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readFileSync, writeFileSync } from 'node:fs';
import { test, vi } from 'vitest';

type Session = {
  id: string; provider: string; providerCallId: string; direction: string; from: string; to: unknown;
  status: string; startedAt: Date; answeredAt?: Date; endedAt?: Date; metadata: Record<string, unknown>;
};
type Plain = { id: string; providerCallId: string; status: string; startedAt: number; answeredAt?: number; endedAt?: number; metadata?: Record<string, unknown> };
type Env = {
  provider?: string | null; providerError?: string;
  publicUrl?: unknown; publicUrlError?: string; apiPort?: string;
  session?: Plain; initiateError?: string; endError?: string;
  calls?: Plain[]; events?: Array<{ status: string; at: number }>; history?: unknown; vanish?: boolean; now?: number;
};
const state = vi.hoisted(() => ({ env: {} as Env, log: [] as unknown[], calls: new Map<string, Session>() }));

const FINAL = new Set(['ended', 'failed', 'busy', 'no-answer']);
const toSession = (p: Plain, provider: string, to: unknown): Session => ({
  id: p.id, provider, providerCallId: p.providerCallId, direction: 'outbound', from: '+10000000000', to, status: p.status,
  startedAt: new Date(p.startedAt), ...(p.answeredAt != null ? { answeredAt: new Date(p.answeredAt) } : {}),
  ...(p.endedAt != null ? { endedAt: new Date(p.endedAt) } : {}), metadata: { ...(p.metadata ?? {}) },
});
const plain = (s: Session) => ({
  id: s.id, providerCallId: s.providerCallId, status: s.status, startedAt: s.startedAt.getTime(),
  answeredAt: s.answeredAt?.getTime() ?? null, endedAt: s.endedAt?.getTime() ?? null, metadata: s.metadata,
});
// CallManager.updateStatus's rules, at a given time.
const setStatus = (s: Session, status: string, at: number) => {
  if (s.status === status) return;
  s.status = status;
  if ((status === 'answered' || status === 'active') && !s.answeredAt) s.answeredAt = new Date(at);
  if (FINAL.has(status) && !s.endedAt) s.endedAt = new Date(at);
};

vi.mock('../../../../src/voice/telephony', () => ({
  getTelephonyProvider: async () => {
    state.log.push({ op: 'provider' });
    if (state.env.providerError) throw new Error(state.env.providerError);
    const name = state.env.provider;
    if (!name) return null;
    return {
      name,
      initiateCall: async (o: { to: unknown; message: unknown; mode: unknown; webhookUrl: string }) => {
        state.log.push({ op: 'initiate', to: o.to, message: o.message, mode: o.mode, webhookUrl: o.webhookUrl, keys: Object.keys(o) });
        if (state.env.initiateError) throw new Error(state.env.initiateError);
        return toSession(state.env.session as Plain, name, o.to);
      },
      endCall: async (id: string) => {
        state.log.push({ op: 'end', providerCallId: id });
        if (state.env.endError != null) throw new Error(state.env.endError);
      },
    };
  },
  getCallManager: () => ({
    create: (s: Session) => { state.log.push({ op: 'create', session: structuredClone(plain(s)) }); state.calls.set(s.id, s); },
    // A non-string id never matches a call (the real manager's Map has string keys);
    // Rust does not look it up, so only string lookups are logged (recorded deviation).
    get: (id: string) => { if (typeof id === 'string') state.log.push({ op: 'get', id }); return state.calls.get(id); },
    updateStatus: (id: string, status: string) => {
      state.log.push({ op: 'update', id, status });
      const s = state.calls.get(id);
      if (s) setStatus(s, status, state.env.now ?? 0);
    },
    waitForEnd: async (id: string, timeoutMs: number) => {
      state.log.push({ op: 'wait', id, timeoutMs });
      if (state.env.vanish) { state.calls.delete(id); return undefined; }
      const s = state.calls.get(id);
      if (!s) return undefined;
      for (const e of state.env.events ?? []) setStatus(s, e.status, e.at);
      if (state.env.history !== undefined) s.metadata.conversationHistory = state.env.history;
      return s.status;
    },
  }),
}));
vi.mock('../../../../src/config/settings-service', () => ({
  getSettingsService: () => ({
    get: async (key: string) => {
      state.log.push({ op: 'setting', key });
      if (state.env.publicUrlError) throw new Error(state.env.publicUrlError);
      return state.env.publicUrl ?? null;
    },
  }),
}));

test('voice peer', async () => {
  const { BaseTool } = await import('../../../../src/tools/base-tool');
  const { VoiceCallTool } = await import('../../../../src/tools/voice');

  type Execute = (args: Record<string, unknown>, context: unknown) => Promise<unknown>;
  const handlers = new Map<string, { description: string; parameters: Record<string, unknown>; execute: Execute; options?: { permissionAction?: string } }>();
  (BaseTool.prototype as unknown as { registerTool: unknown }).registerTool = function (name: string, description: string, parameters: Record<string, unknown>, execute: Execute, options?: { permissionAction?: string }) {
    handlers.set(name, { description, parameters, execute, options });
  };
  const tool = new VoiceCallTool();
  await tool.initialize();

  const answers: unknown[] = [];
  const ops = JSON.parse(readFileSync(process.env.VOICE_OPS as string, 'utf8')) as Array<{ tool: string; args: Record<string, unknown>; env?: Env }>;
  for (const op of ops) {
    if (op.tool === '#manifest') {
      answers.push({
        handlers: [...handlers].map(([name, h]) => ({ name, description: h.description, parameters: h.parameters, action: h.options?.permissionAction ?? name })),
        permissions: tool.getManifest().permissions,
      });
      continue;
    }
    const h = handlers.get(op.tool);
    if (!h) { answers.push({ error: `no handler ${op.tool}` }); continue; }
    state.env = op.env ?? {};
    state.log = [];
    state.calls = new Map((state.env.calls ?? []).map((c) => [c.id, toSession(c, state.env.provider ?? 'twilio', '+15550000000')]));
    if (state.env.apiPort != null) process.env.API_PORT = state.env.apiPort; else delete process.env.API_PORT;
    const answer: Record<string, unknown> = { action: h.options?.permissionAction ?? op.tool };
    const required = (h.parameters.required as string[]).filter((n) => op.args[n] == null);
    if (required.length) {
      answer.result = { error: `Missing required parameter${required.length > 1 ? 's' : ''}: ${required.join(', ')}` };
    } else {
      try {
        answer.result = await h.execute(op.args, { id: 'agent-1', userId: 'u1', sessionId: 's1', role: 'general', metadata: {} });
      } catch (err) {
        answer.error = err instanceof Error ? err.message : String(err);
      }
    }
    answer.log = state.log;
    answer.calls = [...state.calls.values()].map(plain);
    answers.push(JSON.parse(JSON.stringify(answer)));
  }
  delete process.env.API_PORT;
  writeFileSync(process.env.VOICE_OUT as string, JSON.stringify(answers));
}, 120_000);
