/** `/edit`, `/retry` and `/branch` (docs/CHAT-CONTINUITY.md), through the real gateway client and decode path. */
import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import type { Component, Container, TUI } from '@/tui-kit';
import { OctipusTuiApp } from './app';
import { Composer } from './components/composer';
import { installOctipusKeybindings } from './keybindings';
import { commandResult, FakeSocket, wire } from './testing/wire';

vi.mock('@/client/cli-session', () => ({
  readCliSession: () => ({ token: 'test-token', userId: 'user-1', username: 'tester', isAdmin: false }),
  clearCliSession: () => {},
}));

const strip = (lines: readonly string[]) => lines.join('\n').replace(/\x1b\[[0-9;]*m/g, '').replace(/\x1b\]8;[^\x07\x1b]*(?:\x07|\x1b\\)/g, '');
const ESC = '\x1b';
const ENTER = '\r';
const DOWN = '\x1b[B';
const SID = '11111111-1111-4111-8111-111111111111';
const BRANCH = '22222222-2222-4222-8222-222222222222';

interface Row { id: string; role: string; content: string; createdAt: string; metadata?: Record<string, unknown> }
const row = (id: string, role: string, content: string, metadata?: Record<string, unknown>): Row => ({ id, role, content, createdAt: '2026-12-26T10:00:00.000Z', ...(metadata ? { metadata } : {}) });
const CHAT = [
  row('q1', 'user', 'First question', { attachments: [{ type: 'image', source: 'user', path: 'a/cat.png' }] }), row('a1', 'assistant', 'First answer'),
  row('q2', 'user', 'Second question'), row('a2', 'assistant', 'Second answer'),
];

let rows: Row[];
let branch: { status: number; body: unknown };
const posts: Array<{ path: string; body: unknown }> = [];

/** The app in the session `SID`, its history replayed from `rows`. */
async function mount() {
  let root!: Container;
  let input: (data: string) => unknown = () => undefined;
  const overlays: Component[] = [];
  const tui = {
    addChild: (child: Container) => { root = child; }, setFocus: vi.fn(), requestRender: vi.fn(), hasOverlay: () => overlays.length > 0,
    addInputListener: (fn: (data: string) => unknown) => { input = fn; }, terminal: { rows: 60, columns: 120 },
    showOverlay: (component: Component) => {
      overlays.push(component);
      return { hide: () => { overlays.splice(overlays.indexOf(component), 1); }, focus() {}, setHidden() {}, isHidden: () => false, unfocus() {}, isFocused: () => true, getBounds: () => undefined };
    },
  } as unknown as TUI;
  const app = new OctipusTuiApp(tui, { gatewayUrl: 'ws://gateway.test/gateway', sessionId: SID });
  await app.adapter.connect();
  const socket = FakeSocket.latest();
  socket.open();
  const history = () => socket.receive(commandResult('history', '', rows.map(({ createdAt, metadata, ...rest }) => ({ ...rest, at: createdAt, attachments: metadata?.attachments }))));
  history();
  const composer = root.children.find(c => c instanceof Composer) as Composer;
  const chats = () => socket.sent.filter(frame => frame.type === 'chat.send');
  return {
    app, composer, socket, history, chats,
    submit: (text: string) => { composer.setText(''); composer.onSubmit?.(text); },
    screen: () => strip(root.render(120)),
    key: (data: string) => input(data),
    picker: () => strip(overlays.at(-1)?.render(120) ?? []),
    press: (...keys: string[]) => { for (const key of keys) overlays.at(-1)?.handleInput?.(key); },
    commands: (name: string) => socket.sent.filter(frame => frame.type === 'command' && frame.name === name),
    turnId: () => String(chats().at(-1)?.turnId),
    refuse: (reason: string) => socket.receive({ type: 'chat.delivery', sessionId: SID, mode: 'restart', outcome: 'refused', ahead: 0, reason, turnId: String(chats().at(-1)?.turnId) }),
  };
}

type App = Awaited<ReturnType<typeof mount>>;
async function edit(t: App, ...keys: string[]) {
  t.submit('/edit');
  await vi.waitFor(() => expect(t.picker()).toContain('question'));
  t.press(...keys, ENTER);
}

beforeEach(() => {
  FakeSocket.all = [];
  rows = CHAT;
  posts.length = 0;
  branch = { status: 200, body: { id: BRANCH, title: 'Cats (branch)' } };
  vi.stubGlobal('WebSocket', FakeSocket);
  vi.stubGlobal('fetch', vi.fn(async (url: string, init?: { method?: string; body?: string }) => {
    if (init?.method === 'POST') {
      posts.push({ path: new URL(url).pathname, body: JSON.parse(init.body ?? 'null') });
      return new Response(JSON.stringify(branch.body), { status: branch.status });
    }
    return new Response(JSON.stringify({ messages: rows, hasMore: false }));
  }));
  installOctipusKeybindings({});
});
afterEach(() => { vi.unstubAllGlobals(); });

test('/edit sends the changed message in place of the old one, with its files, and drops what followed', async () => {
  const t = await mount();
  await edit(t, DOWN);
  expect(t.composer.getText()).toBe('First question');
  expect(t.screen()).toContain('Editing an earlier message');
  expect(t.screen()).toContain('its files go along');
  t.submit('First question, better');
  expect(t.chats()).toEqual([{ type: 'chat.send', sessionId: SID, content: 'First question, better', fileRefs: [{ path: 'a/cat.png' }], turnId: t.turnId(), replaces: 'q1' }]);
  // Nothing changes until the server took it.
  expect(t.screen()).toContain('Second answer');
  t.socket.event(wire.chatRewound(SID, 'q1', t.turnId()));
  expect(t.screen()).not.toMatch(/First answer|Second|Editing an earlier/);
  expect(t.screen()).toContain('First question, better');
  t.socket.event(wire.chatSent(SID, 'q3', t.turnId()));
  t.socket.event(wire.chatResponse(SID, 'A better answer', t.turnId()));
  expect(t.screen()).toContain('A better answer');
  expect(t.commands('history')).toHaveLength(1);
  // The new message goes by its stored id: replacing it again needs no reload.
  rows = [row('q3', 'user', 'First question, better'), row('a3', 'assistant', 'A better answer')];
  t.submit('/retry');
  await vi.waitFor(() => expect(t.chats()).toHaveLength(2));
  t.socket.event(wire.chatRewound(SID, 'q3', t.turnId()));
  expect(t.screen()).not.toContain('A better answer');
  await t.app.stop();
});

test('/edit offers only the user\'s own words', async () => {
  rows = [...CHAT, row('w', 'user', 'Wake up', { trigger: 'monitor' }), row('v', 'user', 'Picked blue', { inlineUiAction: { blockId: 'b' } }), row('c', 'user', '/status')];
  const t = await mount();
  t.submit('/edit');
  await vi.waitFor(() => expect(t.picker()).toContain('Second question'));
  expect(t.picker()).not.toMatch(/answer|Wake up|Picked blue|\/status/);
  await t.app.stop();
});

test('a refused edit leaves the chat as it was and the text in the composer, still an edit', async () => {
  const t = await mount();
  await edit(t);
  t.submit('Changed');
  t.refuse('The message to replace is from before this conversation was cleared.');
  expect(t.screen()).toContain('Message not changed: The message to replace is from before this conversation was cleared.');
  expect(t.screen()).toContain('Second answer');
  expect(t.composer.getText()).toBe('Changed');
  expect(t.screen()).toContain('Editing an earlier message');
  t.key(ESC); t.key(ESC);
  expect(t.composer.getText()).toBe('');
  expect(t.screen()).not.toContain('Editing an earlier message');
  t.submit('A new message');
  expect(t.chats().at(-1)).not.toHaveProperty('replaces');
  await t.app.stop();
});

test('a connection lost before the server took the edit gives the text back', async () => {
  const t = await mount();
  await edit(t);
  t.submit('Changed');
  t.socket.drop();
  expect(t.composer.getText()).toBe('Changed');
  expect(t.screen()).toContain('the connection was lost while sending');
  await t.app.stop();
});

test('/retry sends the last question once more, and nothing when something else ends the chat', async () => {
  const t = await mount();
  t.submit('/retry');
  await vi.waitFor(() => expect(t.chats()).toEqual([{ type: 'chat.send', sessionId: SID, content: 'Second question', turnId: t.turnId(), replaces: 'q2' }]));
  t.submit('/retry');
  expect(t.screen()).toContain('The chat is still working');
  t.socket.event(wire.chatRewound(SID, 'q2', t.turnId()));
  expect(t.screen()).toContain('First answer');
  expect(t.screen()).not.toContain('Second answer');
  t.socket.event(wire.chatResponse(SID, 'Another answer', t.turnId()));
  rows = [...CHAT, row('n', 'assistant', 'A reminder')];
  t.submit('/retry');
  await vi.waitFor(() => expect(t.screen()).toContain('Could not try again: the chat does not end with a message of yours and its answer.'));
  expect(t.chats()).toHaveLength(1);
  await t.app.stop();
});

test('a message replaced by another client leaves the transcript, and the stored chat is shown again', async () => {
  const t = await mount();
  t.socket.event(wire.chatRewound(SID, 'q2', 'theirs'));
  expect(t.screen()).not.toContain('Second');
  expect(t.commands('history')).toHaveLength(1);
  t.socket.event(wire.chatSent(SID, 'q9', 'theirs'));
  expect(t.commands('history')).toHaveLength(2);
  rows = [...CHAT.slice(0, 2), row('q9', 'user', 'From the browser')];
  t.history();
  expect(t.screen()).toContain('From the browser');
  await t.app.stop();
});

test('/branch starts a chat up to the picked message and opens it', async () => {
  const t = await mount();
  t.submit('/branch');
  await vi.waitFor(() => expect(t.picker()).toContain('Second answer'));
  t.press(DOWN, DOWN, ENTER);
  await vi.waitFor(() => expect(posts).toEqual([{ path: `/api/sessions/${SID}/branch`, body: { messageId: 'a1' } }]));
  await vi.waitFor(() => expect(t.commands('history').at(-1)?.sessionId).toBe(BRANCH));
  expect(t.screen()).toContain('Now in "Cats (branch)"');
  t.submit('Go on here');
  expect(t.chats().at(-1)?.sessionId).toBe(BRANCH);
  await t.app.stop();
});

test('a refused branch says why and stays', async () => {
  branch = { status: 409, body: { error: 'The Companion chat cannot be branched.' } };
  const t = await mount();
  t.submit('/branch');
  await vi.waitFor(() => expect(t.picker()).toContain('Second answer'));
  t.press(ENTER);
  await vi.waitFor(() => expect(t.screen()).toContain('Could not branch: The Companion chat cannot be branched.'));
  t.submit('Still here');
  expect(t.chats().at(-1)?.sessionId).toBe(SID);
  await t.app.stop();
});
