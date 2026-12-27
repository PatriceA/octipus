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

interface Chat { messages: { entries(): Array<{ content: string }> }; composer: { getText(): string; setText(text: string): void; onSubmit?: (text: string) => void } }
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
    ? new OctipusTuiApp(tui, { gatewayUrl, projectPath: FOLDER, followUp: 'queue', ...options })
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

  for (const code of ['RATE_LIMITED', 'SESSION_ERROR', 'SESSION_NOT_STARTED', 'SESSION_NOT_FOUND', 'FORBIDDEN', 'INVALID_MESSAGE']) {
    test(`${kind}: ${code} gives the message back and keeps the folder for the next try`, async () => {
      const t = await mount(kind);
      t.submit('one');
      t.refuse(code, 'Not now');
      expect(t.log()).toContain('Not now. The message was not sent; it is back in the composer. Send it again to try once more.');
      expect(t.composer.getText()).toBe('one');
      t.submit('one');
      expect(t.folders()).toEqual([['one', FOLDER], ['one', FOLDER]]);
    });
  }

  test(`${kind}: a turn that fails after the server took it does not give the message back`, async () => {
    const t = await mount(kind);
    t.submit('one');
    const { sessionId, turnId } = t.last();
    t.socket.receive({ type: 'chat.delivery', sessionId, turnId, mode: 'auto', outcome: 'queued', ahead: 0 });
    t.refuse('CHAT_CANCELLED', 'Stopped');
    expect(t.composer.getText()).toBe('');
    t.submit('two');
    expect(t.folders()).toEqual([['one', FOLDER], ['two', undefined]]);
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

test('editor: refused messages come back in the order they were sent, whatever order the answers have', async () => {
  const t = await mount('editor');
  const sent = ['one', 'two', 'three'].map(text => { t.submit(text); return t.last(); });
  t.composer.setText('a draft');
  for (const i of [1, 2, 0]) t.socket.receive(errorFrame('RATE_LIMITED', 'Not now', sent[i]));
  expect(t.composer.getText()).toBe('one\ntwo\nthree\na draft');
});

test('chat: a refusal for a chat that was left says so and leaves the open one alone', async () => {
  const t = await mount('chat');
  t.submit('for the first chat');
  const left = t.last();
  t.submit(`/resume ${OLD}`);
  t.submit('running');
  t.submit('queued');
  t.composer.setText('a draft');
  t.socket.receive(errorFrame('PROJECT_UNAVAILABLE', OUTSIDE, left));
  expect(t.log()).toContain(`In the chat you left (${left.sessionId.slice(0, 8)}): ${OUTSIDE} Your message there was not sent; it is in the input history`);
  expect(t.log()).not.toContain('Send it again');
  expect(t.composer.getText()).toBe('a draft');
  t.answer();
  expect(t.folders().map(([content]) => content)).toEqual(['for the first chat', 'running', 'queued']);
});

test('chat: the status row and /project tell the folder the server has for a resumed chat', async () => {
  let answer = () => Response.json({ id: OLD, context: { projectPath: '/srv/bakery' } });
  const asked = vi.fn(async (_url: string) => answer());
  vi.stubGlobal('fetch', asked);
  const t = await mount('chat', { sessionId: OLD });
  expect(t.log()).not.toContain('Project: shop');
  expect(t.status()).not.toContain('shop');
  t.socket.receive(commandResult('history', '', []));
  await vi.waitFor(() => expect(t.status()).toContain('bakery'));
  expect(asked.mock.calls.map(([url]) => new URL(url).pathname)).toEqual([`/api/sessions/${OLD}`]);
  t.submit('/project');
  await vi.waitFor(() => expect(t.log()).toContain('Current project: /srv/bakery'));

  answer = () => Response.json({ error: 'Database is away' }, { status: 500 });
  t.submit('/resume 22222222-2222-4333-8444-555555555555');
  t.socket.receive(commandResult('history', '', []));
  expect(t.status()).not.toMatch(/bakery|shop/);
  t.submit('/project');
  await vi.waitFor(() => expect(t.log()).toContain('The project folder of this chat could not be read'));
});

test('chat: after a conflict the folder of the server is shown', async () => {
  vi.stubGlobal('fetch', async () => Response.json({ context: { projectPath: '/srv/bakery' } }));
  const t = await mount('chat');
  t.submit('one');
  t.refuse('PROJECT_CONFLICT', 'This conversation works in /srv/bakery.');
  await vi.waitFor(() => expect(t.status()).toMatch(/bakery/));
  t.submit('/project');
  await vi.waitFor(() => expect(t.log()).toContain('Current project: /srv/bakery'));
});

test('chat: messages queued behind a refused one wait for the user too', async () => {
  const t = await mount('chat');
  t.submit('one');
  const first = t.last();
  t.submit('two');
  expect(t.status()).toContain('shop');
  t.socket.receive(errorFrame('PROJECT_UNAVAILABLE', OUTSIDE, first));
  // `two` went to the server's queue behind it: it is taken back too.
  expect(t.folders()).toHaveLength(2);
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
  await vi.waitFor(() => expect(t.log()).toContain('Current project: /srv/allowed'));
  expect(t.folders()).toEqual([['one', FOLDER], ['one', '/srv/allowed']]);
});
