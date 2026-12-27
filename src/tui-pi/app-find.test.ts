/** `/find`: a message of any chat, opened in its chat (docs/CHAT-CONTINUITY.md), through the real gateway client. */
import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import type { Component, Container, TUI } from '@/tui-kit';
import { OctipusTuiApp } from './app';
import { Composer } from './components/composer';
import { installOctipusKeybindings } from './keybindings';
import { commandResult, FakeSocket } from './testing/wire';

vi.mock('@/client/cli-session', () => ({
  readCliSession: () => ({ token: 'test-token', userId: 'user-1', username: 'tester', isAdmin: false }),
  clearCliSession: () => {},
}));

const strip = (lines: readonly string[]) => lines.join('\n').replace(/\x1b\[[0-9;]*m/g, '');
const ENTER = '\r';
const DOWN = '\x1b[B';
const HERE = '11111111-1111-4111-8111-111111111111';
const OTHER = '22222222-2222-4222-8222-222222222222';
const at = '2026-12-26T10:00:00.000Z';
const said = (n: number) => ({ id: `m${n}`, role: n % 2 ? 'assistant' : 'user', content: `Line ${n} of the other chat` });
/** 250 messages: `/history` replays 50, two pages bring the rest. */
const OTHER_CHAT = Array.from({ length: 250 }, (_, n) => said(n));

const found = (id: string, text: string) => ({ id, role: 'user', createdAt: at, snippet: [{ text: 'a ', match: false }, { text, match: true }] });
let search: { status: number; body: unknown };
let pages: { status: number };
let asked: string[];

async function mount() {
  let root!: Container;
  const overlays: Component[] = [];
  const tui = {
    addChild: (child: Container) => { root = child; }, setFocus: vi.fn(), requestRender: vi.fn(), hasOverlay: () => overlays.length > 0,
    addInputListener: () => {}, terminal: { rows: 40, columns: 100 },
    showOverlay: (component: Component) => {
      overlays.push(component);
      return { hide: () => { overlays.splice(overlays.indexOf(component), 1); }, focus() {}, setHidden() {}, isHidden: () => false, unfocus() {}, isFocused: () => true, getBounds: () => undefined };
    },
  } as unknown as TUI;
  const app = new OctipusTuiApp(tui, { gatewayUrl: 'ws://gateway.test/gateway', sessionId: HERE });
  await app.adapter.connect();
  const socket = FakeSocket.latest();
  socket.open();
  const replay = (rows: ReadonlyArray<{ id: string; role: string; content: string }>) => socket.receive(commandResult('history', '', rows.map(row => ({ ...row, at }))));
  replay([{ id: 'h1', role: 'user', content: 'Said here' }]);
  const composer = root.children.find(c => c instanceof Composer) as Composer;
  return {
    socket, replay,
    submit: (text: string) => { composer.setText(''); composer.onSubmit?.(text); },
    screen: () => strip(root.render(100)),
    picker: () => strip(overlays.at(-1)?.render(100) ?? []),
    press: (...keys: string[]) => { for (const key of keys) overlays.at(-1)?.handleInput?.(key); },
    histories: () => socket.sent.filter(frame => frame.type === 'command' && frame.name === 'history'),
  };
}

beforeEach(() => {
  FakeSocket.all = [];
  asked = [];
  pages = { status: 200 };
  search = { status: 200, body: { hasMore: false, results: [
    { session: { id: OTHER, title: 'Other chat', updatedAt: at }, count: 7, messages: [found('m20', 'needle')] },
    { session: { id: HERE, title: 'This chat', updatedAt: at }, count: 1, messages: [found('h9', 'live needle')] },
    { session: { id: OTHER, title: 'Needles', updatedAt: at }, count: 0, messages: [] },
  ] } };
  vi.stubGlobal('WebSocket', FakeSocket);
  vi.stubGlobal('fetch', vi.fn(async (input: string) => {
    const url = new URL(input);
    asked.push(url.pathname + url.search);
    if (url.pathname.endsWith('/sessions/search')) return new Response(JSON.stringify(search.body), { status: search.status });
    const end = OTHER_CHAT.findIndex(message => message.id === url.searchParams.get('before'));
    const start = Math.max(0, end - 100);
    return new Response(JSON.stringify({ messages: OTHER_CHAT.slice(start, end).map(row => ({ ...row, createdAt: at })), hasMore: start > 0 }), { status: pages.status });
  }));
  installOctipusKeybindings();
});
afterEach(() => { vi.unstubAllGlobals(); });

test('a match in another chat opens that chat and loads older turns until the message is shown', async () => {
  const t = await mount();
  t.submit('/find "blue car" needle');
  await vi.waitFor(() => expect(t.picker()).toContain('a needle'));
  expect(new URLSearchParams(asked.find(path => path.includes('/sessions/search'))?.split('?')[1]).get('q')).toBe('"blue car" needle');
  expect(t.picker()).toContain('Other chat');
  expect(t.picker()).toContain('This chat (this session)');
  expect(t.picker()).toContain('7 messages here match');
  expect(t.picker()).toContain('# Needles');
  t.press(ENTER);
  expect(t.histories().at(-1)?.sessionId).toBe(OTHER);
  t.replay(OTHER_CHAT.slice(-50));
  await vi.waitFor(() => expect(t.screen()).toContain('Line 20 of the other chat'));
  expect(asked.filter(path => path.includes('before='))).toHaveLength(2);
  expect(t.screen()).not.toContain('Line 19 of');
  expect(t.screen()).not.toContain('Line 249 of');
});

test('a match of this chat that arrived live is found through a replay', async () => {
  const t = await mount();
  const before = t.histories().length;
  t.submit('/find needle');
  await vi.waitFor(() => expect(t.picker()).toContain('live needle'));
  t.press(DOWN, ENTER);
  expect(t.histories()).toHaveLength(before + 1);
  t.replay([{ id: 'h1', role: 'user', content: 'Said here' }, { id: 'h9', role: 'assistant', content: 'a live needle' }]);
  await vi.waitFor(() => expect(t.screen()).toContain('The message found is at the top'));
});

test('what goes wrong is said', async () => {
  const t = await mount();
  t.submit('/find');
  expect(t.screen()).toContain('Usage: /find <words>');
  search = { status: 500, body: { error: 'database down' } };
  t.submit('/find needle');
  await vi.waitFor(() => expect(t.picker()).toMatch(/Could not search: .*(database down|500)/));
  t.press('\x1b');
  search = { status: 200, body: { results: [], hasMore: false } };
  t.submit('/find nothing');
  await vi.waitFor(() => expect(t.picker()).toContain('No chat contains this.'));
});

test('a page that fails stops the way to the message, and says so', async () => {
  const t = await mount();
  t.submit('/find needle');
  await vi.waitFor(() => expect(t.picker()).toContain('a needle'));
  pages.status = 500;
  t.press(ENTER);
  t.replay(OTHER_CHAT.slice(-50));
  await vi.waitFor(() => expect(t.screen()).toContain('Could not go to the message'));
});
