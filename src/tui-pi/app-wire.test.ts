/**
 * The chat's turn logic against real gateway traffic: frames in the shapes
 * the server emits (`./testing/wire`), through the real `GatewayClient` and
 * `GatewayAdapter` decode path — no mocked adapter, no hand-made `nodeId`s.
 */
import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import type { Container, TUI } from '@/tui-kit';
import { OctipusTuiApp } from './app';
import { Composer } from './components/composer';
import { installOctipusKeybindings } from './keybindings';
import { errorFrame, FakeSocket, wire } from './testing/wire';

vi.mock('@/client/cli-session', () => ({
  readCliSession: () => ({ token: 'test-token', userId: 'user-1', username: 'tester', isAdmin: false }),
  clearCliSession: () => {},
}));

const strip = (lines: readonly string[]) => lines.join('\n').replace(/\x1b\[[0-9;]*m/g, '').replace(/\x1b\]8;[^\x07\x1b]*(?:\x07|\x1b\\)/g, '');
const ESC = '\x1b';

async function mount() {
  let root!: Container;
  let input: (data: string) => unknown = () => undefined;
  const tui = {
    addChild: (child: Container) => { root = child; }, setFocus: vi.fn(), requestRender: vi.fn(), hasOverlay: () => false,
    addInputListener: (fn: (data: string) => unknown) => { input = fn; }, terminal: { rows: 40, columns: 100 },
  } as unknown as TUI;
  const app = new OctipusTuiApp(tui, { gatewayUrl: 'ws://gateway.test/gateway', followUp: 'queue' });
  await app.adapter.connect();
  const socket = FakeSocket.latest();
  socket.open();
  const composer = root.children.find((c) => c instanceof Composer) as Composer;
  const sent = (type: string) => FakeSocket.all.flatMap(s => s.sent).filter(frame => frame.type === type);
  const chats = () => sent('chat.send');
  const started = new Set<string>();
  return {
    app, composer, socket,
    submit: (text: string) => composer.onSubmit?.(text),
    screen: () => strip(root.render(100)),
    key: (data: string) => input(data),
    sent,
    chats: () => chats().map(frame => frame.content),
    chatFrames: () => chats(),
    /** The session the chat sends under (the adapter drops events of any other). */
    sid: () => String(FakeSocket.all.flatMap(s => s.sent).find(frame => typeof frame.sessionId === 'string')?.sessionId),
    lastTurnId: () => chats().at(-1)?.turnId as string | undefined,
    /** The turn id the send of `text` carried. */
    turnOf: (text: string) => chats().find(frame => frame.content === text)?.turnId as string,
    /** The mode the send of `text` asked for (`queue`: it waits in the server's queue). */
    modeOf: (text: string) => chats().find(frame => frame.content === text)?.mode,
    /** The server starts the oldest message it kept (S7c): `chat.sent` with its turn id. */
    runNext: () => {
      const next = chats().find(frame => frame.mode === 'queue' && !started.has(String(frame.turnId)));
      if (!next) throw new Error('nothing queued');
      started.add(String(next.turnId));
      FakeSocket.latest().event(wire.chatSent(String(next.sessionId), `msg-${started.size}`, String(next.turnId)));
    },
  };
}

beforeEach(() => {
  FakeSocket.all = [];
  vi.stubGlobal('WebSocket', FakeSocket);
  installOctipusKeybindings({});
});
afterEach(() => { vi.unstubAllGlobals(); vi.useRealTimers(); });

test('a worker finishing does not end the turn while the root still runs, nor wipe the root\'s live reply', async () => {
  const t = await mount();
  t.submit('fan out');
  const sid = t.sid();
  t.socket.event(wire.rootSpawned(sid, 'root-1'));
  t.socket.event(wire.delta(sid, 'root-1', 'Working on it, the root streams'));
  t.socket.event(wire.workerSpawned(sid, 'worker-1', 'root-1'));
  t.submit('later');
  t.socket.event(wire.workerCompleted(sid, 'worker-1'));
  // Still the turn: the message waits in the server's queue behind it.
  expect(t.chats()).toEqual(['fan out', 'later']);
  expect(t.modeOf('later')).toBe('queue');
  expect(t.screen()).toContain('⧗ queued 1 · later');
  expect(t.screen()).toContain('Working on it, the root streams');
  t.socket.event(wire.rootCompleted(sid, 'root-1'));
  t.socket.event(wire.chatResponse(sid, 'All done.', t.turnOf('fan out')));
  t.runNext();
  expect(t.screen()).not.toContain('⧗ queued');
  await t.app.stop();
});

test('a worker spawning never takes the root\'s place as what Esc stops', async () => {
  const t = await mount();
  t.submit('fan out');
  const sid = t.sid();
  t.socket.event(wire.rootSpawned(sid, 'root-1'));
  t.socket.event(wire.workerSpawned(sid, 'worker-1', 'root-1'));
  t.key(ESC);
  expect(t.sent('agent.stop')).toEqual([{ type: 'agent.stop', agentId: 'root-1' }]);
  await t.app.stop();
});

test('Esc before the root is known stops this session only (never the user-wide /abort), and stops the root once it starts', async () => {
  const t = await mount();
  t.submit('quick');
  const sid = t.sid();
  t.key(ESC);
  expect(t.sent('command').filter(frame => frame.name === 'abort')).toEqual([]);
  expect(t.sent('session.stop')).toEqual([{ type: 'session.stop', sessionId: sid }]);
  // The message had not reached the session's queue yet: nothing stopped.
  t.socket.event(wire.sessionStopped(sid, 0, 0));
  expect(t.screen()).toContain('stopped as soon as it starts');
  t.socket.event(wire.rootSpawned(sid, 'root-9'));
  expect(t.sent('agent.stop')).toEqual([{ type: 'agent.stop', agentId: 'root-9' }]);
  t.socket.event(wire.agentStopped(undefined, 'root-9', true));
  t.key(ESC);
  // The turn is over: Esc no longer stops anything.
  expect(t.sent('agent.stop')).toHaveLength(1);
  expect(t.sent('session.stop')).toHaveLength(1);
  await t.app.stop();
});

test('a session stop that stopped something ends the turn', async () => {
  const t = await mount();
  t.submit('quick');
  t.submit('next one');
  const sid = t.sid();
  t.key(ESC);
  t.socket.event(wire.sessionStopped(sid, 2, 0));
  // The queued message came back to the composer (the stop dropped it on the server).
  expect(t.chats()).toEqual(['quick', 'next one']);
  expect(t.composer.getText()).toBe('next one');
  expect(t.screen()).not.toContain('⧗ queued');
  // The turn is over: the next message starts a turn instead of queueing.
  t.submit('again');
  expect(t.chats()).toEqual(['quick', 'next one', 'again']);
  expect(t.modeOf('again')).toBeUndefined();
  await t.app.stop();
});

test('errors that are not this turn failing do not end it: permission, approval, rate limit, dropped events', async () => {
  const t = await mount();
  t.submit('long job');
  const sid = t.sid();
  t.socket.event(wire.rootSpawned(sid, 'root-1'));
  t.socket.event(wire.delta(sid, 'root-1', 'Still streaming here'));
  t.submit('queued behind it');
  t.socket.receive(errorFrame('PERMISSION_ERROR', 'That permission request is no longer pending (already answered, or expired).'));
  t.socket.receive(errorFrame('APPROVAL_EXPIRED', 'The approval expired'));
  t.socket.receive(errorFrame('RATE_LIMITED', 'Rate limited. Retry after 3s'));
  t.socket.receive({ type: 'events_dropped', count: 4, reason: 'slow consumer' });
  expect(t.modeOf('queued behind it')).toBe('queue');
  expect(t.screen()).toContain('⧗ queued 1 · queued behind it');
  expect(t.screen()).toContain('Still streaming here');
  expect(t.screen()).toContain('Rate limited');
  // The turn's own failure does end it; the server then starts the queued one.
  t.socket.receive(errorFrame('CHAT_ERROR', 'model failed', { sessionId: sid, turnId: t.turnOf('long job') }));
  t.runNext();
  expect(t.screen()).not.toContain('⧗ queued');
  t.submit('behind the new turn');
  expect(t.modeOf('behind the new turn')).toBe('queue');
  await t.app.stop();
});

test('a refused chat.send (rate limited before the handler) ends that turn: the server echoes its turnId', async () => {
  const t = await mount();
  t.submit('too fast');
  t.submit('next');
  t.socket.receive(errorFrame('RATE_LIMITED', 'Rate limited. Retry after 3s', { sessionId: t.sid(), turnId: t.turnOf('too fast') }));
  // The next message does not overtake the refused one: the one queued on the server is taken back, and both wait for the user.
  expect(t.chats()).toEqual(['too fast', 'next']);
  expect(t.screen()).not.toContain('⧗ queued');
  // Named by the server after that: cancelled.
  const next = t.chatFrames().at(-1);
  t.socket.receive({ type: 'chat.delivery', sessionId: t.sid(), turnId: next?.turnId, mode: 'queue', outcome: 'queued', ahead: 0, followupId: 'f-1' });
  expect(t.sent('chat.queue.cancel')).toEqual([expect.objectContaining({ id: 'f-1' })]);
  expect(t.composer.getText()).toBe('too fast\nnext');
  t.submit('too fast');
  expect(t.chats()).toEqual(['too fast', 'next', 'too fast']);
  await t.app.stop();
});

test('the late failure of a stopped turn neither ends the next turn nor wipes its live reply', async () => {
  const t = await mount();
  t.submit('first');
  const sid = t.sid();
  const first = t.lastTurnId();
  t.socket.event(wire.rootSpawned(sid, 'root-1'));
  t.key(ESC);
  t.socket.event(wire.agentStopped(sid, 'root-1', true));
  t.submit('second');
  expect(t.chats()).toEqual(['first', 'second']);
  t.socket.event(wire.rootSpawned(sid, 'root-2'));
  t.socket.event(wire.delta(sid, 'root-2', 'Second reply streaming'));
  t.submit('third');
  expect(t.modeOf('third')).toBe('queue');
  // What the server sends for the stopped send, late.
  t.socket.receive(errorFrame('CHAT_CANCELLED', 'Task was stopped', { sessionId: sid, turnId: first }));
  t.socket.event(wire.chatError(sid, 'Task was stopped', { cancelled: true, turnId: first }));
  t.socket.event(wire.chatResponse(sid, 'Stopped.', first));
  expect(t.screen()).toContain('Second reply streaming');
  expect(t.screen()).toContain('⧗ queued 1 · third');
  t.socket.event(wire.chatResponse(sid, 'Second answer.', t.turnOf('second')));
  t.runNext();
  expect(t.screen()).not.toContain('⧗ queued');
  await t.app.stop();
});

test('another tab stopping its own turn, or a background reply, does not end this one', async () => {
  const t = await mount();
  t.submit('mine');
  const sid = t.sid();
  t.submit('after mine');
  // Another session's root, stopped from another tab: the adapter drops it by session.
  t.socket.event(wire.agentStopped('99999999-0000-4000-8000-000000000000', 'root-x', true));
  // A server without the session on the envelope: no id match, no end.
  t.socket.event(wire.rootSpawned(sid, 'root-1'));
  t.socket.event(wire.agentStopped(undefined, 'root-x', true));
  // A scheduled wake-up answering in this session, with no turn id.
  t.socket.event(wire.backgroundResponse(sid, 'Your reminder.'));
  expect(t.screen()).toContain('⧗ queued 1 · after mine');
  expect(t.screen()).toContain('Your reminder.');
  t.socket.event(wire.chatResponse(sid, 'Mine answered.', t.turnOf('mine')));
  t.runNext();
  expect(t.screen()).not.toContain('⧗ queued');
  await t.app.stop();
});

test('a turn another tab started ends on its chat.error, which is shown here', async () => {
  const t = await mount();
  t.socket.event(wire.rootSpawned(t.sid(), 'root-7'));
  t.submit('wait for it');
  t.socket.event(wire.chatError(t.sid(), 'provider down'));
  expect(t.screen()).toContain('The turn failed: provider down');
  expect(t.chats()).toEqual(['wait for it']);
  await t.app.stop();
});

/** Where each needle first appears in the transcript, in order; -1 when missing. */
const order = (screen: string, ...needles: string[]) => needles.map(needle => screen.indexOf(needle));

test('the next queued message goes below the reply it waited for, in the transcript and the export', async () => {
  const t = await mount();
  t.submit('first question');
  const sid = t.sid();
  t.socket.event(wire.rootSpawned(sid, 'root-1'));
  t.socket.event(wire.delta(sid, 'root-1', 'Streaming the first'));
  t.submit('second question');
  // The real order: the root's worker_completed, then the reply, then the stats.
  t.socket.event(wire.rootCompleted(sid, 'root-1'));
  t.socket.event(wire.chatResponse(sid, 'First answer.', t.turnOf('first question')));
  t.socket.event(wire.sessionStats(sid));
  t.runNext();
  expect(t.screen()).not.toContain('⧗ queued');
  const [question, answer, next] = order(t.screen(), 'first question', 'First answer.', 'second question');
  expect(question).toBeGreaterThan(-1);
  expect(answer).toBeGreaterThan(question);
  expect(next).toBeGreaterThan(answer);
  // The same order in what /export writes.
  const { transcriptMarkdown } = await import('./transcript-export');
  const entries = (t.app as unknown as { messages: { entries(): Parameters<typeof transcriptMarkdown>[0] } }).messages.entries();
  const markdown = transcriptMarkdown(entries, sid, new Date());
  const [q, a, n] = order(markdown, 'first question', 'First answer.', 'second question');
  expect(a).toBeGreaterThan(q);
  expect(n).toBeGreaterThan(a);
  await t.app.stop();
});

test('a failed turn shows its error before the next queued message', async () => {
  const t = await mount();
  t.submit('will fail');
  const sid = t.sid();
  t.submit('after the failure');
  t.socket.receive(errorFrame('CHAT_ERROR', 'model failed', { sessionId: sid, turnId: t.turnOf('will fail') }));
  t.runNext();
  const [failure, next] = order(t.screen(), 'model failed', 'after the failure');
  expect(failure).toBeGreaterThan(-1);
  expect(next).toBeGreaterThan(failure);
  await t.app.stop();
});

test('a message sent while disconnected waits in the visible queue, says why, and goes out on reconnect', async () => {
  vi.useFakeTimers();
  const t = await mount();
  t.socket.drop();
  t.submit('typed while offline');
  expect(t.chats()).toEqual([]);
  expect(t.screen()).toContain('⧗ queued 1 · typed while offline');
  expect(t.screen()).toContain('not connected: sent when the connection is back');
  // Not stuck in a turn that never started: Esc does not claim to stop anything.
  t.key(ESC);
  expect(t.screen()).not.toContain('Stopping the turn');
  expect(t.sent('session.stop')).toEqual([]);
  // The client reconnects with backoff; the held message goes out then.
  vi.advanceTimersByTime(1000);
  await Promise.resolve();
  FakeSocket.latest().open();
  expect(t.chats()).toEqual(['typed while offline']);
  expect(t.screen()).not.toContain('⧗ queued');
  await t.app.stop();
});

test('a turn cut by a disconnect does not stick, and a command typed offline says it was not sent', async () => {
  const t = await mount();
  t.submit('before the drop');
  t.socket.event(wire.rootSpawned(t.sid(), 'root-1'));
  t.socket.drop();
  t.key(ESC);
  expect(t.screen()).not.toContain('Stopping the turn');
  expect(t.sent('agent.stop')).toEqual([]);
  t.submit('/status');
  expect(t.screen()).toContain('Not connected: /status was not sent');
  await t.app.stop();
});

test('the reasoning that led to a tool call stays above the call, not under it', async () => {
  const t = await mount();
  t.submit('fix it');
  const sid = t.sid();
  t.socket.event(wire.rootSpawned(sid, 'root-1'));
  t.socket.event(wire.delta(sid, 'root-1', 'I will read the file first.', 1));
  t.socket.event(wire.cliToolUse(sid, 'root-1', 'call-1', 'read_file', { path: 'a.ts' }));
  t.socket.event(wire.delta(sid, 'root-1', 'Now the answer', 2));
  const [reasoning, tools, answer] = order(t.screen(), 'I will read the file first.', '1 tool call', 'Now the answer');
  expect(reasoning).toBeGreaterThan(-1);
  expect(tools).toBeGreaterThan(reasoning);
  expect(answer).toBeGreaterThan(tools);
  await t.app.stop();
});
