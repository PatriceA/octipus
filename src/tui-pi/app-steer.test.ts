/** Steering v2 S7b: Enter steers the running turn (the default), Alt+Enter queues, receipts and Esc. */
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import type { Container, TUI } from '@/tui-kit';
import { OctipusTuiApp } from './app';
import { Composer } from './components/composer';
import type { AgentSessionEvent } from './gateway-adapter';
import { installOctipusKeybindings } from './keybindings';
import type { FollowUp } from './settings';

const gateway = vi.hoisted(() => ({
  listener: (_event: AgentSessionEvent) => {},
  sendCommand: vi.fn((..._args: unknown[]) => true),
  sendChat: vi.fn((..._args: unknown[]) => true),
  stopAgent: vi.fn((..._args: unknown[]) => true),
  stopSession: vi.fn((..._args: unknown[]) => true),
  queueList: vi.fn((..._args: unknown[]) => true),
  queueCancel: vi.fn((..._args: unknown[]) => true),
  queuePromote: vi.fn((..._args: unknown[]) => true),
}));
vi.mock('./gateway-adapter', () => ({ GatewayAdapter: class {
  queueList = gateway.queueList;
  queueCancel = gateway.queueCancel;
  queueHold = gateway.queueCancel;
  queueRelease = gateway.queueCancel;
  queuePromote = gateway.queuePromote;
  on(listener: (event: AgentSessionEvent) => void) { gateway.listener = listener; }
  sendCommand = gateway.sendCommand;
  sendChat = gateway.sendChat;
  stopAgent = gateway.stopAgent;
  stopSession = gateway.stopSession;
  getWorkspace() { return null; }
  isConnected() { return true; }
  disconnect() {}
} }));
vi.mock('@/client/cli-session', () => ({ readCliSession: () => null, clearCliSession: () => {} }));

const strip = (lines: readonly string[]) => lines.join('\n').replace(/\x1b\[[0-9;]*m/g, '');
const ESC = '\x1b';

function mount(options: { followUp?: FollowUp; settingsPath?: string; projectPath?: string } = {}) {
  let root!: Container;
  let input: (data: string) => unknown = () => undefined;
  const tui = {
    addChild: (child: Container) => { root = child; }, setFocus: vi.fn(), requestRender: vi.fn(), hasOverlay: () => false,
    addInputListener: (fn: (data: string) => unknown) => { input = fn; }, terminal: { rows: 30, columns: 100 },
  } as unknown as TUI;
  const app = new OctipusTuiApp(tui, { followUp: options.followUp ?? 'steer', ...(options.settingsPath ? { settingsPath: options.settingsPath } : {}), ...(options.projectPath ? { projectPath: options.projectPath } : {}) });
  const composer = root.children.find((c) => c instanceof Composer) as Composer;
  gateway.listener({ kind: 'status', status: 'connected' });
  return {
    app, composer,
    submit: (text: string) => composer.onSubmit?.(text),
    screen: () => strip(root.render(100)),
    key: (data: string) => input(data),
    chats: () => gateway.sendChat.mock.calls.map(call => call[1]),
    /** The turn id the latest send carried: the gateway echoes it on that turn's answer. */
    turnId: () => gateway.sendChat.mock.calls.at(-1)?.[5] as string,
    /** The mode the latest send asked for. */
    mode: () => gateway.sendChat.mock.calls.at(-1)?.[4],
  };
}

beforeEach(() => { gateway.sendCommand.mockClear(); gateway.sendChat.mockClear(); gateway.stopAgent.mockClear(); gateway.stopSession.mockClear(); gateway.queueList.mockClear(); gateway.queueCancel.mockClear(); gateway.queuePromote.mockClear(); installOctipusKeybindings({}); });
afterEach(() => { vi.useRealTimers(); });

const ALT_ENTER = '\x1b\r';
const ALT_G = '\x1bg';

test('Enter during a turn steers it; the note waits for the read receipt', async () => {
  const t = mount();
  t.submit('first');
  t.submit('use the staging database');
  expect(t.chats()).toEqual(['first', 'use the staging database']);
  expect(t.mode()).toBe('steer');
  const steer = t.turnId();
  expect(t.screen()).toContain('Steer · waiting to be read');
  expect(t.screen()).not.toContain('⧗ queued');
  gateway.listener({ kind: 'delivery', outcome: 'steered', turnId: steer });
  expect(t.screen()).toContain('Steer · waiting to be read');
  gateway.listener({ kind: 'steering', stage: 'submitted', id: 'batch-1', count: 1 });
  gateway.listener({ kind: 'steering', stage: 'read', id: 'batch-1' });
  expect(t.screen()).not.toContain('waiting to be read');
  expect(t.screen()).toContain('Sent mid-turn: the agent read it');
  await t.app.stop();
});

test('Alt+Enter does the other one: the message waits for the turn to end', async () => {
  const t = mount();
  t.submit('first');
  t.composer.setText('then write the summary');
  t.key(ALT_ENTER);
  // It waits in the server's queue for the turn to end.
  expect(t.chats()).toEqual(['first', 'then write the summary']);
  expect(t.mode()).toBe('queue');
  expect(t.screen()).toContain('⧗ queued 1 · then write the summary');
  expect(t.composer.getText()).toBe('');
  await t.app.stop();
});

test('a turn that takes no steer queues it; an unconfirmed steer says so', async () => {
  const t = mount();
  t.submit('first');
  t.submit('change of plan');
  gateway.listener({ kind: 'delivery', outcome: 'refused', turnId: t.turnId(), reason: 'This agent reads new messages only between turns.' });
  // Sent again, to wait in the server's queue.
  expect(t.chats()).toEqual(['first', 'change of plan', 'change of plan']);
  expect(t.mode()).toBe('queue');
  expect(t.screen()).toContain('⧗ queued 1 · change of plan');
  expect(t.screen()).toContain('It waits for the turn to end.');
  expect(t.screen()).not.toContain('waiting to be read');
  t.submit('one more thing');
  gateway.listener({ kind: 'delivery', outcome: 'steered', turnId: t.turnId(), reason: 'The turn ended just as it took this message.' });
  expect(t.screen()).toContain('Delivery not confirmed: The turn ended just as it took this message.');
  await t.app.stop();
});

test('a steer kept while the turn is starting joins it, and is never sent twice (S5 point 5)', async () => {
  const t = mount();
  t.submit('first');
  t.submit('use the staging database');
  const steer = t.turnId();
  const reason = 'The turn is still starting: your message joins it once it runs.';
  gateway.listener({ kind: 'delivery', outcome: 'queued', turnId: steer, followupId: 'f-1', reason, parked: true });
  // Kept by the server: not sent again, still waiting.
  expect(t.chats()).toEqual(['first', 'use the staging database']);
  expect(t.screen()).toContain(reason);
  expect(t.screen()).toContain('Steer · waiting to be read');
  // Listed by the server as kept, it is still shown once, as the steer.
  gateway.listener({ kind: 'queue', items: [{ id: 'f-1', content: 'use the staging database', status: 'pending', position: 0, mode: 'steer', hasFiles: false, createdAt: new Date().toISOString(), turnId: steer }] });
  expect(t.screen()).not.toContain('⧗ queued');
  // The turn runs; the server steers it in (the promoted echo).
  gateway.listener({ kind: 'delivery', outcome: 'steered', turnId: steer });
  gateway.listener({ kind: 'steering', stage: 'submitted', id: 'batch-1', count: 1 });
  gateway.listener({ kind: 'steering', stage: 'read', id: 'batch-1' });
  expect(t.screen()).toContain('Sent mid-turn: the agent read it');
  // One the running agent refused after all runs as its own turn: still not sent again.
  t.submit('and keep the logs');
  const second = t.turnId();
  gateway.listener({ kind: 'delivery', outcome: 'queued', turnId: second, followupId: 'f-2', reason, parked: true });
  gateway.listener({ kind: 'delivery', outcome: 'queued', turnId: second, followupId: 'f-2', reason: 'The running agent cannot take guidance.' });
  expect(t.chats()).toEqual(['first', 'use the staging database', 'and keep the logs']);
  expect(t.screen()).toContain('The running agent cannot take guidance. It waits for the turn to end.');
  await t.app.stop();
});

test('Esc puts the steers the agent had not read back in the composer, ahead of the queue', async () => {
  const t = mount();
  t.submit('first');
  gateway.listener({ kind: 'agent.start', role: 'general', model: 'm', nodeId: 'root-1', root: true });
  t.submit('prefer the smaller fix');
  gateway.listener({ kind: 'delivery', outcome: 'steered', turnId: t.turnId() });
  t.composer.setText('queued too');
  t.key(ALT_ENTER);
  t.key(ESC);
  expect(gateway.stopAgent.mock.calls.length + gateway.stopSession.mock.calls.length).toBe(1);
  expect(t.composer.getText()).toBe('prefer the smaller fix\nqueued too');
  expect(t.screen()).toContain('> prefer the smaller fix');
  expect(t.screen()).not.toContain('waiting to be read');
  await t.app.stop();
});

test('Alt+G steers the first queued message without images', async () => {
  const t = mount({ followUp: 'queue' });
  t.submit('first');
  t.submit('queued message');
  const queued = t.turnId();
  gateway.listener({ kind: 'delivery', outcome: 'queued', turnId: queued, followupId: 'f-1' });
  t.key(ALT_G);
  // The server steers its kept row into the running turn.
  expect(gateway.queuePromote).toHaveBeenCalledWith(expect.any(String), 'f-1');
  gateway.listener({ kind: 'queue.result', op: 'chat.queue.promote', id: 'f-1', result: 'done' });
  expect(t.screen()).not.toContain('⧗ queued');
  expect(t.screen()).toContain('Steer · waiting to be read');
  gateway.listener({ kind: 'steering', stage: 'read', count: 1 });
  expect(t.screen()).not.toContain('waiting to be read');
  await t.app.stop();
});

test('Alt+G says why when the running turn takes no steer', async () => {
  const t = mount({ followUp: 'queue' });
  t.submit('first');
  t.submit('queued message');
  gateway.listener({ kind: 'delivery', outcome: 'queued', turnId: t.turnId(), followupId: 'f-1' });
  t.key(ALT_G);
  gateway.listener({ kind: 'queue.result', op: 'chat.queue.promote', id: 'f-1', result: 'refused', reason: 'This agent reads new messages only between turns.' });
  expect(t.screen()).toContain('only between turns. It waits for the turn to end.');
  expect(t.screen()).toContain('⧗ queued 1 · queued message');
  await t.app.stop();
});

test('/followup saves the default in tui.json', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'octipus-followup-'));
  try {
    const settingsPath = join(dir, 'tui.json');
    const t = mount({ settingsPath });
    t.submit('/followup queue');
    expect(JSON.parse(readFileSync(settingsPath, 'utf8'))).toMatchObject({ followUp: 'queue' });
    expect(t.screen()).toContain('While a turn runs, Enter: queue');
    t.submit('first');
    t.submit('after it');
    expect(t.mode()).toBe('queue');
    expect(t.screen()).toContain('⧗ queued 1 · after it');
    t.submit('/followup interrupt');
    expect(t.screen()).toContain('unknown follow-up "interrupt"');
    await t.app.stop();
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('a steer the server does not take comes back to the composer, and names no folder once the chat has begun', async () => {
  const t = mount({ projectPath: '/srv/app' });
  t.submit('first');
  gateway.listener({ kind: 'delivery', outcome: 'queued', turnId: t.turnId() });
  t.submit('second');
  expect(gateway.sendChat.mock.calls.map(call => call[2])).toEqual(['/srv/app', undefined]);
  gateway.listener({ kind: 'error', code: 'RATE_LIMITED', message: 'Too many messages', turnId: t.turnId() });
  expect(t.composer.getText()).toBe('second');
  expect(t.screen()).not.toContain('waiting to be read');
  await t.app.stop();
});

test('a refused first message and its refused steer come back in the order they were sent', async () => {
  const t = mount({ projectPath: '/srv/app' });
  t.submit('first');
  const first = t.turnId();
  t.submit('second');
  const steer = t.turnId();
  for (const turnId of [first, steer]) gateway.listener({ kind: 'error', code: 'SESSION_ERROR', message: 'Database is away', turnId });
  expect(t.composer.getText()).toBe('first\nsecond');
  await t.app.stop();
});

test('a steer that Esc brought back does not come back twice', async () => {
  const t = mount();
  t.submit('first');
  gateway.listener({ kind: 'delivery', outcome: 'queued', turnId: t.turnId() });
  t.submit('second');
  const steer = t.turnId();
  t.key(ESC);
  gateway.listener({ kind: 'error', code: 'RATE_LIMITED', message: 'Too many messages', turnId: steer });
  expect(t.composer.getText()).toBe('second');
  await t.app.stop();
});

test('a steer the turn never read leaves the transcript and runs from the queue (S8)', async () => {
  const t = mount();
  t.submit('first');
  const first = t.turnId();
  t.submit('use the staging database');
  const steer = t.turnId();
  gateway.listener({ kind: 'delivery', outcome: 'steered', turnId: steer });
  expect(t.screen()).toContain('│ use the staging database');
  // The turn failed before reading it: the server put it back in the queue.
  gateway.listener({ kind: 'steering', stage: 'returned', messageId: 'msg-2', turnId: steer });
  gateway.listener({ kind: 'queue', items: [{ id: 'f-7', content: 'use the staging database', status: 'pending', position: 1, mode: 'auto', hasFiles: false, createdAt: '2026-12-27T00:00:00Z', turnId: steer }] });
  expect(t.screen()).not.toContain('│ use the staging database');
  expect(t.screen()).not.toContain('waiting to be read');
  expect(t.screen()).toContain('back in the queue and runs on its own');
  expect(t.screen()).toContain('⧗ queued 1 · use the staging database');
  // A later read receipt is not taken for it.
  gateway.listener({ kind: 'steering', stage: 'read', count: 1 });
  expect(t.screen()).not.toContain('the agent read it');
  // The first turn ends; the returned one starts as its own message.
  gateway.listener({ kind: 'message', role: 'assistant', content: 'Failed.', turnId: first });
  gateway.listener({ kind: 'sent', messageId: 'msg-3', turnId: steer });
  expect(t.screen()).toContain('│ use the staging database');
  await t.app.stop();
});
