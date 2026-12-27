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
}));
vi.mock('./gateway-adapter', () => ({ GatewayAdapter: class {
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

beforeEach(() => { gateway.sendCommand.mockClear(); gateway.sendChat.mockClear(); gateway.stopAgent.mockClear(); gateway.stopSession.mockClear(); installOctipusKeybindings({}); });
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
  expect(t.chats()).toEqual(['first']);
  expect(t.screen()).toContain('⧗ queued 1 · then write the summary');
  expect(t.composer.getText()).toBe('');
  await t.app.stop();
});

test('a turn that takes no steer queues it; an unconfirmed steer says so', async () => {
  const t = mount();
  t.submit('first');
  t.submit('change of plan');
  gateway.listener({ kind: 'delivery', outcome: 'refused', turnId: t.turnId(), reason: 'This agent reads new messages only between turns.' });
  expect(t.screen()).toContain('⧗ queued 1 · change of plan');
  expect(t.screen()).toContain('It waits for the turn to end.');
  expect(t.screen()).not.toContain('waiting to be read');
  t.submit('one more thing');
  gateway.listener({ kind: 'delivery', outcome: 'steered', turnId: t.turnId(), reason: 'The turn ended just as it took this message.' });
  expect(t.screen()).toContain('Delivery not confirmed: The turn ended just as it took this message.');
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
  expect(t.chats()).toEqual(['first']);
  t.key(ALT_G);
  expect(t.chats()).toEqual(['first', 'queued message']);
  expect(t.mode()).toBe('steer');
  expect(t.screen()).not.toContain('⧗ queued');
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
    expect(t.chats()).toEqual(['first']);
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
