/**
 * Nothing slow runs before the editor's first frame (plan §7, Phase 6 item 4).
 * The MCP status is read from the backend (`GET /api/mcp/servers`) only once
 * the MCP list is opened, never before the first frame; the status row
 * follows it from then on.
 */
import { afterEach, expect, test, vi } from 'vitest';
import type { Container, TUI } from '@/tui-kit';
import { installOctipusKeybindings } from '@/tui-pi/keybindings';
import { OctipusEditorApp } from './app';
import { DEFAULT_PERSISTED_STATE } from './persist';

const bridge = { calls: 0 };
vi.stubGlobal('fetch', async (url: string) => {
  if (!String(url).endsWith('/api/mcp/servers')) return new Response('{}', { status: 404 });
  bridge.calls += 1;
  return Response.json({ servers: [{ id: 'docs', name: 'docs', transport: 'stdio', status: 'connected', toolCount: 0 }] });
});
vi.mock('@/tui-pi/gateway-adapter', () => ({ GatewayAdapter: class {
  on() { return () => {}; }
  sendCommand() {} disconnect() {} sendChat() {}
  async connect() {}
} }));
vi.mock('./persist', async original => ({ ...await original<typeof import('./persist')>(), loadPersistedState: () => DEFAULT_PERSISTED_STATE, savePersistedState: () => true }));
vi.mock('./editor/highlight-tree-sitter', () => ({ setSource: async () => {}, dropSource() {}, installTreeSitterHighlighter() {}, hintLine() {}, onHighlighterProblem() { return () => {}; } }));

let app: OctipusEditorApp | undefined;
afterEach(async () => { await app?.stop(); app = undefined; });

const nextTurn = () => new Promise<void>(done => setImmediate(done));

test('the MCP servers are not read to draw the editor; once the MCP list reads them, the status row shows its connections', async () => {
  installOctipusKeybindings({});
  let root: Container | undefined;
  const tui = {
    terminal: { rows: 28, columns: 120 }, addChild: (c: Container) => { root = c; },
    addInputListener: () => () => {}, setFocus() {}, requestRender() {}, start() {}, hasOverlay: () => false,
    showOverlay: () => ({ focus() {}, hide() {} }),
  } as unknown as TUI;
  app = new OctipusEditorApp(tui, { exit: () => {}, projectPath: process.cwd() });
  await app.start();
  if (!root) throw new Error('the editor mounted nothing');
  for (let i = 0; i < 5; i++) { root.render(120); await nextTurn(); }
  expect(bridge.calls).toBe(0);
  expect(root.render(120).join('\n')).not.toContain('mcp:');

  await (app as unknown as { overlays: { openMCPServerList(): Promise<void> } }).overlays.openMCPServerList();
  expect(bridge.calls).toBeGreaterThan(0);
  expect(root.render(120).join('\n')).toContain('mcp:1/1');
});
