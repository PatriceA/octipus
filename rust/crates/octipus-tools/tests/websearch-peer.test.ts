/**
 * Node side of tests/websearch_parity.rs: runs the ops in WEBSEARCH_OPS
 * through WebSearchTool's own handlers (src/tools/websearch/index.ts) with
 * the real Playwright and egress proxy, against the fake web of
 * tests/websearch-fixture.py and the Chromium in CHROMIUM; writes one JSON
 * array of answers to WEBSEARCH_OUT.
 *
 *   WEBSEARCH_OPS=<file> WEBSEARCH_OUT=<file> CHROMIUM=<path> FIXTURE_PORT=<n> \
 *   PROXY_PORT=<n> npx vitest run -c rust/crates/octipus-tools/tests/websearch.vitest.config.ts
 *
 * The fixture names (*.test) resolve through HOSTS on both sides; 127.0.0.1
 * counts as public, 127.0.0.2 stays private, `rebind.test` resolves public
 * for the guard and private for Chromium. Chromium reaches the Google and
 * DuckDuckGo fakes through the fixture's CONNECT proxy (every name but the
 * *.test ones and loopback goes there; it refuses all but the two fakes).
 * `fetchGuarded` (the linked-schema download) is the egress and SSRF checks
 * plus a fetch of the vetted address: the stand-in for its DNS pinning,
 * which cannot see HOSTS.
 *
 * Ops: `#manifest`, `#session` ({ searxng?, engines?, policy? }: a new tool,
 * SEARXNG_URL / SEARXNG_ENGINES, the egress policy), `#log` (the fixture's
 * request log) and tool calls ({ tool, args }). `{P}` in an argument is the
 * fixture's HTTP port.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readFileSync, writeFileSync } from 'node:fs';
import { test, vi } from 'vitest';

const fx = vi.hoisted(() => ({
  hosts: { 'site.test': ['127.0.0.1'], 'denied.test': ['127.0.0.1'], 'rebind.test': ['127.0.0.1'], 'private.test': ['127.0.0.2'] } as Record<string, string[]>,
}));

vi.mock('../../../../src/utils/sanitize', async (orig) => {
  const real = await orig<typeof import('../../../../src/utils/sanitize')>();
  const isPrivate = (ip: string) => ip !== '127.0.0.1' && real.isPrivateIP(ip);
  const literal = (h: string) => /^\d+\.\d+\.\d+\.\d+$/.test(h) || h.includes(':');
  const validateExternalUrl = async (url: string) => {
    let parsed: URL;
    try { parsed = new URL(url); } catch { return { valid: false, reason: 'Invalid URL' }; }
    const host = parsed.hostname.toLowerCase().replace(/^\[|\]$/g, '');
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return real.validateExternalUrl(url);
    if (literal(host)) return isPrivate(host) ? { valid: false, reason: `IP ${host} is in a private/reserved range` } : { valid: true };
    const addresses = fx.hosts[host];
    if (!addresses) return real.validateExternalUrl(url);
    const bad = addresses.find(isPrivate);
    return bad ? { valid: false, reason: `IP ${bad} is in a private/reserved range` } : { valid: true, addresses };
  };
  return {
    ...real,
    assertPublicAddress: (ip: string | null | undefined) => (!ip ? { ok: true } : isPrivate(ip) ? { ok: false, reason: `Connected to private/reserved IP ${ip}` } : { ok: true }),
    validateExternalUrl,
    fetchGuarded: async function guarded(url: string, init: RequestInit = {}, maxRedirects = 5): Promise<Response> {
      const egress = await import('../../../../src/security/egress-policy');
      egress.precheckEgressUrl(url, 'fetch');
      const check = await validateExternalUrl(url);
      if (!check.valid) throw new Error(`URL blocked (SSRF guard): ${check.reason}`);
      egress.enforceEgressForUrl(url, check.addresses ?? [], 'fetch');
      const target = new URL(url);
      if (check.addresses?.[0]) target.hostname = check.addresses[0];
      // Each hop comes back through the checks, as the real fetchGuarded.
      const res = await fetch(target, { ...init, redirect: 'manual' });
      const location = res.headers.get('location');
      if (res.status >= 300 && res.status < 400 && location && maxRedirects > 0) {
        await res.body?.cancel().catch(() => {});
        return guarded(new URL(location, url).toString(), init, maxRedirects - 1);
      }
      return res;
    },
  };
});
vi.mock('../../../../src/security/browser-egress', async (orig) => {
  const real = await orig<typeof import('../../../../src/security/browser-egress')>();
  return { ...real, browserEgressFor: (subject?: Parameters<typeof real.browserEgressFor>[0]) => real.browserEgressFor(subject, { resolve: async (h: string) => fx.hosts[h] ?? [] }) };
});

const port = process.env.FIXTURE_PORT as string;
const proxy = process.env.PROXY_PORT as string;
const HOST_RULES = '--host-resolver-rules=MAP private.test 127.0.0.2, MAP rebind.test 127.0.0.2, MAP *.test 127.0.0.1';
const FAKES = [`--proxy-server=http://127.0.0.1:${proxy}`, '--proxy-bypass-list=*.test;<-loopback>;127.0.0.0/8', '--ignore-certificate-errors'];

type Op = { tool: string; args?: Record<string, unknown>; searxng?: string; engines?: string; policy?: unknown };

test('websearch peer', async () => {
  const { chromium } = await import('playwright');
  const { BaseTool } = await import('../../../../src/tools/base-tool');
  const { sharedChromium } = await import('../../../../src/tools/browser/shared-chromium');
  const { BROWSER_HARDENING_ARGS } = await import('../../../../src/security/browser-egress');
  const { withEgressSubject } = await import('../../../../src/security/egress-policy');
  const { DEFAULT_EGRESS_POLICY, egressPolicySchema } = await import('../../../../src/shared/egress-policy');
  const { getConfig } = await import('../../../../src/config');
  const { WebSearchTool } = await import('../../../../src/tools/websearch');

  (sharedChromium as unknown as { launch: () => Promise<unknown> }).launch = () =>
    chromium.launch({ headless: true, executablePath: process.env.CHROMIUM, args: [...BROWSER_HARDENING_ARGS, HOST_RULES, ...FAKES] });

  type Execute = (args: Record<string, unknown>, context: unknown) => Promise<unknown>;
  const handlers = new Map<string, { description: string; parameters: Record<string, unknown>; execute: Execute; options?: { permissionAction?: string } }>();
  (BaseTool.prototype as unknown as { registerTool: unknown }).registerTool = function (name: string, description: string, parameters: Record<string, unknown>, execute: Execute, options?: { permissionAction?: string }) {
    handlers.set(name, { description, parameters, execute, options });
  };
  let tool = new WebSearchTool();
  await tool.initialize();

  const security = getConfig().security as { egressPolicy: unknown };
  let policy: unknown = null;
  const fill = (v: unknown): unknown => {
    if (typeof v === 'string') return v.replaceAll('{P}', port);
    if (Array.isArray(v)) return v.map(fill);
    if (v && typeof v === 'object') return Object.fromEntries(Object.entries(v).map(([k, x]) => [k, fill(x)]));
    return v;
  };

  const answers: unknown[] = [];
  for (const op of JSON.parse(readFileSync(process.env.WEBSEARCH_OPS as string, 'utf8')) as Op[]) {
    if (op.tool === '#manifest') {
      answers.push({
        handlers: [...handlers].map(([name, h]) => ({ name, description: h.description, parameters: h.parameters, action: h.options?.permissionAction })),
        permissions: tool.getManifest().permissions,
      });
      continue;
    }
    if (op.tool === '#session') {
      await tool.shutdown();
      handlers.clear();
      tool = new WebSearchTool();
      await tool.initialize();
      process.env.SEARXNG_URL = fill(op.searxng ?? '') as string;
      process.env.SEARXNG_ENGINES = op.engines ?? '';
      policy = op.policy ?? null;
      answers.push({ session: true });
      continue;
    }
    if (op.tool === '#log') {
      const log = (await (await fetch(`http://127.0.0.1:${port}/__log`)).json()) as unknown[];
      answers.push({ log });
      continue;
    }
    const h = handlers.get(op.tool);
    if (!h) { answers.push({ error: `no handler ${op.tool}` }); continue; }
    const context = { id: 'agent-1', userId: '11111111-2222-3333-4444-555555555555', sessionId: 's1', role: 'general', workspaceId: null, metadata: {} };
    security.egressPolicy = policy ? egressPolicySchema.parse(policy) : DEFAULT_EGRESS_POLICY;
    const args = fill(op.args ?? {}) as Record<string, unknown>;
    const run = () => h.execute(args, context);
    const answer: Record<string, unknown> = { action: h.options?.permissionAction };
    try {
      answer.result = await (policy ? withEgressSubject({ tool: 'websearch', userId: context.userId }, run) : run());
    } catch (err) {
      answer.error = err instanceof Error ? err.message : String(err);
    }
    answers.push(JSON.parse(JSON.stringify(answer)));
  }
  await tool.shutdown();
  writeFileSync(process.env.WEBSEARCH_OUT as string, JSON.stringify(answers));
}, 300_000);
