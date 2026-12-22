/**
 * Node side of tests/browser_ext_parity.rs: runs the ops in BROWSER_EXT_OPS
 * through BrowserExtTool's own wrapped handlers
 * (src/tools/browser-ext/index.ts), `closeAgentTabs` and the real bridge
 * (src/api/browser-bridge.ts), with a fake extension registered as the
 * bridge's socket; writes one JSON array of answers to BROWSER_EXT_OUT.
 *
 *   BROWSER_EXT_OPS=<file> BROWSER_EXT_OUT=<file> WORKSPACE_PATH=<dir> \
 *     npx vitest run -c rust/crates/octipus-tools/tests/browser-ext.vitest.config.ts
 *
 * The fake extension answers by the same rules as the Rust side's (see
 * `extension_answer` there) and logs every command it receives. The vault's
 * Logins, `redactLoginDiagnostics` (`diag-secret` → `[DIAG]`) and the
 * monitors' retained tabs are the op's `#env`.
 *
 * Ops: `#manifest`, `#connect` ({ info }), `#disconnect`, `#env` ({ logins?,
 * filled?, fail?, retained? }), `#close-agent-tabs` ({ agent }), `#log` and
 * tool calls ({ tool, args, ctx? }).
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readFileSync, writeFileSync } from 'node:fs';
import { test, vi } from 'vitest';

const fx = vi.hoisted(() => ({
  logins: {} as Record<string, { origin: string; username: string; password: string }>,
  filled: true,
  fail: {} as Record<string, string>,
  retained: [] as number[],
  diag: [] as unknown[],
}));

vi.mock('../../../../src/security/vault', () => {
  const mask = (v: unknown): unknown => typeof v === 'string' ? v.split('diag-secret').join('[DIAG]')
    : Array.isArray(v) ? v.map(mask)
    : v && typeof v === 'object' ? Object.fromEntries(Object.entries(v).map(([k, x]) => [k, mask(x)])) : v;
  return {
    getVault: () => ({
      getLoginAuthorized: async (_ctx: unknown, name: string, origin: string) => {
        const l = fx.logins[name];
        return l && l.origin === origin ? { username: l.username, password: l.password } : null;
      },
      redactLoginDiagnostics: async (userId: string, workspaceId: string | null, data: unknown) => {
        fx.diag.push({ userId, workspaceId });
        return mask(data);
      },
    }),
  };
});
vi.mock('../../../../src/db/repositories/monitor-repository', () => ({
  monitorRepository: { retainedTab: async (tabId: number) => fx.retained.includes(tabId) },
}));

const PNG = 'iVBORw0KGgoAAAANSUhEUgAAAB4AAAAUCAIAAAAVyRqTAAAACXBIWXMAAAPoAAAD6AG1e1JrAAAAKElEQVQ4jWNgWMVAK8QwajTDaIAwjKaQVaNZhmG0DGEYLVRXDalaBgCsNI6A9GegowAAAABJRU5ErkJggg==';

type Op = { tool: string; args?: Record<string, unknown>; ctx?: { user?: string; space?: boolean; workspace?: string }; info?: Record<string, unknown>; agent?: string; logins?: typeof fx.logins; filled?: boolean; fail?: Record<string, string>; retained?: number[] };

test('browser-ext peer', async () => {
  const { BaseTool } = await import('../../../../src/tools/base-tool');
  const { getBrowserBridge } = await import('../../../../src/api/browser-bridge');
  const { BrowserExtTool, closeAgentTabs } = await import('../../../../src/tools/browser-ext');

  type Execute = (args: Record<string, unknown>, context: unknown) => Promise<unknown>;
  const handlers = new Map<string, { description: string; parameters: Record<string, unknown>; execute: Execute; options?: { permissionAction?: string } }>();
  (BaseTool.prototype as unknown as { registerTool: unknown }).registerTool = function (name: string, description: string, parameters: Record<string, unknown>, execute: Execute, options?: { permissionAction?: string }) {
    handlers.set(name, { description, parameters, execute, options });
  };
  await new BrowserExtTool().initialize();

  const bridge = getBrowserBridge();
  const log: unknown[] = [];
  let nextTab = 40;
  const answer = (command: string, params: Record<string, unknown>): { result?: unknown; error?: string } => {
    if (fx.fail[command]) return { error: fx.fail[command] };
    switch (command) {
      case 'get_tabs': return { result: { tabs: [{ id: 7, url: 'https://bank.example/login', title: 'Bank' }, { tabId: 9, url: 'about:blank', title: 'Blank' }] } };
      case 'new_tab': return { result: { tabId: nextTab++, url: params.url ?? 'about:blank', title: 'New' } };
      case 'screenshot': return { result: { image: `data:image/png;base64,${PNG}`, tabId: params.tabId ?? 7, url: 'https://bank.example/', title: 'Bank' } };
      case 'fill_login': return { result: { filled: fx.filled } };
      case 'extract_content': return { result: { text: 'Welcome alice, password s3cr3t! YWxpY2U6czNjcjN0IQ== diag-secret', links: [] } };
      default: return { result: { ok: true, command, params } };
    }
  };
  const fakeExtension = {
    send(frame: string) {
      const { id, command, params } = JSON.parse(frame) as { id: string; command: string; params: Record<string, unknown> };
      log.push({ command, params });
      const a = answer(command, params);
      setImmediate(() => bridge.handleResult(id, a.result, a.error));
    },
    close() {},
  };

  const answers: unknown[] = [];
  for (const op of JSON.parse(readFileSync(process.env.BROWSER_EXT_OPS as string, 'utf8')) as Op[]) {
    switch (op.tool) {
      case '#manifest':
        answers.push([...handlers].map(([name, h]) => ({ name, description: h.description, parameters: h.parameters, action: h.options?.permissionAction })));
        continue;
      case '#connect':
        bridge.registerConnection(fakeExtension, { ...(op.info ?? {}) });
        answers.push({ connected: true });
        continue;
      case '#disconnect':
        bridge.handleDisconnect();
        answers.push({ connected: false });
        continue;
      case '#env':
        fx.logins = op.logins ?? {};
        fx.filled = op.filled ?? true;
        fx.fail = op.fail ?? {};
        fx.retained = op.retained ?? [];
        answers.push({ env: true });
        continue;
      case '#close-agent-tabs':
        await closeAgentTabs(op.agent as string);
        answers.push({ closed: true });
        continue;
      case '#log':
        answers.push({ log: log.splice(0), diag: fx.diag.splice(0) });
        continue;
    }
    const h = handlers.get(op.tool);
    if (!h) { answers.push({ error: `no handler ${op.tool}` }); continue; }
    const ctx = op.ctx ?? {};
    const context = { id: 'agent-1', userId: ctx.user ?? '11111111-2222-3333-4444-555555555555', sessionId: 's1', role: 'general', workspaceId: ctx.workspace ?? null, space: ctx.space ? { id: 'space-1' } : undefined, metadata: {} };
    const out: Record<string, unknown> = { action: h.options?.permissionAction };
    try {
      out.result = await h.execute(op.args ?? {}, context);
    } catch (err) {
      out.error = err instanceof Error ? err.message : String(err);
    }
    answers.push(JSON.parse(JSON.stringify(out)));
  }
  writeFileSync(process.env.BROWSER_EXT_OUT as string, JSON.stringify(answers));
}, 120_000);
