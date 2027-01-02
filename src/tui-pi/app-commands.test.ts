import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import type { Container, TUI } from '@/tui-kit';
import { OctipusTuiApp } from './app';
import { ActivityLine } from './components/activity-line';
import { Composer } from './components/composer';
import { MessagesPane } from './components/messages-pane';
import type { Attention } from './attention';
import type { AgentSessionEvent } from './gateway-adapter';
import { installOctipusKeybindings } from './keybindings';

const image = vi.hoisted(() => ({ read: vi.fn() }));
vi.mock('./attachments', () => ({ readClipboardImage: image.read, readAttachment: image.read }));

const gateway = vi.hoisted(() => ({
  listener: (_event: AgentSessionEvent) => {},
  sendCommand: vi.fn((..._args: unknown[]) => true),
  sendChat: vi.fn((..._args: unknown[]) => true),
  uploadAttachments: vi.fn(),
  getJson: vi.fn(async (_path: string): Promise<unknown> => ({ enabled: [] })),
  getSessionId: () => undefined as string | null | undefined,
}));
vi.mock('./gateway-adapter', () => ({ GatewayAdapter: class {
  queueList() { return true; }
  queueCancel() { return true; }
  queueHold() { return true; }
  queueRelease() { return true; }
  queuePromote() { return true; }
  constructor(options: { getSessionId: () => string }) { gateway.getSessionId = options.getSessionId; }
  on(listener: (event: AgentSessionEvent) => void) { gateway.listener = listener; }
  sendCommand = gateway.sendCommand;
  sendChat = gateway.sendChat;
  uploadAttachments = gateway.uploadAttachments;
  getJson = gateway.getJson;
  getWorkspace() { return null; }
  isConnected() { return true; }
  disconnect() {}
} }));
vi.mock('@/client/cli-session', () => ({ readCliSession: () => null, clearCliSession: () => {} }));

const strip = (lines: string[]) => lines.join('\n').replace(/\x1b\[[0-9;]*m/g, '');
type Input = (data: string) => unknown;

function mount(options: ConstructorParameters<typeof OctipusTuiApp>[1] = {}) {
  let root!: Container;
  let input: Input = () => undefined;
  const tui = {
    addChild: (child: Container) => { root = child; }, setFocus: vi.fn(), requestRender: vi.fn(),
    addInputListener: (fn: Input) => { input = fn; },
  } as unknown as TUI;
  const app = new OctipusTuiApp(tui, options);
  const find = <T>(ctor: new (...a: never[]) => T): T => root.children.find((c) => c instanceof ctor) as T;
  const pane = find(MessagesPane);
  return {
    app,
    submit: (text: string) => find(Composer).onSubmit?.(text),
    text: () => strip(pane.render(120)),
    activity: () => strip(find(ActivityLine).render(120)),
    key: (data: string) => input(data),
  };
}

beforeEach(() => { gateway.sendCommand.mockClear(); gateway.sendChat.mockClear(); gateway.uploadAttachments.mockReset(); installOctipusKeybindings({}); });
afterEach(() => { vi.useRealTimers(); });

test('unknown slash commands go to the gateway with their argument', async () => {
  const t = mount();
  t.submit('/persona be terse');
  expect(gateway.sendCommand).toHaveBeenCalledWith('persona', { value: 'be terse' });
  await t.app.stop();
});

test('skill selection is forwarded without losing its name or scope', async () => {
  const t = mount();
  t.submit('/skills Technical Writing session');
  expect(gateway.sendCommand).toHaveBeenCalledWith('skills', { value: 'Technical Writing session' });
  await t.app.stop();
});

test('/help appends the TUI-local commands the gateway cannot know about', async () => {
  const t = mount();
  gateway.listener({ kind: 'command.result', name: 'h', result: 'Available commands:\n  /help — List' });
  expect(t.text()).toContain('TUI commands:');
  expect(t.text()).toContain('/resume [n|id]');
  await t.app.stop();
});

test('/sessions then /resume <n> re-points the session and replays its transcript', async () => {
  const t = mount();
  const id = '11111111-2222-4333-8444-555555555555';
  gateway.listener({ kind: 'command.result', name: 'sessions', result: ' 1  aaaaaaaa …\n 2  11111111 …',
    data: [{ id: 'aaaaaaaa-0000-4000-8000-000000000000', title: 'first', updatedAt: '', messages: 1 }, { id, title: 'second', updatedAt: '', messages: 2 }] });
  expect(t.text()).toContain('/resume <n> reopens one');
  t.submit('/resume 2');
  expect(gateway.getSessionId()).toBe(id);
  expect(gateway.sendCommand).toHaveBeenLastCalledWith('history');
  gateway.listener({ kind: 'command.result', name: 'history', result: '…',
    data: [{ role: 'user', content: 'hello there', at: '2026-01-01T00:00:00Z' }, { role: 'assistant', content: 'hi back', at: '2026-01-01T00:00:01Z' }] });
  expect(gateway.sendCommand).toHaveBeenLastCalledWith('work-plan-status'); // its plan and mode
  const text = t.text();
  expect(text).toContain('hello there');
  expect(text).toContain('hi back');
  expect(text).toContain('Session 11111111 · 2 messages replayed.');
  await t.app.stop();
});

test('a refused /resume rolls the session back so the next message does not go astray', async () => {
  const t = mount();
  const before = gateway.getSessionId();
  t.submit('/resume 11111111-2222-4333-8444-555555555555');
  expect(gateway.getSessionId()).toBe('11111111-2222-4333-8444-555555555555');
  gateway.listener({ kind: 'command.result', name: 'history', result: null, error: 'Session not found' });
  expect(gateway.sendCommand).toHaveBeenLastCalledWith('work-plan-status'); // of the session it stays in
  expect(gateway.getSessionId()).toBe(before);
  expect(t.text()).toContain('Could not open session 11111111: Session not found');
  t.submit('hello again');
  expect(gateway.sendChat).toHaveBeenCalledWith(before, 'hello again', undefined, undefined, undefined, expect.any(String));
  await t.app.stop();
});

test('/resume with nothing to match explains itself instead of switching', async () => {
  const t = mount();
  const before = gateway.getSessionId();
  t.submit('/resume 7');
  expect(gateway.getSessionId()).toBe(before);
  expect(t.text()).toContain('run /sessions first');
  expect(gateway.sendCommand).not.toHaveBeenCalledWith('history');
  await t.app.stop();
});

test('--session replays the transcript once the gateway connects', async () => {
  const id = '99999999-2222-4333-8444-555555555555';
  const t = mount({ sessionId: id });
  expect(gateway.getSessionId()).toBe(id);
  gateway.listener({ kind: 'status', status: 'connected' });
  expect(gateway.sendCommand).toHaveBeenCalledWith('history');
  gateway.listener({ kind: 'status', status: 'connected' });
  expect(gateway.sendCommand.mock.calls.filter(([n]) => n === 'history')).toHaveLength(1);
  await t.app.stop();
});

test('Ctrl+Q quits and F5 prints the hotkeys', async () => {
  const exit = vi.fn();
  const t = mount({ exit });
  t.key('\x1b[15~'); // F5
  expect(t.text()).toContain('Command palette');
  t.key('\x11'); // Ctrl+Q
  await vi.waitFor(() => expect(exit).toHaveBeenCalledWith(0));
});

test('the thinking line shows model and elapsed seconds', async () => {
  vi.useFakeTimers();
  const t = mount();
  gateway.listener({ kind: 'agent.start', role: 'general', model: 'ornith:35b', root: true });
  vi.advanceTimersByTime(5000);
  gateway.listener({ kind: 'agent.iteration', agentId: 'root', iteration: 2 });
  expect(t.activity()).toMatch(/thinking · general · iter 2 · 5s · ornith:35b/);
  gateway.listener({ kind: 'agent.end', stats: { tokens: 1, cost: 0 }, root: true });
  expect(t.activity()).toBe('');
  await t.app.stop();
});

test('progress appears once without ending the turn or clearing a live answer', async () => {
  const t = mount();
  gateway.listener({ kind: 'agent.start', role: 'general', model: 'cli/claude', root: true });
  gateway.listener({ kind: 'delta', delta: 'Answer in progress', iteration: 1 });
  const update = { kind: 'message', role: 'assistant', content: 'Found the cause.', messageId: 'p1', progress: true } as const;
  gateway.listener(update);
  gateway.listener(update);
  expect(t.text().match(/Found the cause\./g)).toHaveLength(1);
  expect(t.text()).toContain('Answer in progress');
  expect(t.activity()).toContain('thinking');
  gateway.listener({ kind: 'message', role: 'assistant', content: 'Fixed and tested.' });
  expect(t.text()).not.toContain('Answer in progress');
  expect(t.text()).toContain('Found the cause.');
  await t.app.stop();
});

test('streamed deltas draw live, an iteration change keeps the earlier text, the reply supersedes the live block', async () => {
  const t = mount();
  gateway.listener({ kind: 'delta', delta: 'Let me ', iteration: 1 });
  gateway.listener({ kind: 'delta', delta: 'check.', iteration: 1 });
  expect(t.text()).toContain('Let me check.');
  gateway.listener({ kind: 'delta', delta: 'The answer', iteration: 2 });
  // The text before the tool call is reasoning: a folded, dim thinking item, not a reply.
  expect(t.text()).toContain('· ▸ Thinking · 1 line — Let me check.');
  expect(t.text().match(/^Octipus$/gm)).toHaveLength(1);
  expect(t.text()).toContain('The answer');
  gateway.listener({ kind: 'message', role: 'assistant', content: 'The answer is 42.' });
  const text = t.text();
  expect(text).toContain('The answer is 42.');
  expect(text.match(/The answer/g)).toHaveLength(1);
  gateway.listener({ kind: 'delta', delta: 'x', iteration: 3 });
  gateway.listener({ kind: 'agent.end', stats: { tokens: 1, cost: 0 }, root: true });
  expect(t.text()).not.toMatch(/\n\s+x$/);
  await t.app.stop();
});

test('partial text from a failed turn is dropped, not promoted into history by the next turn', async () => {
  const t = mount();
  gateway.listener({ kind: 'delta', delta: 'half an ans', iteration: 1 });
  gateway.listener({ kind: 'chat.error', message: 'provider died', cancelled: false });
  expect(t.text()).not.toContain('half an ans');
  gateway.listener({ kind: 'agent.start', role: 'general', model: 'm', root: true });
  gateway.listener({ kind: 'delta', delta: 'fresh', iteration: 1 });
  expect(t.text()).not.toContain('half an ans');
  expect(t.text()).toContain('fresh');
  await t.app.stop();
});


test('clipboard image is acknowledged with a placeholder, uploaded, and the turn refers to the stored file', async () => {
  image.read.mockResolvedValue({ name: 'clipboard.png', mimeType: 'image/png', data: 'aW1hZ2U=' });
  // The TUI's session did not exist yet: the upload created one, and the TUI continues in it.
  gateway.uploadAttachments.mockResolvedValue({ sessionId: 'created-session', uploaded: [{ path: '.octipus/attachments/a/clipboard.png', name: 'clipboard.png' }] });
  const t = mount();
  t.submit('/attach');
  await vi.waitFor(() => expect(t.text()).toContain('[image1] received: clipboard.png'));
  t.submit('What is in [image1]?');
  await vi.waitFor(() => expect(gateway.uploadAttachments).toHaveBeenCalled());
  await vi.waitFor(() => expect(gateway.sendCommand).toHaveBeenLastCalledWith('work-plan-status')); // of the session the upload made
  expect(gateway.uploadAttachments).toHaveBeenCalledWith(expect.any(String), [{ name: 'clipboard.png', mimeType: 'image/png', data: 'aW1hZ2U=' }], 'What is in [image1]?');
  await vi.waitFor(() => expect(gateway.sendChat).toHaveBeenCalledWith('created-session',
    'What is in [image1]?', undefined, [{ path: '.octipus/attachments/a/clipboard.png' }], undefined, expect.any(String)));
  // The reply ends the turn; a message typed before it would wait in the queue.
  gateway.listener({ kind: 'message', role: 'assistant', content: 'A cat.', turnId: gateway.sendChat.mock.calls.at(-1)?.[5] as string });
  t.submit('Next message');
  expect(gateway.sendChat.mock.calls.at(-1)).toEqual(['created-session', 'Next message', undefined, undefined, undefined, expect.any(String)]);
  await t.app.stop();
});

test('a file that is no image is named, uploaded and not drawn', async () => {
  image.read.mockResolvedValue({ name: 'report.pdf', mimeType: 'application/octet-stream', data: Buffer.alloc(2048).toString('base64') });
  gateway.uploadAttachments.mockResolvedValue({ sessionId: 's', uploaded: [{ path: 'a/report.pdf', name: 'report.pdf' }] });
  const t = mount();
  t.submit('/attach "~/my  docs/at 3\u202fPM/report.pdf"');
  await vi.waitFor(() => expect(t.text()).toContain('[file1] received: report.pdf (2 KB).'));
  expect(image.read).toHaveBeenLastCalledWith('"~/my  docs/at 3\u202fPM/report.pdf"', expect.any(String));
  expect(t.text().match(/report\.pdf/g)).toHaveLength(2); // the command and the line above, no picture
  t.submit('Sum up [file1]');
  await vi.waitFor(() => expect(gateway.sendChat).toHaveBeenCalledWith('s', 'Sum up [file1]', undefined, [{ path: 'a/report.pdf' }], undefined, expect.any(String)));
  await t.app.stop();
});

test('a failed image upload says so and sends nothing', async () => {
  image.read.mockResolvedValue({ name: 'clipboard.png', mimeType: 'image/png', data: 'aW1hZ2U=' });
  gateway.uploadAttachments.mockRejectedValue(new Error('Each attachment must contain data and be no larger than 10 MiB.'));
  const attention = { notify: vi.fn(), setState: vi.fn() };
  const t = mount({ attention: attention as unknown as Attention });
  t.submit('/attach');
  await vi.waitFor(() => expect(t.text()).toContain('[image1] received'));
  t.submit('Look at [image1]');
  await vi.waitFor(() => expect(t.text()).toContain('Message not sent: the upload failed'));
  expect(gateway.sendChat).not.toHaveBeenCalled();
  // A failure, not "the reply is ready".
  expect(attention.notify).toHaveBeenCalledWith('The turn failed');
  expect(attention.notify).not.toHaveBeenCalledWith('The reply is ready');
  await t.app.stop();
});

test('removing the image marker removes it from the outgoing message', async () => {
  image.read.mockResolvedValue({ name: 'clipboard.png', mimeType: 'image/png', data: 'aW1hZ2U=' });
  const t = mount();
  t.submit('/attach');
  await vi.waitFor(() => expect(t.text()).toContain('[image1] received'));
  t.submit('Text only');
  expect(gateway.sendChat.mock.calls.at(-1)?.[3]).toBeUndefined();
  await t.app.stop();
});

test("a turn's tool calls are one collapsed group; Ctrl+O expands every call's arguments and output", async () => {
  const t = mount();
  gateway.listener({ kind: 'agent.start', role: 'general', model: 'm', nodeId: 'root', root: true });
  gateway.listener({ kind: 'tool', agentId: 'root', tool: { state: 'pending', name: 'shell', toolName: 'shell', callId: 'a', args: { command: 'ls -la' } } });
  gateway.listener({ kind: 'tool', agentId: 'root', tool: { state: 'pending', name: 'read_file', toolName: 'read_file', callId: 'b', args: { path: 'a.ts' } } });
  gateway.listener({ kind: 'tool', agentId: 'root', tool: { state: 'completed', name: 'shell', toolName: 'shell', callId: 'a', output: 'total 0\nfile.ts', durationMs: 40 } });
  const collapsed = t.text();
  expect(collapsed).toContain('▸ 2 tool calls · 1 running · 40ms — shell, read_file');
  expect(collapsed).not.toContain('ls -la');
  expect(collapsed).not.toContain('→ shell');
  t.key('\x0f'); // Ctrl+O
  const expanded = t.text();
  expect(expanded).toContain('$ ls -la');
  expect(expanded).toContain('file.ts');
  expect(expanded).toContain('… read_file · running');
  // The next turn starts a new group.
  gateway.listener({ kind: 'message', role: 'assistant', content: 'Done.' });
  gateway.listener({ kind: 'tool', agentId: 'root', tool: { state: 'pending', name: 'websearch', toolName: 'websearch' } });
  expect(t.text().match(/tool calls?/g)).toHaveLength(2);
  await t.app.stop();
});
