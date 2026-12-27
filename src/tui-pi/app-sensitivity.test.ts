/** Images are sent with a sensitivity while protection levels are on (docs/PROTECTION-LEVELS.md). */
import { beforeEach, expect, test, vi } from 'vitest';
import type { Component, Container, TUI } from '@/tui-kit';
import type { ProtectionStatus } from '@/shared/modules';
import { OctipusTuiApp } from './app';
import { Composer } from './components/composer';
import { MessagesPane } from './components/messages-pane';
import type { AgentSessionEvent } from './gateway-adapter';
import { installOctipusKeybindings } from './keybindings';

const image = { name: 'clipboard.png', mimeType: 'image/png', data: 'aW1hZ2U=' };
vi.mock('./image-attachments', () => ({ readClipboardImage: async () => image, readImageFile: async () => image }));

const gateway = vi.hoisted(() => ({
  listener: (_event: AgentSessionEvent) => {},
  connected: true,
  sendChat: vi.fn((..._args: unknown[]) => true),
  uploadAttachments: vi.fn(async (sessionId: string) => ({ sessionId, uploaded: [{ path: 'a/clipboard.png', name: 'clipboard.png' }] })),
  getJson: vi.fn(async (_path: string): Promise<unknown> => ({ enabled: [] })),
}));
vi.mock('./gateway-adapter', () => ({ GatewayAdapter: class {
  queueList() { return true; }
  queueCancel() { return true; }
  queueHold() { return true; }
  queueRelease() { return true; }
  queuePromote() { return true; }
  on(listener: (event: AgentSessionEvent) => void) { gateway.listener = listener; }
  sendCommand() { return true; }
  sendChat = gateway.sendChat;
  uploadAttachments = gateway.uploadAttachments;
  getJson = gateway.getJson;
  getWorkspace() { return null; }
  isConnected() { return gateway.connected; }
  disconnect() {}
} }));
vi.mock('@/client/cli-session', () => ({ readCliSession: () => null, clearCliSession: () => {} }));

const strip = (lines: readonly string[]) => lines.join('\n').replace(/\x1b\[[0-9;]*m/g, '');
const READY: ProtectionStatus = { localModel: 'qwen-local', localModels: ['qwen-local'], preferred: null, externalConfidential: true, missing: null };

async function withImage() {
  let root!: Container;
  const overlays: Component[] = [];
  const tui = {
    addChild: (child: Container) => { root = child; }, setFocus: vi.fn(), requestRender: vi.fn(), addInputListener: vi.fn(),
    hasOverlay: () => overlays.length > 0, terminal: { rows: 30, columns: 100 },
    showOverlay: (component: Component) => {
      overlays.push(component);
      return { hide: () => { overlays.splice(overlays.indexOf(component), 1); }, focus() {}, setHidden() {}, isHidden: () => false, unfocus() {}, isFocused: () => true, getBounds: () => undefined };
    },
  } as unknown as TUI;
  const app = new OctipusTuiApp(tui, {});
  const composer = root.children.find(c => c instanceof Composer) as Composer;
  const pane = root.children.find(c => c instanceof MessagesPane) as MessagesPane;
  const t = {
    app, composer, overlays,
    submit: (text: string) => { composer.setText(''); composer.onSubmit?.(text); },
    text: () => strip(pane.render(120)),
    picker: () => strip(overlays.at(-1)?.render(100) ?? []),
    press: (...keys: string[]) => { for (const key of keys) overlays.at(-1)?.handleInput?.(key); },
  };
  t.submit('/attach');
  await vi.waitFor(() => expect(t.text()).toContain('[image1] received'));
  return t;
}
const protection = (status: ProtectionStatus) => gateway.getJson.mockResolvedValue({ enabled: ['protection'], protection: status });
const DOWN = '\x1b[B';

beforeEach(() => {
  gateway.connected = true;
  gateway.sendChat.mockClear(); gateway.uploadAttachments.mockClear();
  gateway.getJson.mockReset().mockResolvedValue({ enabled: [] });
  installOctipusKeybindings({});
});

test('with protection off nothing is asked and no level is sent', async () => {
  const t = await withImage();
  t.submit('Look at [image1]');
  await vi.waitFor(() => expect(gateway.sendChat).toHaveBeenCalled());
  expect(gateway.sendChat.mock.calls[0]?.[3]).toEqual([{ path: 'a/clipboard.png' }]);
  await t.app.stop();
});

test('with protection on the level is picked first, with what it means, and sent with the image', async () => {
  protection(READY);
  const t = await withImage();
  t.submit('Look at [image1]');
  await vi.waitFor(() => expect(t.picker()).toContain('How sensitive is the image?'));
  expect(gateway.uploadAttachments).not.toHaveBeenCalled();
  // A message typed meanwhile does not overtake it.
  t.submit('And this');
  expect(t.composer.getText()).toBe('And this');
  t.press(DOWN, DOWN);
  expect(t.picker()).toContain('qwen-local first replaces names');
  t.press('\r');
  await vi.waitFor(() => expect(gateway.sendChat).toHaveBeenCalledTimes(1));
  expect(gateway.sendChat.mock.calls[0]?.slice(1, 4)).toEqual(['Look at [image1]', undefined, [{ path: 'a/clipboard.png', protectionLevel: 3 }]]);
  await t.app.stop();
});

test('Esc brings the message and its image back to the composer', async () => {
  protection(READY);
  const t = await withImage();
  t.submit('Look at [image1]');
  await vi.waitFor(() => expect(t.overlays).toHaveLength(1));
  t.press('\x1b');
  expect(t.overlays).toHaveLength(0);
  expect(t.composer.getText()).toBe('Look at [image1]');
  expect(gateway.uploadAttachments).not.toHaveBeenCalled();
  t.submit('Look at [image1]');
  await vi.waitFor(() => expect(t.overlays).toHaveLength(1));
  t.press('\r');
  await vi.waitFor(() => expect(gateway.sendChat.mock.calls[0]?.[3]).toEqual([{ path: 'a/clipboard.png', protectionLevel: 1 }]));
  await t.app.stop();
});

test('a level without a local model is not sent and says what is missing', async () => {
  protection({ ...READY, localModel: null, localModels: [], missing: 'Protection needs a local model. Set one up on the Models page.' });
  const t = await withImage();
  t.submit('Look at [image1]');
  await vi.waitFor(() => expect(t.picker()).toContain('needs a local model'));
  t.press(DOWN, DOWN, DOWN, '\r');
  expect(t.text()).toContain('Message not sent: Protection needs a local model. Set one up on the Models page.');
  expect(t.composer.getText()).toBe('Look at [image1]');
  expect(gateway.uploadAttachments).not.toHaveBeenCalled();
  await t.app.stop();
});

test('nothing is sent when the server does not say whether protection is on', async () => {
  gateway.getJson.mockRejectedValue(new Error('HTTP 500'));
  const t = await withImage();
  t.submit('Look at [image1]');
  await vi.waitFor(() => expect(t.text()).toContain('could not be checked (HTTP 500)'));
  expect(t.composer.getText()).toBe('Look at [image1]');
  expect(gateway.uploadAttachments).not.toHaveBeenCalled();
  await t.app.stop();
});

test('a message written while disconnected is asked about when it goes out', async () => {
  protection(READY);
  const t = await withImage();
  gateway.connected = false;
  t.submit('Look at [image1]');
  expect(gateway.getJson).not.toHaveBeenCalled();
  gateway.connected = true;
  gateway.listener({ kind: 'status', status: 'connected' });
  await vi.waitFor(() => expect(t.overlays).toHaveLength(1));
  t.press(DOWN, '\r');
  await vi.waitFor(() => expect(gateway.sendChat.mock.calls[0]?.[3]).toEqual([{ path: 'a/clipboard.png', protectionLevel: 2 }]));
  await t.app.stop();
});
