/** Both terminal clients tell the server their folder only with the message that begins a conversation, over real gateway frames. */
import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import { OctipusEditorApp } from '@/tui-editor/app';
import type { Component, Container, TUI } from '@/tui-kit';
import { OctipusTuiApp } from './app';
import { installOctipusKeybindings } from './keybindings';
import { commandResult, errorFrame, FakeSocket, wire } from './testing/wire';

vi.mock('@/client/cli-session', () => ({
  readCliSession: () => ({ token: 'test-token', userId: 'user-1', username: 'tester', isAdmin: false }),
  clearCliSession: () => {},
}));
vi.mock('@/tui-editor/persist', async original => {
  const persist = await original<typeof import('@/tui-editor/persist')>();
  return { ...persist, loadPersistedState: () => persist.DEFAULT_PERSISTED_STATE, savePersistedState: () => true };
});
vi.mock('@/tui-editor/editor/highlight-tree-sitter', () => ({ setSource: async () => {}, dropSource() {}, installTreeSitterHighlighter() {}, hintLine() {}, onHighlighterProblem: () => () => {} }));

const FOLDER = '/srv/shop';
const OLD = '11111111-2222-4333-8444-555555555555';
const OUTSIDE = 'Project folder /srv/shop is outside this workspace\'s files.';

interface Chat { messages: { entries(): Array<{ content: string }> }; composer: { getText(): string; onSubmit?: (text: string) => void } }
interface Mounted { stop(): Promise<void>; adapter: { connect(): Promise<void> } }
let app: Mounted | undefined;

async function mount(kind: 'chat' | 'editor', options: { sessionId?: string } = {}) {
  let root: Container | undefined;
  const tui = {
    addChild: (child: Container) => { root = child; }, setFocus() {}, requestRender() {}, start() {}, hasOverlay: () => false,
    addInputListener: () => () => {}, terminal: { rows: 40, columns: 160 }, showOverlay: (_: Component) => ({ focus() {}, hide() {} }),
  } as unknown as TUI;
  const gatewayUrl = 'ws://gateway.test/gateway';
  const made = kind === 'chat'
    ? new OctipusTuiApp(tui, { gatewayUrl, projectPath: FOLDER, ...options })
    : new OctipusEditorApp(tui, { gatewayUrl, projectPath: FOLDER, exit: () => {} });
  app = made;
  const chat = (made instanceof OctipusEditorApp ? (made as unknown as { chat: Chat }).chat : made) as unknown as Chat;
  await made.adapter.connect();
  const socket = FakeSocket.latest();
  socket.open();
  const chats = () => FakeSocket.all.flatMap(s => s.sent).filter(frame => frame.type === 'chat.send');
  const last = () => {
    const frame = chats().at(-1);
    if (!frame) throw new Error('nothing was sent');
    return { sessionId: String(frame.sessionId), turnId: String(frame.turnId) };
  };
  return {
    socket, last,
    composer: chat.composer,
    submit: (text: string) => chat.composer.onSubmit?.(text),
    /** What each message named as its folder. */
    folders: () => chats().map(frame => [frame.content, frame.projectPath]),
    log: () => chat.messages.entries().map(m => m.content).join('\n'),
    status: () => (root?.render(160) ?? []).join('\n'),
    answer: () => socket.event(wire.chatResponse(last().sessionId, 'Done.', last().turnId)),
    refuse: (code: string, why: string) => socket.receive(errorFrame(code, why, last())),
  };
}

beforeEach(() => { FakeSocket.all = []; vi.stubGlobal('WebSocket', FakeSocket); installOctipusKeybindings({}); });
afterEach(async () => { await app?.stop(); app = undefined; vi.unstubAllGlobals(); });

for (const kind of ['chat', 'editor'] as const) {
  test(`${kind}: the folder goes out with the first message only`, async () => {
    const t = await mount(kind);
    t.submit('one');
    t.answer();
    t.submit('two');
    expect(t.folders()).toEqual([['one', FOLDER], ['two', undefined]]);
  });

  test(`${kind}: without an answer the folder goes out again, as the conversation may not exist`, async () => {
    const t = await mount(kind);
    t.submit('one');
    t.refuse('RATE_LIMITED', 'Too many messages');
    t.submit('two');
    expect(t.folders()).toEqual([['one', FOLDER], ['two', FOLDER]]);
  });

  test(`${kind}: a refused folder gives the reason and the message back; sent again, it goes without a folder`, async () => {
    const t = await mount(kind);
    t.submit('one');
    t.refuse('PROJECT_UNAVAILABLE', OUTSIDE);
    expect(t.log()).toContain(`${OUTSIDE} The message was not sent; it is back in the composer. Send it again to go on without a project folder`);
    expect(t.log()).not.toContain('PROJECT_UNAVAILABLE');
    expect(t.composer.getText()).toBe('one');
    expect(t.folders()).toHaveLength(1);
    t.submit('one');
    t.answer();
    t.submit('two');
    expect(t.folders()).toEqual([['one', FOLDER], ['one', undefined], ['two', undefined]]);
  });

  test(`${kind}: a conversation that works elsewhere goes on as it is`, async () => {
    const t = await mount(kind);
    t.submit('one');
    t.refuse('PROJECT_CONFLICT', 'This conversation works in /srv/other. Start a new conversation to work in /srv/shop.');
    expect(t.log()).toContain('works in /srv/other');
    expect(t.log()).toContain('Send it again to go on in this conversation as it is.');
    t.submit('one');
    expect(t.folders().at(-1)).toEqual(['one', undefined]);
  });
}

test('chat: a resumed conversation is never told the folder of this terminal', async () => {
  const t = await mount('chat', { sessionId: OLD });
  t.submit('go on');
  expect(t.last().sessionId).toBe(OLD);
  t.answer();
  t.submit('/resume 22222222-2222-4333-8444-555555555555');
  t.submit('and here');
  expect(t.folders()).toEqual([['go on', undefined], ['and here', undefined]]);
});

test('chat: when the conversation to resume is not there, the new one starts in the folder', async () => {
  const t = await mount('chat', { sessionId: OLD });
  t.socket.receive(commandResult('history', null, undefined, 'Session not found'));
  t.submit('one');
  expect(t.last().sessionId).not.toBe(OLD);
  expect(t.folders()).toEqual([['one', FOLDER]]);
});

test('chat: messages queued behind a refused one wait for the user too', async () => {
  const t = await mount('chat');
  t.submit('one');
  t.submit('two');
  expect(t.status()).toContain('shop');
  t.refuse('PROJECT_UNAVAILABLE', OUTSIDE);
  expect(t.folders()).toHaveLength(1);
  expect(t.composer.getText()).toBe('one\ntwo');
});

test('chat: /project chooses the folder until the conversation starts, then says how to change it', async () => {
  const t = await mount('chat');
  t.submit('one');
  t.refuse('PROJECT_UNAVAILABLE', OUTSIDE);
  t.submit('/project /srv/allowed');
  t.submit('one');
  t.answer();
  t.submit('/project /srv/third');
  expect(t.log()).toContain('To work in /srv/third, start a new one: octi tui --project /srv/third');
  t.submit('/project');
  expect(t.log()).toContain('Current project: /srv/allowed');
  expect(t.folders()).toEqual([['one', FOLDER], ['one', '/srv/allowed']]);
});
