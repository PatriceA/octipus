/** Esc stops the running turn; messages typed during a turn wait in the server's queue, visibly, and run when it ends. */
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import type { Container, TUI } from '@/tui-kit';
import { OctipusTuiApp } from './app';
import { Composer } from './components/composer';
import type { AgentSessionEvent } from './gateway-adapter';
import { installOctipusKeybindings } from './keybindings';

const gateway = vi.hoisted(() => ({
  listener: (_event: AgentSessionEvent) => {},
  sendCommand: vi.fn((..._args: unknown[]) => true),
  sendChat: vi.fn((..._args: unknown[]) => true),
  stopAgent: vi.fn((..._args: unknown[]) => true),
  stopSession: vi.fn((..._args: unknown[]) => true),
  queueList: vi.fn((..._args: unknown[]) => true),
  queueCancel: vi.fn((..._args: unknown[]) => true),
  queueHold: vi.fn((..._args: unknown[]) => true),
  queueRelease: vi.fn((..._args: unknown[]) => true),
  queuePromote: vi.fn((..._args: unknown[]) => true),
}));
vi.mock('./gateway-adapter', () => ({ GatewayAdapter: class {
  queueList = gateway.queueList;
  queueCancel = gateway.queueCancel;
  queueHold = gateway.queueHold;
  queueRelease = gateway.queueRelease;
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

function mount(options: { sessionId?: string } = {}) {
  let root!: Container;
  let input: (data: string) => unknown = () => undefined;
  const tui = {
    addChild: (child: Container) => { root = child; }, setFocus: vi.fn(), requestRender: vi.fn(), hasOverlay: () => false,
    addInputListener: (fn: (data: string) => unknown) => { input = fn; }, terminal: { rows: 30, columns: 100 },
  } as unknown as TUI;
  // These tests hold messages typed during a turn; steering has its own (app-steer.test.ts).
  const app = new OctipusTuiApp(tui, { followUp: 'queue', ...options });
  const composer = root.children.find((c) => c instanceof Composer) as Composer;
  const started = new Set<string>();
  gateway.listener({ kind: 'status', status: 'connected' });
  return {
    app, composer,
    submit: (text: string) => composer.onSubmit?.(text),
    screen: () => strip(root.render(100)),
    key: (data: string) => input(data),
    chats: () => gateway.sendChat.mock.calls.map(call => call[1]),
    /** The turn id the latest send carried: the gateway echoes it on that turn's answer. */
    turnId: () => gateway.sendChat.mock.calls.at(-1)?.[5] as string,
    /** The turn id the send of `text` carried. */
    turnOf: (text: string) => gateway.sendChat.mock.calls.find(call => call[1] === text)?.[5] as string,
    /** The mode the send of `text` asked for (`queue`: it waits in the server's queue). */
    modeOf: (text: string) => gateway.sendChat.mock.calls.find(call => call[1] === text)?.[4],
    /** Whether the chat counts a turn as running. */
    running: () => (app as unknown as { turn: unknown }).turn !== null,
    /** The server starts the oldest message it kept (S7c): `chat.sent` with its turn id. */
    runNext: () => {
      const next = gateway.sendChat.mock.calls.find(call => call[4] === 'queue' && !started.has(String(call[5])));
      if (!next) throw new Error('nothing queued');
      started.add(String(next[5]));
      gateway.listener({ kind: 'sent', messageId: `msg-${started.size}`, turnId: String(next[5]) });
    },
  };
}

beforeEach(() => { gateway.sendCommand.mockClear(); gateway.sendChat.mockClear(); gateway.stopAgent.mockClear(); gateway.stopSession.mockClear(); gateway.queueList.mockClear(); gateway.queueCancel.mockClear(); gateway.queueHold.mockClear(); gateway.queueRelease.mockClear(); gateway.queuePromote.mockClear(); installOctipusKeybindings({}); });
afterEach(() => { vi.useRealTimers(); });

test('a message typed during a turn waits in the server\'s queue above the composer and runs when the turn ends', async () => {
  const t = mount();
  t.submit('first');
  t.submit('second');
  t.submit('third');
  // The server keeps them: they run after the turn even if this terminal closes.
  expect(t.chats()).toEqual(['first', 'second', 'third']);
  expect([t.modeOf('first'), t.modeOf('second'), t.modeOf('third')]).toEqual([undefined, 'queue', 'queue']);
  expect(t.screen()).toContain('⧗ queued 1 · second');
  expect(t.screen()).toContain('⧗ queued 2 · third');
  expect(t.screen()).toContain('sent when the turn ends');
  gateway.listener({ kind: 'message', role: 'assistant', content: 'Reply one', turnId: t.turnOf('first') });
  expect(t.running()).toBe(false);
  // One at a time, as its own turn: the server starts the next.
  t.runNext();
  expect(t.running()).toBe(true);
  expect(t.screen()).not.toContain('queued 2');
  expect(t.screen()).toContain('⧗ queued 1 · third');
  gateway.listener({ kind: 'error', message: 'CHAT_ERROR: model failed', code: 'CHAT_ERROR', turnId: t.turnOf('second') });
  t.runNext();
  expect(t.screen()).not.toContain('⧗ queued');
  expect(t.chats()).toEqual(['first', 'second', 'third']);
  await t.app.stop();
});

test('a queued message can be taken back to edit or remove it before it is sent', async () => {
  const t = mount();
  t.submit('first');
  t.submit('typo mesage');
  gateway.listener({ kind: 'delivery', outcome: 'queued', turnId: t.turnOf('typo mesage'), followupId: 'f-1' });
  t.key('\x1be'); // Alt+E
  // Held first, so it cannot start while it is taken back.
  expect(gateway.queueHold).toHaveBeenCalledWith(expect.any(String), 'f-1');
  expect(gateway.queueCancel).not.toHaveBeenCalled();
  expect(t.screen()).not.toContain('⧗ queued');
  expect(t.screen()).toContain('Taking it back');
  gateway.listener({ kind: 'queue.result', op: 'chat.queue.edit', id: 'f-1', result: 'done' });
  expect(t.composer.getText()).toBe('typo mesage');
  // The server drops its row; its cancellation says nothing here.
  expect(gateway.queueCancel).toHaveBeenCalledWith(expect.any(String), 'f-1');
  gateway.listener({ kind: 'chat.error', message: 'Cancelled', cancelled: true, turnId: t.turnOf('typo mesage') });
  expect(t.screen()).not.toContain('did not run');
  gateway.listener({ kind: 'message', role: 'assistant', content: 'Reply', turnId: t.turnOf('first') });
  expect(t.running()).toBe(false);
  // Nothing left in the queue: the next message starts a turn.
  t.submit('fixed message');
  expect(t.modeOf('fixed message')).toBeUndefined();
  await t.app.stop();
});

test('a message taken back before the server named its row is cancelled once it does', async () => {
  const t = mount();
  t.submit('first');
  t.submit('too quick');
  t.key('\x1be'); // Alt+E, before the delivery answer
  expect(t.screen()).not.toContain('⧗ queued');
  expect(gateway.queueHold).not.toHaveBeenCalled();
  gateway.listener({ kind: 'delivery', outcome: 'queued', turnId: t.turnOf('too quick'), followupId: 'f-2' });
  expect(gateway.queueHold).toHaveBeenCalledWith(expect.any(String), 'f-2');
  gateway.listener({ kind: 'queue.result', op: 'chat.queue.edit', id: 'f-2', result: 'done' });
  expect(gateway.queueCancel).toHaveBeenCalledWith(expect.any(String), 'f-2');
  expect(t.composer.getText()).toBe('too quick');
  expect(t.screen()).not.toContain('⧗ queued');
  await t.app.stop();
});

test('Esc stops the running turn by its root agent; queued messages come back to the composer', async () => {
  const t = mount();
  t.submit('long task');
  gateway.listener({ kind: 'agent.start', role: 'general', model: 'm', nodeId: 'root-1', root: true });
  gateway.listener({ kind: 'agent.start', role: 'research', model: 'm', nodeId: 'child-1', subagent: true });
  t.submit('follow-up');
  expect(t.key(ESC)).toEqual({ consume: true });
  expect(gateway.stopAgent).toHaveBeenCalledWith('root-1');
  expect(t.screen()).toContain('Stopping the turn (Esc)');
  expect(t.composer.getText()).toBe('follow-up');
  gateway.listener({ kind: 'agent.stopped', agentId: 'root-1', root: true });
  // The stop dropped it on the server; nothing runs by itself.
  expect(t.chats()).toEqual(['long task', 'follow-up']);
  expect(t.screen()).not.toContain('⧗ queued');
  // The agent is idle now: the second Esc clears the draft.
  t.key(ESC);
  expect(t.composer.getText()).toBe('');
  await t.app.stop();
});

test('Esc before the root agent is known stops this session, never the user-wide abort; a second Esc while stopping does not send another', async () => {
  const t = mount();
  t.submit('quick');
  t.key(ESC);
  t.key(ESC);
  expect(gateway.sendCommand.mock.calls.filter(call => call[0] === 'abort')).toHaveLength(0);
  expect(gateway.stopSession).toHaveBeenCalledTimes(1);
  expect(gateway.stopAgent).not.toHaveBeenCalled();
  expect(t.screen()).toContain('Already stopping the turn');
  await t.app.stop();
});

test('with no turn running, one Esc warns and keeps the draft; a second within the window clears it', async () => {
  vi.useFakeTimers();
  const t = mount();
  t.composer.setText('keep me');
  t.key(ESC);
  expect(t.composer.getText()).toBe('keep me');
  expect(t.screen()).toContain('Esc again to clear the draft');
  vi.advanceTimersByTime(2000);
  expect(t.screen()).not.toContain('Esc again');
  t.key(ESC);
  expect(t.composer.getText()).toBe('keep me');
  t.key(ESC);
  expect(t.composer.getText()).toBe('');
  // An empty composer leaves Esc to whoever else wants it.
  expect(t.key(ESC)).toBeUndefined();
  await t.app.stop();
});

test('slash commands run during a turn instead of queueing', async () => {
  const t = mount();
  t.submit('working');
  t.submit('/status');
  expect(gateway.sendCommand).toHaveBeenCalledWith('status', undefined);
  expect(t.screen()).not.toContain('⧗ queued');
  await t.app.stop();
});

test('the turn a subagent finishing does not end; the root finishing waits for its answer', async () => {
  const t = mount();
  t.submit('fan out');
  gateway.listener({ kind: 'agent.start', role: 'general', model: 'm', nodeId: 'root-1', root: true });
  gateway.listener({ kind: 'agent.start', role: 'research', model: 'm', nodeId: 'child-1', subagent: true });
  t.submit('later');
  gateway.listener({ kind: 'agent.end', stats: { tokens: 1, cost: 0 }, nodeId: 'child-1', role: 'research', root: false });
  expect(t.running()).toBe(true);
  gateway.listener({ kind: 'agent.end', stats: { tokens: 1, cost: 0 }, nodeId: 'root-1', role: 'general', root: true });
  expect(t.running()).toBe(true);
  gateway.listener({ kind: 'message', role: 'assistant', content: 'Fanned out.', turnId: t.turnOf('fan out') });
  expect(t.running()).toBe(false);
  t.runNext();
  expect(t.screen()).not.toContain('⧗ queued');
  await t.app.stop();
});

test('a root that finished without an answer ends the turn after a grace period', async () => {
  vi.useFakeTimers();
  const t = mount();
  t.submit('lost answer');
  gateway.listener({ kind: 'agent.start', role: 'general', model: 'm', nodeId: 'root-1', root: true });
  t.submit('next');
  gateway.listener({ kind: 'agent.end', stats: { tokens: 1, cost: 0 }, nodeId: 'root-1', role: 'general', root: true });
  vi.advanceTimersByTime(4000);
  expect(t.running()).toBe(true);
  vi.advanceTimersByTime(2000);
  expect(t.running()).toBe(false);
  await t.app.stop();
});

test("a command's answer from another client does not end the running turn", async () => {
  const t = mount();
  t.submit('first');
  t.submit('second');
  gateway.listener({ kind: 'message', role: 'assistant', content: 'Status: working', turnId: 'other-tab', control: true });
  expect(t.screen()).toContain('Status: working');
  expect(t.running()).toBe(true);
  gateway.listener({ kind: 'message', role: 'assistant', content: 'Reply one', turnId: t.turnOf('first') });
  t.runNext();
  // Its own command is answered like a turn: the queue goes on.
  gateway.listener({ kind: 'message', role: 'assistant', content: 'Cleared', turnId: t.turnOf('second'), control: true });
  expect(t.running()).toBe(false);
  t.submit('third');
  expect(t.chats()).toEqual(['first', 'second', 'third']);
  expect(t.modeOf('third')).toBeUndefined();
  await t.app.stop();
});

test("a command's answer does not end a turn another client started", async () => {
  const t = mount();
  gateway.listener({ kind: 'agent.start', role: 'general', model: 'm', nodeId: 'root-1', root: true });
  t.submit('next');
  gateway.listener({ kind: 'message', role: 'assistant', content: 'Status: working', turnId: 'other-tab', control: true });
  expect(t.running()).toBe(true);
  // It waits in the server's queue behind the other client's turn.
  expect(t.modeOf('next')).toBe('queue');
  gateway.listener({ kind: 'message', role: 'assistant', content: 'Reply', turnId: 'their-turn' });
  expect(t.running()).toBe(false);
  t.runNext();
  expect(t.running()).toBe(true);
  expect(t.screen()).not.toContain('⧗ queued');
  await t.app.stop();
});

const keptRow = (id: string, content: string, turnId: string, status: 'pending' | 'interrupted' = 'pending') =>
  ({ id, content, status, position: 1, mode: 'queue', hasFiles: false, createdAt: '2026-12-27T00:00:00Z', turnId });

test('a new chat asks for no kept rows: the server has no such session yet', async () => {
  const t = mount();
  expect(gateway.queueList).not.toHaveBeenCalled();
  await t.app.stop();
});

test('rows the server kept from an earlier run show after connecting, and their turn starts here', async () => {
  const t = mount({ sessionId: '22222222-2222-4222-8222-222222222222' });
  expect(gateway.queueList).toHaveBeenCalledWith('22222222-2222-4222-8222-222222222222');
  gateway.listener({ kind: 'queue', items: [keptRow('f-9', 'left from before', 't-old')] });
  expect(t.screen()).toContain('⧗ queued 1 · left from before');
  // Typed now, it waits behind the kept one.
  t.submit('typed now');
  expect(t.modeOf('typed now')).toBe('queue');
  gateway.listener({ kind: 'sent', messageId: 'msg-1', turnId: 't-old' });
  expect(t.running()).toBe(true);
  gateway.listener({ kind: 'queue', items: [{ ...keptRow('f-9', 'left from before', 't-old'), status: 'dispatching' }] });
  expect(t.screen()).toContain('⧗ queued 1 · typed now');
  expect(t.screen()).not.toContain('queued 2');
  await t.app.stop();
});

test('a row interrupted by a server restart is shown, never waited for', async () => {
  const t = mount();
  gateway.listener({ kind: 'queue', items: [keptRow('f-3', 'half done', 't-3', 'interrupted')] });
  expect(t.screen()).toContain('⚠ not run (server restart) · half done');
  t.submit('fresh');
  expect(t.modeOf('fresh')).toBeUndefined();
  expect(t.running()).toBe(true);
  await t.app.stop();
});

test('a kept message another tab\'s /stop dropped says so and leaves the queue', async () => {
  const t = mount();
  t.submit('first');
  t.submit('second');
  gateway.listener({ kind: 'chat.error', message: 'Dropped by /stop before it ran', cancelled: true, turnId: t.turnOf('second') });
  expect(t.screen()).toContain('A queued message did not run: Dropped by /stop before it ran');
  expect(t.screen()).not.toContain('⧗ queued');
  // The running turn is not the one that failed.
  expect(t.running()).toBe(true);
  await t.app.stop();
});

test('a message refused by the queue goes back to the composer', async () => {
  const t = mount();
  t.submit('first');
  t.submit('too long for the queue');
  gateway.listener({ kind: 'delivery', outcome: 'refused', turnId: t.turnOf('too long for the queue'), reason: 'the queue is full' });
  expect(t.composer.getText()).toBe('too long for the queue');
  expect(t.screen()).toContain('Message not queued: the queue is full');
  expect(t.screen()).not.toContain('⧗ queued');
  await t.app.stop();
});

test('the server listing this client\'s own new turn for a moment does not show it as queued', async () => {
  const t = mount();
  t.submit('right away');
  gateway.listener({ kind: 'queue', items: [keptRow('f-1', 'right away', t.turnOf('right away'))] });
  expect(t.screen()).not.toContain('⧗ queued');
  gateway.listener({ kind: 'message', role: 'assistant', content: 'Answered.', turnId: t.turnOf('right away') });
  expect(t.running()).toBe(false);
  t.submit('next');
  expect(t.modeOf('next')).toBeUndefined();
  await t.app.stop();
});

// ── Review of S7c: the races between the server's order and the turn here ──

test('a kept row the server claimed is the turn before its chat.sent: nothing local overtakes it', async () => {
  const t = mount();
  t.submit('first');
  t.submit('second');
  gateway.listener({ kind: 'delivery', outcome: 'queued', turnId: t.turnOf('second'), followupId: 'f-1' });
  gateway.listener({ kind: 'queue', items: [keptRow('f-1', 'second', t.turnOf('second'))] });
  gateway.listener({ kind: 'message', role: 'assistant', content: 'Reply one', turnId: t.turnOf('first') });
  // Claimed: dispatching, and its chat.sent is still to come.
  gateway.listener({ kind: 'queue', items: [{ ...keptRow('f-1', 'second', t.turnOf('second')), status: 'dispatching' }] });
  expect(t.running()).toBe(true);
  t.submit('typed in the gap');
  expect(t.modeOf('typed in the gap')).toBe('queue');
  gateway.listener({ kind: 'sent', messageId: 'msg-2', turnId: t.turnOf('second') });
  expect(t.running()).toBe(true);
  expect(t.screen().split('second').length - 1).toBe(1);
  await t.app.stop();
});

test('a take-back that comes too late leaves the message queued and running, not duplicated', async () => {
  const t = mount();
  t.submit('first');
  t.submit('second');
  gateway.listener({ kind: 'delivery', outcome: 'queued', turnId: t.turnOf('second'), followupId: 'f-1' });
  t.key('\x1be'); // Alt+E
  gateway.listener({ kind: 'queue.result', op: 'chat.queue.edit', id: 'f-1', result: 'dispatched' });
  expect(t.composer.getText()).toBe('');
  expect(gateway.queueCancel).not.toHaveBeenCalled();
  expect(t.screen()).toContain('Too late to take it back');
  gateway.listener({ kind: 'message', role: 'assistant', content: 'Reply one', turnId: t.turnOf('first') });
  gateway.listener({ kind: 'sent', messageId: 'msg-2', turnId: t.turnOf('second') });
  expect(t.running()).toBe(true);
  await t.app.stop();
});

test('Esc cancels each kept row too; one that still starts is the turn here', async () => {
  const t = mount();
  t.submit('first');
  gateway.listener({ kind: 'agent.start', role: 'general', model: 'm', nodeId: 'root-1', root: true });
  t.submit('second');
  gateway.listener({ kind: 'delivery', outcome: 'queued', turnId: t.turnOf('second'), followupId: 'f-1' });
  t.key(ESC);
  // The server's stop drops kept rows only while the root runs: each is cancelled as well.
  expect(gateway.queueCancel).toHaveBeenCalledWith(expect.any(String), 'f-1');
  expect(t.composer.getText()).toBe('second');
  gateway.listener({ kind: 'agent.stopped', agentId: 'root-1', root: true });
  expect(t.running()).toBe(false);
  // It had been claimed already: it runs, and is tracked.
  gateway.listener({ kind: 'queue.result', op: 'chat.queue.cancel', id: 'f-1', result: 'missing' });
  gateway.listener({ kind: 'sent', messageId: 'msg-2', turnId: t.turnOf('second') });
  expect(t.running()).toBe(true);
  expect(t.screen()).toContain('had already started when it was taken back');
  await t.app.stop();
});

test('a server without a kept queue: the message runs after the turn, and says it cannot be taken back', async () => {
  const t = mount();
  t.submit('first');
  t.submit('second');
  gateway.listener({ kind: 'delivery', outcome: 'queued', turnId: t.turnOf('second') });
  expect(t.screen()).toContain('⧗ queued 1 · second');
  t.key('\x1be'); // Alt+E
  expect(gateway.queueHold).not.toHaveBeenCalled();
  expect(t.screen()).toContain('cannot be taken back');
  expect(t.composer.getText()).toBe('');
  gateway.listener({ kind: 'message', role: 'assistant', content: 'Reply one', turnId: t.turnOf('first') });
  t.runNext();
  expect(t.running()).toBe(true);
  expect(t.screen()).not.toContain('⧗ queued');
  await t.app.stop();
});

test('a queued send lost with the connection comes back to the composer after the reconnect', async () => {
  const t = mount({ sessionId: '33333333-3333-4333-8333-333333333333' });
  t.submit('first');
  t.submit('lost in transit');
  gateway.listener({ kind: 'status', status: 'disconnected' });
  gateway.listener({ kind: 'status', status: 'connected' });
  // The list after the reconnect does not have it.
  gateway.listener({ kind: 'queue', items: [] });
  expect(t.composer.getText()).toBe('lost in transit');
  expect(t.screen()).toContain('may not have reached the server');
  expect(t.screen()).not.toContain('⧗ queued');
  await t.app.stop();
});

test('an error frame answering a send to the queue takes it out of the queue', async () => {
  const t = mount();
  t.submit('first');
  t.submit('rate limited');
  gateway.listener({ kind: 'error', message: 'RATE_LIMITED: Rate limited. Retry after 3s', code: 'RATE_LIMITED', turnId: t.turnOf('rate limited') });
  expect(t.screen()).not.toContain('⧗ queued');
  expect(t.composer.getText()).toBe('rate limited');
  expect(t.running()).toBe(true);
  await t.app.stop();
});

test('an interrupted row stays shown after Esc: the stop leaves it on the server', async () => {
  const t = mount();
  gateway.listener({ kind: 'queue', items: [keptRow('f-3', 'half done', 't-3', 'interrupted')] });
  t.submit('first');
  t.key(ESC);
  expect(t.screen()).toContain('⚠ not run (server restart) · half done');
  expect(gateway.queueCancel).not.toHaveBeenCalled();
  await t.app.stop();
});

test('a queued turn that starts before the answer of the one it waited for goes below that answer', async () => {
  const t = mount();
  t.submit('first');
  t.submit('second');
  gateway.listener({ kind: 'sent', messageId: 'msg-2', turnId: t.turnOf('second') });
  // Still the first turn until its answer.
  gateway.listener({ kind: 'message', role: 'assistant', content: 'First answer.', turnId: t.turnOf('first') });
  expect(t.running()).toBe(true);
  const screen = t.screen();
  expect(screen.indexOf('First answer.')).toBeLessThan(screen.lastIndexOf('second'));
  await t.app.stop();
});

// ── Second review of S7c ──

test('an edit asked before the row was named comes back when the send turns out lost', async () => {
  const t = mount({ sessionId: '44444444-4444-4444-8444-444444444444' });
  t.submit('first');
  t.submit('lost edit');
  gateway.listener({ kind: 'status', status: 'disconnected' });
  t.key('\x1be'); // Alt+E on a row with no id yet
  gateway.listener({ kind: 'status', status: 'connected' });
  gateway.listener({ kind: 'queue', items: [] });
  expect(t.composer.getText()).toBe('lost edit');
  await t.app.stop();
});

test('an edit asked before the row was named comes back when the send is refused', async () => {
  const t = mount();
  t.submit('first');
  t.submit('refused edit');
  t.key('\x1be');
  gateway.listener({ kind: 'error', message: 'RATE_LIMITED: slow down', code: 'RATE_LIMITED', turnId: t.turnOf('refused edit') });
  expect(t.composer.getText()).toBe('refused edit');
  await t.app.stop();
});

test('a turn deferred behind one lost with the connection starts from the list after the reconnect', async () => {
  const t = mount({ sessionId: '55555555-5555-4555-8555-555555555555' });
  t.submit('first');
  t.submit('second');
  gateway.listener({ kind: 'queue', items: [keptRow('f-1', 'second', t.turnOf('second'))] });
  gateway.listener({ kind: 'sent', messageId: 'msg-2', turnId: t.turnOf('second') }); // before first's answer: deferred
  gateway.listener({ kind: 'status', status: 'disconnected' });
  gateway.listener({ kind: 'status', status: 'connected' });
  gateway.listener({ kind: 'queue', items: [{ ...keptRow('f-1', 'second', t.turnOf('second')), status: 'dispatching' }] });
  expect(t.running()).toBe(true);
  await t.app.stop();
});

test('a deferred turn that finished while away is not adopted later', async () => {
  const t = mount({ sessionId: '66666666-6666-4666-8666-666666666666' });
  t.submit('first');
  t.submit('second');
  gateway.listener({ kind: 'queue', items: [keptRow('f-1', 'second', t.turnOf('second'))] });
  gateway.listener({ kind: 'sent', messageId: 'msg-2', turnId: t.turnOf('second') });
  gateway.listener({ kind: 'status', status: 'disconnected' });
  gateway.listener({ kind: 'status', status: 'connected' });
  gateway.listener({ kind: 'queue', items: [] });
  expect(t.running()).toBe(false);
  t.submit('third');
  gateway.listener({ kind: 'message', role: 'assistant', content: 'Third answer', turnId: t.turnOf('third') });
  expect(t.running()).toBe(false);
  await t.app.stop();
});

test('an interrupted row is taken back with a cancel (a hold refuses it)', async () => {
  const t = mount();
  gateway.listener({ kind: 'queue', items: [keptRow('f-3', 'half done', 't-3', 'interrupted')] });
  t.key('\x1be');
  expect(gateway.queueHold).not.toHaveBeenCalled();
  expect(gateway.queueCancel).toHaveBeenCalledWith(expect.any(String), 'f-3');
  expect(t.composer.getText()).toBe('half done');
  expect(t.screen()).not.toContain('not run (server restart)');
  await t.app.stop();
});

test('a hold whose answer was lost is sent again after the reconnect', async () => {
  const t = mount({ sessionId: '77777777-7777-4777-8777-777777777777' });
  t.submit('first');
  t.submit('second');
  gateway.listener({ kind: 'delivery', outcome: 'queued', turnId: t.turnOf('second'), followupId: 'f-1' });
  t.key('\x1be');
  gateway.listener({ kind: 'status', status: 'disconnected' });
  gateway.queueHold.mockClear();
  gateway.listener({ kind: 'status', status: 'connected' });
  expect(gateway.queueHold).toHaveBeenCalledWith(expect.any(String), 'f-1');
  gateway.listener({ kind: 'queue.result', op: 'chat.queue.edit', id: 'f-1', result: 'done' });
  expect(t.composer.getText()).toBe('second');
  await t.app.stop();
});

test('Esc while an edit waits for its hold cancels the row and brings its text back', async () => {
  const t = mount();
  t.submit('first');
  t.submit('second');
  gateway.listener({ kind: 'delivery', outcome: 'queued', turnId: t.turnOf('second'), followupId: 'f-1' });
  t.key('\x1be');
  t.key(ESC);
  expect(gateway.queueCancel).toHaveBeenCalledWith(expect.any(String), 'f-1');
  expect(t.composer.getText()).toBe('second');
  // The late hold answer changes nothing.
  gateway.listener({ kind: 'queue.result', op: 'chat.queue.edit', id: 'f-1', result: 'done' });
  expect(t.composer.getText()).toBe('second');
  await t.app.stop();
});

test('a server without a kept queue: a send lost with the connection comes back after the reconnect', async () => {
  const t = mount({ sessionId: '88888888-8888-4888-8888-888888888888' });
  t.submit('first');
  t.submit('kept in memory');
  gateway.listener({ kind: 'delivery', outcome: 'queued', turnId: t.turnOf('kept in memory') });
  t.submit('lost');
  gateway.listener({ kind: 'status', status: 'disconnected' });
  gateway.listener({ kind: 'status', status: 'connected' });
  gateway.listener({ kind: 'queue.result', op: 'chat.queue.list', result: 'missing', reason: 'Queued messages are not kept on this server.' });
  expect(t.composer.getText()).toBe('lost');
  // The one the server took stays: it runs after the turn.
  expect(t.screen()).toContain('⧗ queued 1 · kept in memory');
  await t.app.stop();
});

// ── Third review of S7c ──

test('Esc while an edit waits for the row to be named puts its text back and cancels it once named', async () => {
  const t = mount();
  t.submit('first');
  t.submit('second');
  t.key('\x1be'); // no row id yet
  t.key(ESC);
  expect(t.composer.getText()).toBe('second');
  gateway.listener({ kind: 'delivery', outcome: 'queued', turnId: t.turnOf('second'), followupId: 'f-1' });
  expect(gateway.queueHold).not.toHaveBeenCalled();
  expect(gateway.queueCancel).toHaveBeenCalledWith(expect.any(String), 'f-1');
  gateway.listener({ kind: 'chat.error', message: 'Dropped by /stop before it ran', cancelled: true, turnId: t.turnOf('second') });
  expect(t.screen()).not.toContain('did not run');
  expect(t.composer.getText()).toBe('second');
  await t.app.stop();
});

test('a queue that could not be read leaves an unsure send queued: it may still run, and is tracked when it does', async () => {
  const t = mount({ sessionId: '99999999-9999-4999-8999-999999999999' });
  t.submit('first');
  t.submit('kept');
  gateway.listener({ kind: 'delivery', outcome: 'queued', turnId: t.turnOf('kept'), followupId: 'f-1' });
  t.submit('unsure');
  gateway.listener({ kind: 'status', status: 'disconnected' });
  gateway.listener({ kind: 'status', status: 'connected' });
  gateway.listener({ kind: 'queue.result', op: 'chat.queue.list', result: 'missing', reason: 'The queue could not be read.' });
  expect(t.composer.getText()).toBe('');
  expect(t.screen()).toContain('The queue could not be read.');
  gateway.listener({ kind: 'sent', messageId: 'msg-3', turnId: t.turnOf('unsure') });
  expect(t.running()).toBe(true);
  await t.app.stop();
});

test('the root of a deferred turn is not taken as the running turn\'s', async () => {
  const t = mount();
  t.submit('first');
  gateway.listener({ kind: 'agent.start', role: 'general', model: 'm', nodeId: 'root-a', root: true });
  t.submit('second');
  gateway.listener({ kind: 'queue', items: [keptRow('f-1', 'second', t.turnOf('second'))] });
  gateway.listener({ kind: 'sent', messageId: 'msg-2', turnId: t.turnOf('second') }); // deferred
  gateway.listener({ kind: 'agent.start', role: 'general', model: 'm', nodeId: 'root-b', root: true });
  t.key(ESC);
  expect(gateway.stopAgent).toHaveBeenCalledWith('root-a');
  await t.app.stop();
});

test('/resume releases a hold in flight in the previous session and counts it', async () => {
  const t = mount();
  t.submit('first');
  t.submit('second');
  gateway.listener({ kind: 'delivery', outcome: 'queued', turnId: t.turnOf('second'), followupId: 'f-1' });
  const before = (t.app as unknown as { sessionId: string }).sessionId;
  t.key('\x1be');
  (t.app as unknown as { resumeSession(id: string): void }).resumeSession('12121212-1212-4212-8212-121212121212');
  expect(gateway.queueRelease).toHaveBeenCalledWith(before, 'f-1');
  expect(t.screen()).toContain('1 queued message(s) stay queued in the previous session');
  await t.app.stop();
});

// ── Fourth review of S7c ──

test('after a reconnect an unsure send holds local messages until the list answers', async () => {
  const t = mount({ sessionId: 'abababab-abab-4bab-8bab-abababababab' });
  t.submit('first');
  t.submit('unsure');
  gateway.listener({ kind: 'status', status: 'disconnected' });
  // Not connected: the send does not go out, and it waits here.
  gateway.sendChat.mockReturnValueOnce(false);
  t.submit('typed offline');
  gateway.listener({ kind: 'status', status: 'connected' });
  expect(t.chats().filter(content => content === 'typed offline')).toHaveLength(1);
  // The server has it: what waits here goes after it, once it ran.
  gateway.listener({ kind: 'queue', items: [keptRow('f-1', 'unsure', t.turnOf('unsure'))] });
  expect(t.chats().filter(content => content === 'typed offline')).toHaveLength(1);
  // Claimed: its turn starts, and what waits here still waits.
  gateway.listener({ kind: 'queue', items: [{ ...keptRow('f-1', 'unsure', t.turnOf('unsure')), status: 'dispatching' }] });
  expect(t.running()).toBe(true);
  expect(t.chats().filter(content => content === 'typed offline')).toHaveLength(1);
  gateway.listener({ kind: 'sent', messageId: 'msg-2', turnId: t.turnOf('unsure') });
  gateway.listener({ kind: 'queue', items: [] });
  expect(t.chats().filter(content => content === 'typed offline')).toHaveLength(1);
  gateway.listener({ kind: 'message', role: 'assistant', content: 'Unsure answer', turnId: t.turnOf('unsure') });
  expect(t.chats().filter(content => content === 'typed offline')).toHaveLength(2);
  await t.app.stop();
});

test('with no delivery seen yet, the no-store answer to the list settles an unsure send', async () => {
  const t = mount({ sessionId: 'cdcdcdcd-cdcd-4dcd-8dcd-cdcdcdcdcdcd' });
  t.submit('first');
  t.submit('lost');
  gateway.listener({ kind: 'status', status: 'disconnected' });
  gateway.listener({ kind: 'status', status: 'connected' });
  gateway.listener({ kind: 'queue.result', op: 'chat.queue.list', result: 'missing', reason: 'Queued messages are not kept on this server.' });
  expect(t.composer.getText()).toBe('lost');
  expect(t.screen()).not.toContain('⧗ queued');
  await t.app.stop();
});

test('an unconfirmed row taken back comes back at once', async () => {
  const t = mount({ sessionId: 'efefefef-efef-4fef-8fef-efefefefefef' });
  t.submit('first');
  t.submit('unsure');
  gateway.listener({ kind: 'status', status: 'disconnected' });
  gateway.listener({ kind: 'status', status: 'connected' });
  gateway.listener({ kind: 'queue.result', op: 'chat.queue.list', result: 'missing', reason: 'The queue could not be read.' });
  t.key('\x1be');
  expect(t.composer.getText()).toBe('unsure');
  expect(t.screen()).toContain('could not confirm it');
  await t.app.stop();
});

test('Esc while a queued turn is deferred stops that turn too', async () => {
  const t = mount();
  t.submit('first');
  gateway.listener({ kind: 'agent.start', role: 'general', model: 'm', nodeId: 'root-a', root: true });
  t.submit('second');
  gateway.listener({ kind: 'queue', items: [keptRow('f-1', 'second', t.turnOf('second'))] });
  gateway.listener({ kind: 'sent', messageId: 'msg-2', turnId: t.turnOf('second') }); // deferred
  gateway.listener({ kind: 'agent.start', role: 'general', model: 'm', nodeId: 'root-b', root: true });
  t.key(ESC);
  expect(gateway.stopAgent).toHaveBeenCalledWith('root-a');
  expect(gateway.stopAgent).toHaveBeenCalledWith('root-b');
  gateway.listener({ kind: 'agent.stopped', agentId: 'root-a', root: true });
  // The deferred turn is the turn now, already stopping.
  expect(t.running()).toBe(true);
  t.key(ESC);
  expect(t.screen()).toContain('Already stopping');
  await t.app.stop();
});

test('a deferred turn dropped before it was taken leaves no root for the next one', async () => {
  const t = mount();
  t.submit('first');
  gateway.listener({ kind: 'agent.start', role: 'general', model: 'm', nodeId: 'root-a', root: true });
  t.submit('second');
  t.submit('third');
  gateway.listener({ kind: 'queue', items: [keptRow('f-1', 'second', t.turnOf('second')), keptRow('f-2', 'third', t.turnOf('third'))] });
  gateway.listener({ kind: 'sent', messageId: 'msg-2', turnId: t.turnOf('second') }); // deferred
  gateway.listener({ kind: 'agent.start', role: 'general', model: 'm', nodeId: 'root-b', root: true });
  gateway.listener({ kind: 'chat.error', message: 'Cancelled before it ran', cancelled: true, turnId: t.turnOf('second') });
  gateway.listener({ kind: 'sent', messageId: 'msg-3', turnId: t.turnOf('third') }); // deferred now
  gateway.listener({ kind: 'message', role: 'assistant', content: 'First answer', turnId: t.turnOf('first') });
  gateway.stopAgent.mockClear();
  t.key(ESC);
  expect(gateway.stopAgent).not.toHaveBeenCalledWith('root-b');
  await t.app.stop();
});

test('the no-store reason the TUI looks for is the one the server sends', () => {
  const service = readFileSync(join(__dirname, '../../rust/crates/octipus-agent/src/service/mod.rs'), 'utf8');
  expect(service).toContain('"Queued messages are not kept on this server."');
});

// ── Fifth review of S7c ──

test('an unconfirmed row taken back is cancelled if the server lists it after all', async () => {
  const t = mount({ sessionId: '13131313-1313-4313-8313-131313131313' });
  t.submit('first');
  t.submit('unsure');
  gateway.listener({ kind: 'status', status: 'disconnected' });
  gateway.listener({ kind: 'status', status: 'connected' });
  gateway.listener({ kind: 'queue.result', op: 'chat.queue.list', result: 'missing', reason: 'The queue could not be read.' });
  t.key('\x1be');
  expect(t.composer.getText()).toBe('unsure');
  gateway.listener({ kind: 'queue', items: [keptRow('f-9', 'unsure', t.turnOf('unsure'))] });
  expect(gateway.queueCancel).toHaveBeenCalledWith(expect.any(String), 'f-9');
  expect(t.screen()).not.toContain('⧗ queued');
  await t.app.stop();
});

test('a list answered by an error frame counts as a list that could not be read', async () => {
  const t = mount({ sessionId: '14141414-1414-4414-8414-141414141414' });
  t.submit('first');
  t.submit('unsure');
  gateway.listener({ kind: 'status', status: 'disconnected' });
  gateway.sendChat.mockReturnValueOnce(false);
  t.submit('typed offline');
  gateway.listener({ kind: 'status', status: 'connected' });
  expect(t.chats().filter(content => content === 'typed offline')).toHaveLength(1);
  gateway.listener({ kind: 'error', message: 'SESSION_NOT_FOUND: Session not found', code: 'SESSION_NOT_FOUND' });
  // Unconfirmed now: it holds nothing back.
  expect(t.chats().filter(content => content === 'typed offline')).toHaveLength(2);
  await t.app.stop();
});

test('a refused message takes back what was queued on the server behind it', async () => {
  const t = mount();
  t.submit('first');
  t.submit('second');
  gateway.listener({ kind: 'delivery', outcome: 'queued', turnId: t.turnOf('second'), followupId: 'f-1' });
  gateway.listener({ kind: 'error', message: 'RATE_LIMITED: Rate limited. Retry after 3s', code: 'RATE_LIMITED', turnId: t.turnOf('first') });
  expect(gateway.queueCancel).toHaveBeenCalledWith(expect.any(String), 'f-1');
  expect(t.composer.getText()).toBe('first\nsecond');
  expect(t.screen()).not.toContain('⧗ queued');
  // Its cancellation says nothing.
  gateway.listener({ kind: 'chat.error', message: 'Cancelled before it ran', cancelled: true, turnId: t.turnOf('second') });
  expect(t.screen()).not.toContain('did not run');
  await t.app.stop();
});

test('a refusal takes back only what was queued after it, in the order it was sent', async () => {
  const t = mount();
  t.submit('first');
  t.submit('second');
  gateway.listener({ kind: 'delivery', outcome: 'queued', turnId: t.turnOf('second'), followupId: 'f-1' });
  t.submit('third');
  t.submit('fourth');
  gateway.listener({ kind: 'delivery', outcome: 'queued', turnId: t.turnOf('fourth'), followupId: 'f-3' });
  gateway.listener({ kind: 'error', message: 'RATE_LIMITED: slow down', code: 'RATE_LIMITED', turnId: t.turnOf('third') });
  // `second` was taken before it: it stays queued.
  expect(gateway.queueCancel).not.toHaveBeenCalledWith(expect.any(String), 'f-1');
  expect(gateway.queueCancel).toHaveBeenCalledWith(expect.any(String), 'f-3');
  expect(t.composer.getText()).toBe('third\nfourth');
  expect(t.screen()).toContain('⧗ queued 1 · second');
  await t.app.stop();
});

test('refusals answered in reverse order come back in the order they were sent', async () => {
  const t = mount();
  t.submit('first');
  t.submit('second');
  t.submit('third');
  gateway.listener({ kind: 'error', message: 'RATE_LIMITED: slow down', code: 'RATE_LIMITED', turnId: t.turnOf('third') });
  gateway.listener({ kind: 'error', message: 'RATE_LIMITED: slow down', code: 'RATE_LIMITED', turnId: t.turnOf('second') });
  expect(t.composer.getText()).toBe('second\nthird');
  await t.app.stop();
});

test('an edit pending when an earlier message is refused comes back below it', async () => {
  const t = mount();
  t.submit('first');
  t.submit('second');
  t.key('\x1be'); // edit before the row is named
  gateway.listener({ kind: 'error', message: 'RATE_LIMITED: slow down', code: 'RATE_LIMITED', turnId: t.turnOf('first') });
  expect(t.composer.getText()).toBe('first\nsecond');
  gateway.listener({ kind: 'delivery', outcome: 'queued', turnId: t.turnOf('second'), followupId: 'f-1' });
  expect(gateway.queueHold).not.toHaveBeenCalled();
  expect(gateway.queueCancel).toHaveBeenCalledWith(expect.any(String), 'f-1');
  expect(t.composer.getText()).toBe('first\nsecond');
  await t.app.stop();
});

test('a steer between a refused message and a queued one comes back between them', async () => {
  const t = mount();
  t.submit('first');
  (t.app as unknown as { steer(text: string): void }).steer('nudge');
  const nudge = gateway.sendChat.mock.calls.at(-1)?.[5] as string;
  t.submit('later');
  gateway.listener({ kind: 'error', message: 'RATE_LIMITED: slow down', code: 'RATE_LIMITED', turnId: t.turnOf('first') });
  expect(t.composer.getText()).toBe('first\nlater');
  gateway.listener({ kind: 'error', message: 'RATE_LIMITED: slow down', code: 'RATE_LIMITED', turnId: nudge });
  expect(t.composer.getText()).toBe('first\nnudge\nlater');
  await t.app.stop();
});
