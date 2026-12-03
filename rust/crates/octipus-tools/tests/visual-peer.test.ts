/**
 * Node side of tests/visual_parity.rs: runs the ops in VISUAL_OPS through
 * VisualTool's own handlers (src/tools/visual/index.ts), the real
 * VisualAnalyzer, ScreenshotCapture (Playwright on the Chromium in
 * CHROMIUM), egress proxy, browser bridge and `resolveMedia('see')`, against
 * the fixture pages (tests/browser-fixture.py); writes one JSON array of
 * answers to VISUAL_OUT.
 *
 *   VISUAL_OPS=<file> VISUAL_OUT=<file> CHROMIUM=<path> FIXTURE_PORT=<n> \
 *   npx vitest run -c rust/crates/octipus-tools/tests/visual.vitest.config.ts
 *
 * The fake vision provider is `getLiteLLMClient().complete`: it records each
 * request (model, messages, temperature) and answers the op env's next
 * reply (`{ error }` throws). The registry's rows and the protection answer
 * are the op's `#env`, as in tests/vision-peer.test.ts. The fixture names
 * (*.test) resolve as in tests/browser-peer.test.ts. `#session` sets the
 * egress policy and whether Playwright's browsers are missing (launch throws
 * Playwright's "Executable doesn't exist"). A fake extension answers on the
 * real bridge after `#connect`; its commands are recorded.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readFileSync, writeFileSync } from 'node:fs';
import { test, vi } from 'vitest';

type Env = { topics?: Record<string, unknown>; default?: unknown; localError?: string; replies?: unknown[] };
const fx = vi.hoisted(() => ({
  hosts: { 'site.test': ['127.0.0.1'], 'other.test': ['127.0.0.1'], 'denied.test': ['127.0.0.1'], 'rebind.test': ['127.0.0.1'], 'private.test': ['127.0.0.2'] } as Record<string, string[]>,
  env: {} as { topics?: Record<string, unknown>; default?: unknown; localError?: string; replies?: unknown[] },
  calls: [] as unknown[],
  ext: [] as unknown[],
  missing: false,
}));

vi.mock('playwright', async (orig) => {
  const real = await orig<typeof import('playwright')>();
  const HOST_RULES = '--host-resolver-rules=MAP private.test 127.0.0.2, MAP rebind.test 127.0.0.2, MAP *.test 127.0.0.1';
  return {
    ...real,
    chromium: {
      launch: async (o: { args?: string[] } = {}) => {
        if (fx.missing) throw new Error("browserType.launch: Executable doesn't exist at /missing/chrome");
        return real.chromium.launch({ ...o, executablePath: process.env.CHROMIUM, args: [...(o.args ?? []), HOST_RULES] });
      },
    },
  };
});
vi.mock('../../../../src/utils/sanitize', async (orig) => {
  const real = await orig<typeof import('../../../../src/utils/sanitize')>();
  const isPrivate = (ip: string) => ip !== '127.0.0.1' && real.isPrivateIP(ip);
  const literal = (h: string) => /^\d+\.\d+\.\d+\.\d+$/.test(h) || h.includes(':');
  return {
    ...real,
    assertPublicAddress: (ip: string | null | undefined) => (!ip ? { ok: true } : isPrivate(ip) ? { ok: false, reason: `Connected to private/reserved IP ${ip}` } : { ok: true }),
    validateExternalUrl: async (url: string) => {
      let parsed: URL;
      try { parsed = new URL(url); } catch { return { valid: false, reason: 'Invalid URL' }; }
      const host = parsed.hostname.toLowerCase().replace(/^\[|\]$/g, '');
      if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return real.validateExternalUrl(url);
      if (literal(host)) return isPrivate(host) ? { valid: false, reason: `IP ${host} is in a private/reserved range` } : { valid: true };
      const addresses = fx.hosts[host];
      if (!addresses) return real.validateExternalUrl(url);
      const bad = addresses.find(isPrivate);
      return bad ? { valid: false, reason: `IP ${bad} is in a private/reserved range` } : { valid: true, addresses };
    },
  };
});
vi.mock('../../../../src/security/browser-egress', async (orig) => {
  const real = await orig<typeof import('../../../../src/security/browser-egress')>();
  return { ...real, browserEgressFor: (subject?: Parameters<typeof real.browserEgressFor>[0]) => real.browserEgressFor(subject, { resolve: async (h: string) => fx.hosts[h] ?? [] }) };
});
vi.mock('../../../../src/models/model-registry', () => ({
  getModelRegistry: () => ({
    getModelForTopic: async (lane: string) => fx.env.topics?.[lane] ?? null,
    getDefaultModel: async () => fx.env.default ?? null,
  }),
}));
vi.mock('../../../../src/core/protection/routing', () => {
  class ProtectionRoutingError extends Error {}
  return {
    ProtectionRoutingError,
    localRowInstead: async (row: unknown) => {
      if (fx.env.localError) throw new ProtectionRoutingError(fx.env.localError);
      return row;
    },
  };
});
vi.mock('../../../../src/core/agent/model-selector', () => ({ modelCandidates: async () => ({ defaultModel: null, rows: [] }) }));
vi.mock('../../../../src/models/litellm-client', () => ({
  getLiteLLMClient: () => ({
    complete: async (o: { model: string; messages: Array<{ role: string; content: string }>; temperature?: number }) => {
      fx.calls.push({ model: o.model, messages: o.messages.map((m) => ({ role: m.role, content: m.content })), temperature: o.temperature });
      const reply = fx.env.replies?.shift() as { error?: string; content?: string | null } | undefined;
      if (reply?.error) throw new Error(reply.error);
      return { content: reply?.content ?? null };
    },
  }),
}));

const port = process.env.FIXTURE_PORT as string;
const PNG = 'iVBORw0KGgoAAAANSUhEUgAAAB4AAAAUCAIAAAAVyRqTAAAACXBIWXMAAAPoAAAD6AG1e1JrAAAAKElEQVQ4jWNgWMVAK8QwajTDaIAwjKaQVaNZhmG0DGEYLVRXDalaBgCsNI6A9GegowAAAABJRU5ErkJggg==';

type Op = { tool: string; args?: Record<string, unknown>; policy?: unknown; missing?: boolean; env?: Env };

test('visual peer', async () => {
  const { BaseTool } = await import('../../../../src/tools/base-tool');
  const { getBrowserBridge } = await import('../../../../src/api/browser-bridge');
  const { withEgressSubject } = await import('../../../../src/security/egress-policy');
  const { DEFAULT_EGRESS_POLICY, egressPolicySchema } = await import('../../../../src/shared/egress-policy');
  const { getConfig } = await import('../../../../src/config');
  const { VisualTool } = await import('../../../../src/tools/visual');

  type Execute = (args: Record<string, unknown>, context: unknown) => Promise<unknown>;
  const handlers = new Map<string, { description: string; parameters: Record<string, unknown>; execute: Execute; options?: { permissionAction?: string } }>();
  (BaseTool.prototype as unknown as { registerTool: unknown }).registerTool = function (name: string, description: string, parameters: Record<string, unknown>, execute: Execute, options?: { permissionAction?: string }) {
    handlers.set(name, { description, parameters, execute, options });
  };
  await new VisualTool().initialize();

  const bridge = getBrowserBridge();
  const fakeExtension = {
    send(frame: string) {
      const { id, command, params } = JSON.parse(frame) as { id: string; command: string; params: Record<string, unknown> };
      fx.ext.push({ command, params });
      const result = command === 'screenshot'
        ? { image: `data:image/png;base64,${PNG}`, tabId: 7, url: 'https://ext.example/', title: 'Ext' }
        : { ok: true };
      setImmediate(() => bridge.handleResult(id, result));
    },
    close() {},
  };

  const security = getConfig().security as { egressPolicy: unknown };
  let policy: unknown = null;
  const fill = (v: unknown): unknown => {
    if (typeof v === 'string') return v.replaceAll('{P}', port);
    if (Array.isArray(v)) return v.map(fill);
    if (v && typeof v === 'object') return Object.fromEntries(Object.entries(v).map(([k, x]) => [k, fill(x)]));
    return v;
  };

  const answers: unknown[] = [];
  for (const op of JSON.parse(readFileSync(process.env.VISUAL_OPS as string, 'utf8')) as Op[]) {
    switch (op.tool) {
      case '#manifest':
        answers.push([...handlers].map(([name, h]) => ({ name, description: h.description, parameters: h.parameters, action: h.options?.permissionAction })));
        continue;
      case '#session':
        policy = op.policy ?? null;
        fx.missing = op.missing ?? false;
        answers.push({ session: true });
        continue;
      case '#env':
        fx.env = structuredClone(op.env ?? {});
        answers.push({ env: true });
        continue;
      case '#connect':
        bridge.registerConnection(fakeExtension, {});
        answers.push({ connected: true });
        continue;
      case '#disconnect':
        bridge.handleDisconnect();
        answers.push({ connected: false });
        continue;
      case '#log':
        answers.push({ log: await (await fetch(`http://127.0.0.1:${port}/__log`)).json() });
        continue;
    }
    const h = handlers.get(op.tool);
    if (!h) { answers.push({ error: `no handler ${op.tool}` }); continue; }
    const args = fill(op.args ?? {}) as Record<string, unknown>;
    const answer: Record<string, unknown> = { action: h.options?.permissionAction };
    const required = (h.parameters.required as string[]).filter((n) => args[n] == null);
    if (required.length) {
      answer.result = { error: `Missing required parameter${required.length > 1 ? 's' : ''}: ${required.join(', ')}` };
    } else {
      const context = { id: 'agent-1', userId: '11111111-2222-3333-4444-555555555555', sessionId: 's1', role: 'general', workspaceId: null, metadata: {} };
      security.egressPolicy = policy ? egressPolicySchema.parse(policy) : DEFAULT_EGRESS_POLICY;
      const run = () => h.execute(args, context);
      try {
        answer.result = await (policy ? withEgressSubject({ tool: 'visual', userId: context.userId }, run) : run());
      } catch (err) {
        answer.error = err instanceof Error ? err.message : String(err);
      }
    }
    answer.calls = fx.calls.splice(0);
    answer.ext = fx.ext.splice(0);
    answers.push(JSON.parse(JSON.stringify(answer)));
  }
  writeFileSync(process.env.VISUAL_OUT as string, JSON.stringify(answers));
}, 300_000);
