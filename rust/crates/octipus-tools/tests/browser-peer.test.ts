/**
 * Node side of tests/browser_parity.rs: runs the ops in BROWSER_OPS through
 * BrowserTool's own wrapped handlers (src/tools/browser/index.ts) and the
 * real Playwright, egress proxy (src/security/egress-proxy.ts) and
 * keepToolImage, against the fixture pages (tests/browser-fixture.py) and
 * the Chromium in CHROMIUM; writes one JSON array of answers to BROWSER_OUT.
 *
 *   BROWSER_OPS=<file> BROWSER_OUT=<file> CHROMIUM=<path> FIXTURE_PORT=<n> \
 *   WORKSPACE_PATH=<dir> npx vitest run -c rust/crates/octipus-tools/tests/browser.vitest.config.ts
 *
 * The fixture names (*.test) resolve through HOSTS, on both sides: Chromium's
 * host-resolver rules, the SSRF guard and the egress proxy. 127.0.0.1 counts
 * as public (the fixture serves from it); 127.0.0.2 stays private.
 * `rebind.test` resolves public for the guard and private for Chromium (DNS
 * rebinding). Vault Logins and the decision model are the op's `#env`.
 *
 * Ops: `#manifest`, `#session` ({ policy? }: shut the browser down, set the
 * egress policy), `#env` ({ logins?, bound?, answers? }), `#log` (the
 * fixture's request log) and tool calls ({ tool, args, ctx? }). `{P}` in an
 * argument is the fixture port, `{page:N}` the N-th page id answered.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readFileSync, writeFileSync } from 'node:fs';
import { test, vi } from 'vitest';

const fx = vi.hoisted(() => ({
  hosts: { 'site.test': ['127.0.0.1'], 'other.test': ['127.0.0.1'], 'denied.test': ['127.0.0.1'], 'rebind.test': ['127.0.0.1'], 'private.test': ['127.0.0.2'] } as Record<string, string[]>,
  logins: {} as Record<string, { origin: string; username: string; password: string }>,
  bound: false,
  answers: null as unknown,
  decided: [] as unknown[],
}));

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
vi.mock('../../../../src/security/vault', () => ({
  getVault: () => ({
    getLoginAuthorized: async (_ctx: unknown, name: string, origin: string) => {
      const l = fx.logins[name];
      return l && l.origin === origin ? { username: l.username, password: l.password } : null;
    },
  }),
}));
vi.mock('../../../../src/models/decision', () => ({
  decisionModelBound: async () => fx.bound,
  decide: async (site: { id: string }, state: unknown, questions: unknown) => {
    fx.decided.push({ site: site.id, state, questions });
    return fx.answers;
  },
  recordShadow: () => {},
}));

const port = process.env.FIXTURE_PORT as string;
const HOST_RULES = '--host-resolver-rules=MAP private.test 127.0.0.2, MAP rebind.test 127.0.0.2, MAP *.test 127.0.0.1';

type Op = { tool: string; args?: Record<string, unknown>; ctx?: { user?: string; space?: boolean; workspace?: string }; policy?: unknown; logins?: typeof fx.logins; bound?: boolean; answers?: unknown };

test('browser peer', async () => {
  const { chromium } = await import('playwright');
  const { BaseTool } = await import('../../../../src/tools/base-tool');
  const { sharedChromium } = await import('../../../../src/tools/browser/shared-chromium');
  const { BROWSER_HARDENING_ARGS } = await import('../../../../src/security/browser-egress');
  const { withEgressSubject } = await import('../../../../src/security/egress-policy');
  const { DEFAULT_EGRESS_POLICY, egressPolicySchema } = await import('../../../../src/shared/egress-policy');
  const { getConfig } = await import('../../../../src/config');
  const { BrowserTool } = await import('../../../../src/tools/browser');

  (sharedChromium as unknown as { launch: () => Promise<unknown> }).launch = () =>
    chromium.launch({ headless: true, executablePath: process.env.CHROMIUM, args: [...BROWSER_HARDENING_ARGS, HOST_RULES] });

  type Execute = (args: Record<string, unknown>, context: unknown) => Promise<unknown>;
  const handlers = new Map<string, { description: string; parameters: Record<string, unknown>; execute: Execute; options?: { permissionAction?: string } }>();
  (BaseTool.prototype as unknown as { registerTool: unknown }).registerTool = function (name: string, description: string, parameters: Record<string, unknown>, execute: Execute, options?: { permissionAction?: string }) {
    handlers.set(name, { description, parameters, execute, options });
  };
  const tool = new BrowserTool();
  await tool.initialize();

  const security = getConfig().security as { egressPolicy: unknown };
  let policy: unknown = null;
  const pages: string[] = [];
  const fill = (v: unknown): unknown => {
    if (typeof v === 'string') return v.replaceAll('{P}', port).replace(/\{page:(\d+)\}/g, (_, n) => pages[Number(n)] ?? `missing-${n}`);
    if (Array.isArray(v)) return v.map(fill);
    if (v && typeof v === 'object') return Object.fromEntries(Object.entries(v).map(([k, x]) => [k, fill(x)]));
    return v;
  };

  const answers: unknown[] = [];
  for (const op of JSON.parse(readFileSync(process.env.BROWSER_OPS as string, 'utf8')) as Op[]) {
    if (op.tool === '#manifest') {
      answers.push([...handlers].map(([name, h]) => ({ name, description: h.description, parameters: h.parameters, action: h.options?.permissionAction })));
      continue;
    }
    if (op.tool === '#session') {
      await tool.shutdown();
      policy = op.policy ?? null;
      answers.push({ session: true });
      continue;
    }
    if (op.tool === '#env') {
      fx.logins = fill(op.logins ?? {}) as typeof fx.logins;
      fx.bound = op.bound ?? false;
      fx.answers = op.answers ?? null;
      answers.push({ env: true });
      continue;
    }
    if (op.tool === '#log') {
      const log = (await (await fetch(`http://127.0.0.1:${port}/__log`)).json()) as unknown[];
      answers.push({ log, decided: fx.decided.splice(0) });
      continue;
    }
    const h = handlers.get(op.tool);
    if (!h) { answers.push({ error: `no handler ${op.tool}` }); continue; }
    const ctx = op.ctx ?? {};
    const context = { id: 'agent-1', userId: ctx.user ?? '11111111-2222-3333-4444-555555555555', sessionId: 's1', role: 'general', workspaceId: ctx.workspace ?? null, space: ctx.space ? { id: 'space-1' } : undefined, metadata: {} };
    security.egressPolicy = policy ? egressPolicySchema.parse(policy) : DEFAULT_EGRESS_POLICY;
    const args = fill(op.args ?? {}) as Record<string, unknown>;
    const run = () => h.execute(args, context);
    const answer: Record<string, unknown> = { action: h.options?.permissionAction };
    try {
      answer.result = await (policy ? withEgressSubject({ tool: 'browser', userId: context.userId }, run) : run());
      const id = (answer.result as { pageId?: unknown } | null)?.pageId;
      if (typeof id === 'string') pages.push(id);
    } catch (err) {
      answer.error = err instanceof Error ? err.message : String(err);
    }
    answers.push(JSON.parse(JSON.stringify(answer)));
  }
  await tool.shutdown();
  writeFileSync(process.env.BROWSER_OUT as string, JSON.stringify({ answers, pages }));
}, 300_000);
