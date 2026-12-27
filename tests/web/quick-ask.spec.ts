import type { Page } from '@playwright/test';
import { json } from './fixtures/api-stubs';
import { expect, stubTab, test } from './fixtures/auth';
import { type GatewayStub, stubGateway } from './fixtures/gateway';

test.use({ launchOptions: { args: ['--use-fake-ui-for-media-stream', '--use-fake-device-for-media-stream'] } });

/** The desktop app's side of the panel: what it was asked, and its two events. */
async function desktop(page: Page, held: boolean) {
  await page.addInitScript(held => {
    const callbacks: Array<(event: unknown) => void> = [];
    const listeners = new Map<string, number[]>();
    const calls: Array<{ command: string; args?: Record<string, unknown> }> = [];
    Object.assign(window, {
      __calls: calls,
      __shortcut: (edge: 'press' | 'release') => listeners.get(`quick-ask:${edge}`)?.forEach(handler => callbacks[handler]({ payload: null })),
      __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener: () => {} },
      __TAURI_INTERNALS__: {
        transformCallback: (callback: (event: unknown) => void) => callbacks.push(callback) - 1,
        invoke: async (command: string, args?: Record<string, unknown>) => {
          if (command === 'plugin:event|listen') {
            const event = args?.event as string;
            listeners.set(event, [...listeners.get(event) ?? [], args?.handler as number]);
            return args?.handler;
          }
          calls.push({ command, args });
          return command === 'quick_ask_held' ? held : null;
        },
      },
    });
  }, held);
}

const asked = (page: Page, command: string) => page.evaluate(command =>
  (window as unknown as { __calls: Array<{ command: string; args?: unknown }> }).__calls.filter(call => call.command === command).map(call => call.args), command);
const shortcut = (page: Page, edge: 'press' | 'release') => page.evaluate(edge =>
  (window as unknown as { __shortcut: (edge: string) => void }).__shortcut(edge), edge);

async function server(page: Page, sttAvailable: boolean, gateway?: (stub: GatewayStub) => void) {
  const stub = await stubGateway(page);
  gateway?.(stub);
  await page.route('**/api/companion/settings', route => json(route, 200, { supervisorSessionId: 'sess-1', modelName: 'm', enabled: true }));
  await page.route('**/api/voice/status', route => json(route, 200, { sttAvailable, sttReason: null, ttsAvailable: false, ttsReason: null }));
  const sent: unknown[] = [];
  await page.route('**/api/chat', route => {
    sent.push(route.request().postDataJSON());
    return json(route, 200, { response: '## Done\n\nThe **release notes** are in [the draft](https://example.invalid/d).' });
  });
  await page.setViewportSize({ width: 400, height: 180 });
  return sent;
}

test('a tap opens typing; the reply is plain text and opens its conversation', async ({ authenticatedPage: page }) => {
  await desktop(page, false);
  const sent = await server(page, true);
  await page.goto('/quick-ask');
  const panel = page.getByRole('main', { name: 'Quick ask' });
  await panel.getByRole('textbox', { name: 'Ask your companion' }).fill('write the notes');
  await page.keyboard.press('Enter');
  const reply = panel.getByRole('button', { name: 'Done The release notes are in the draft.' });
  await expect(reply).toBeVisible();
  expect(sent).toEqual([{ sessionId: 'sess-1', message: 'write the notes', outputMode: 'inline', turnId: expect.any(String) }]);
  expect(await asked(page, 'quick_ask_focus')).toHaveLength(1);
  await reply.click();
  await expect.poll(() => asked(page, 'quick_ask_open')).toEqual([{ session: 'sess-1' }]);
  // The panel is the whole window: no app shell around it.
  await expect(page.getByRole('button', { name: 'Open Octipus companion' })).toHaveCount(0);
});

test('an answer the panel shows is not notified by the main window as well', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page.context());
  // The main window, behind other apps.
  const main = await page.context().newPage();
  await stubTab(main);
  await main.addInitScript(() => {
    const shown: string[] = [];
    class Recording { static permission = 'granted'; constructor(_title: string, options: NotificationOptions) { shown.push(options.body ?? ''); } close() {} }
    Object.defineProperty(window, 'Notification', { value: Recording, configurable: true });
    Object.assign(window, { __shown: shown });
    document.hasFocus = () => false;
    localStorage.setItem('octipus.companion.prefs', JSON.stringify({ notify: true }));
  });
  await main.goto('/settings');
  await expect.poll(() => gateway.subscribed()).toBe(1);

  await desktop(page, false);
  const sent = await server(page, true);
  await page.goto('/quick-ask');
  await page.getByRole('textbox', { name: 'Ask your companion' }).fill('write the notes');
  await page.keyboard.press('Enter');
  await expect(page.getByRole('button', { name: /release notes/ })).toBeVisible();
  const { turnId } = sent[0] as { turnId: string };
  gateway.event('chat.response', { response: { response: 'The release notes are in the draft.' }, turnId }, 'sess-1');
  gateway.event('chat.response', { response: { response: 'Another chat is done.' } }, 'sess-2');
  await expect.poll(() => main.evaluate(() => (window as unknown as { __shown: string[] }).__shown)).toEqual(['Another chat is done.']);
});

test('a panel hidden while it waits leaves the answer to the main window, in a webview that keeps quiet about it', async ({ authenticatedPage: page }) => {
  await stubGateway(page);
  await desktop(page, false);
  await server(page, true);
  let release!: () => void;
  const gate = new Promise<void>(resolve => { release = resolve; });
  let turnId = '';
  await page.route('**/api/chat', async route => {
    turnId = route.request().postDataJSON().turnId;
    await gate;
    return json(route, 200, { response: 'Done.' });
  });
  await page.goto('/quick-ask');
  await page.getByRole('textbox', { name: 'Ask your companion' }).fill('write the notes');
  await page.keyboard.press('Enter');
  await expect.poll(() => turnId).not.toBe('');
  const claimed = async () => (await page.evaluate(() => localStorage.getItem('octipus.companion.notified') ?? '')).includes(turnId);
  await expect.poll(claimed).toBe(true);
  // The page stays "visible" throughout, as in such a webview.
  await page.keyboard.press('Escape');
  await expect.poll(claimed).toBe(false);
  await expect.poll(async () => (await asked(page, 'quick_ask_hide')).length).toBe(1);
  await shortcut(page, 'press');
  await expect.poll(claimed).toBe(true);
  await page.getByRole('button', { name: 'Close quick ask' }).click();
  await expect.poll(claimed).toBe(false);
  release();
});

test('holding the shortcut records, and releasing it sends what was said', async ({ authenticatedPage: page }) => {
  await desktop(page, true);
  const sent = await server(page, true);
  const clips: Array<{ audio: string; format: string }> = [];
  await page.route('**/api/voice/transcribe', route => {
    clips.push(route.request().postDataJSON());
    return json(route, 200, { text: 'what is left to do' });
  });
  await page.goto('/quick-ask');
  const panel = page.getByRole('main', { name: 'Quick ask' });
  await expect(panel).toContainText('Listening…');
  await page.waitForTimeout(600);
  await shortcut(page, 'release');
  await expect(panel.getByRole('button', { name: /release notes/ })).toBeVisible();
  expect(clips).toHaveLength(1);
  expect(clips[0].audio.length).toBeGreaterThan(0);
  expect(sent).toEqual([{ sessionId: 'sess-1', message: 'what is left to do', outputMode: 'inline', turnId: expect.any(String) }]);
});

test('a waiting request is answered in the panel, and only a complete one can be approved', async ({ authenticatedPage: page }) => {
  await desktop(page, false);
  let gateway: GatewayStub | undefined;
  await server(page, true, stub => { gateway = stub; });
  await page.goto('/quick-ask');
  const panel = page.getByRole('main', { name: 'Quick ask' });
  const input = panel.getByRole('textbox', { name: 'Ask your companion' });
  await expect(input).toBeVisible();
  // Half typed: the request waits its turn.
  await input.fill('half a question');
  gateway!.event('permission.request', { requestId: 'p1', toolId: 'shell', action: 'execute', args: { command: 'git status && git log -1' } }, 'other');
  await expect(input).toHaveValue('half a question');
  await input.fill('');
  const request = panel.getByRole('group', { name: 'Waiting for you' });
  await expect(request).toContainText('shell · execute');
  await expect(request).toContainText('command: git status && git log -1');
  await request.getByRole('button', { name: 'Approve' }).click();
  await expect.poll(() => gateway!.sent.filter(message => message.type === 'permission.respond')).toMatchObject([{ requestId: 'p1', approved: true }]);
  gateway!.event('permission.resolved', { requestId: 'p1' }, 'other');
  await expect(input).toBeVisible();

  gateway!.event('permission.request', { requestId: 'p2', toolId: 'shell', action: 'execute', args: { command: `echo ${'x'.repeat(200)}; rm -rf build` } }, 'other');
  await expect(request).toContainText('…');
  await expect(request.getByRole('button', { name: 'Approve' })).toHaveCount(0);
  await request.getByRole('button', { name: 'Open to review' }).click();
  await expect.poll(() => asked(page, 'quick_ask_open')).toEqual([{ session: 'other' }]);
  await request.getByRole('button', { name: 'Later' }).click();
  await expect(input).toBeVisible();
});

test('a request too long for the window is not approvable there', async ({ authenticatedPage: page }) => {
  await desktop(page, false);
  let gateway: GatewayStub | undefined;
  await server(page, true, stub => { gateway = stub; });
  await page.setViewportSize({ width: 400, height: 200 });
  await page.goto('/quick-ask');
  await expect(page.getByRole('textbox', { name: 'Ask your companion' })).toBeVisible();
  // Within the length limits, but taller than the panel.
  const wide = 'WWWWWW '.repeat(11);
  gateway!.event('permission.request', { requestId: 'p1', toolId: 'shell', action: 'execute', args: { a: wide, b: wide, c: wide } }, 'other');
  const request = page.getByRole('group', { name: 'Waiting for you' });
  await expect(request.getByRole('button', { name: 'Open to review' })).toBeVisible();
  await expect(request.getByRole('button', { name: 'Approve' })).toHaveCount(0);
  await expect(request.getByRole('button', { name: 'Deny' })).toBeInViewport({ ratio: 1 });
  await expect(request.getByText('shell · execute')).toBeInViewport({ ratio: 1 });
});

test('an approval asks for you; a long turn says so and hides', async ({ authenticatedPage: page }) => {
  await page.clock.install();
  await desktop(page, false);
  let gateway: GatewayStub | undefined;
  await server(page, true, stub => { gateway = stub; });
  // The turn never ends.
  await page.route('**/api/chat', () => {});
  await page.goto('/quick-ask');
  const panel = page.getByRole('main', { name: 'Quick ask' });
  await panel.getByRole('textbox', { name: 'Ask your companion' }).fill('tidy up the notes');
  await page.keyboard.press('Enter');
  await expect(panel).toContainText('Thinking…');
  gateway!.event('agent.approval_required', { requestId: 'r1', summary: 'Delete two notes?', question: 'Delete them?', options: [] }, 'sess-1');
  const request = panel.getByRole('group', { name: 'Waiting for you' });
  await expect(request).toContainText('Delete two notes?');
  await expect(request.getByRole('button', { name: 'Approve' })).toBeVisible();
  gateway!.event('approval.resolved', { requestId: 'r1' }, 'sess-1');
  await expect(panel).toContainText('Thinking…');
  await page.clock.fastForward('02:01');
  await expect(panel.getByRole('button', { name: 'Still working · Open chat' })).toBeVisible();
  await page.clock.fastForward(12_500);
  await expect.poll(() => asked(page, 'quick_ask_hide')).toHaveLength(1);
});

test('a hidden panel loads again after a sign-in in the main window', async ({ authenticatedPage: page }) => {
  await desktop(page, false);
  await server(page, true);
  await page.goto('/quick-ask');
  await expect(page.getByRole('textbox', { name: 'Ask your companion' })).toBeVisible();
  await page.evaluate(() => { (window as unknown as { __old: boolean }).__old = true; });
  await shortcut(page, 'press');
  await shortcut(page, 'release');
  expect(await page.evaluate(() => (window as unknown as { __old?: boolean }).__old)).toBe(true);

  await page.evaluate(() => localStorage.setItem('auth_token', 'another-sign-in'));
  const reloaded = page.waitForEvent('load');
  await shortcut(page, 'press');
  await reloaded;
});

test('without speech recognition it asks for typing, and Escape hides it', async ({ authenticatedPage: page }) => {
  await desktop(page, true);
  await server(page, false);
  await page.goto('/quick-ask');
  const panel = page.getByRole('main', { name: 'Quick ask' });
  await expect(panel).toContainText('The server cannot hear yet');
  await expect(panel.getByRole('textbox', { name: 'Ask your companion' })).toBeFocused();
  await page.keyboard.press('Escape');
  await expect.poll(() => asked(page, 'quick_ask_hide')).toHaveLength(1);
});

/** Drags files over the panel and drops them, as the webview reports it. Returns whether the page kept them from the webview, which opens a file nobody took in place of the app. */
const dropFiles = (page: Page, ...files: Array<{ name: string; size: number }>) => page.getByRole('main', { name: 'Quick ask' }).evaluate((panel, files) => {
  const dataTransfer = new DataTransfer();
  for (const { name, size } of files) dataTransfer.items.add(new File([new Uint8Array(size)], name));
  const fire = (type: string) => panel.dispatchEvent(new DragEvent(type, { dataTransfer, bubbles: true, cancelable: true }));
  fire('dragover');
  return !fire('drop');
}, files);

async function uploads(page: Page, status = 200) {
  const bodies: string[] = [];
  await page.route('**/api/modules', route => json(route, 200, { modules: [], enabled: [], capabilities: [] }));
  await page.route('**/api/sessions/sess-1/attachments', route => {
    bodies.push(route.request().postDataBuffer()?.toString('latin1') ?? '');
    const uploaded = [...bodies.at(-1)!.matchAll(/filename="([^"]+)"/g)].map(([, name]) => ({ path: `up/${name}`, name }));
    return status === 200 ? json(route, 200, { uploaded }) : json(route, status, { error: 'The disk is full.' });
  });
  return bodies;
}

test('files dropped on the panel go with the next message, and only with that one', async ({ authenticatedPage: page }) => {
  await desktop(page, false);
  const sent = await server(page, true);
  const bodies = await uploads(page);
  await page.goto('/quick-ask');
  const input = page.getByRole('textbox', { name: 'Ask your companion' });
  await expect(input).toBeVisible();
  expect(await dropFiles(page, { name: 'report.pdf', size: 9 }, { name: 'wrong.txt', size: 3 }, { name: 'empty.txt', size: 0 })).toBe(true);
  const list = page.getByRole('list', { name: 'Attached files' });
  await expect(list.getByRole('listitem')).toHaveCount(2);
  await expect(page.getByText('empty.txt is empty.')).toBeVisible();
  await page.getByRole('button', { name: 'Remove wrong.txt' }).click();
  await input.fill('sum this up');
  await page.keyboard.press('Enter');
  await expect(page.getByRole('button', { name: /release notes/ })).toBeVisible();
  expect(bodies).toHaveLength(1);
  expect(sent).toEqual([{ sessionId: 'sess-1', message: 'sum this up', outputMode: 'inline', turnId: expect.any(String), fileRefs: [{ path: 'up/report.pdf' }] }]);

  // Over the reply, and without a word typed.
  await dropFiles(page, { name: 'photo.png', size: 5 });
  await expect(list.getByRole('listitem')).toHaveCount(1);
  await input.press('Enter');
  await expect.poll(() => sent.length).toBe(2);
  expect(sent[1]).toMatchObject({ message: 'Attached: photo.png', fileRefs: [{ path: 'up/photo.png' }] });
});

test('a spoken question takes the dropped files along', async ({ authenticatedPage: page }) => {
  await desktop(page, false);
  const sent = await server(page, true);
  await uploads(page);
  await page.route('**/api/voice/transcribe', route => json(route, 200, { text: 'what does it say' }));
  await page.goto('/quick-ask');
  await expect(page.getByRole('textbox', { name: 'Ask your companion' })).toBeVisible();
  await dropFiles(page, { name: 'report.pdf', size: 9 });
  await shortcut(page, 'press');
  await expect(page.getByText('Listening…')).toBeVisible();
  await page.waitForTimeout(600);
  await shortcut(page, 'release');
  await expect.poll(() => sent).toMatchObject([{ message: 'what does it say', fileRefs: [{ path: 'up/report.pdf' }] }]);
});

test('a question that could not be sent stays in the panel with its files', async ({ authenticatedPage: page }) => {
  await desktop(page, false);
  const sent = await server(page, true);
  await uploads(page, 500);
  await page.goto('/quick-ask');
  const input = page.getByRole('textbox', { name: 'Ask your companion' });
  await expect(input).toBeVisible();
  await dropFiles(page, { name: 'report.pdf', size: 9 });
  await input.fill('sum this up');
  await input.press('Enter');
  await expect(page.getByText('Not sent: The disk is full.')).toBeVisible();
  await expect(input).toHaveValue('sum this up');
  await expect(page.getByRole('button', { name: 'Remove report.pdf' })).toBeVisible();
  expect(sent).toEqual([]);
});

test('with protection levels on, dropped files need a sensitivity first', async ({ authenticatedPage: page }) => {
  await desktop(page, false);
  const sent = await server(page, true);
  await uploads(page);
  await page.route('**/api/modules', route => json(route, 200, { modules: [], enabled: ['protection'], capabilities: [], protection: { localModel: null, localModels: [], preferred: null, externalConfidential: false, missing: 'No local model is set up.' } }));
  await page.goto('/quick-ask');
  const input = page.getByRole('textbox', { name: 'Ask your companion' });
  await expect(input).toBeVisible();
  await dropFiles(page, { name: 'report.pdf', size: 9 });
  const level = page.getByLabel('Attachment sensitivity');
  await expect(level).toBeInViewport({ ratio: 1 });
  await input.fill('sum this up');
  await input.press('Enter');
  await expect(page.getByText('Not sent: Choose how sensitive the files are, then send.')).toBeVisible();
  await expect(input).toHaveValue('sum this up');
  expect(sent).toEqual([]);
  // The panel has no room for the Models page.
  await expect(page.getByRole('link', { name: 'Open Models' })).toHaveCount(0);
  await level.selectOption('2');
  await input.press('Enter');
  await expect.poll(() => sent).toMatchObject([{ message: 'sum this up', fileRefs: [{ path: 'up/report.pdf', protectionLevel: 2 }] }]);
});

test('protection switched on in the main window meanwhile is noticed', async ({ authenticatedPage: page }) => {
  await desktop(page, false);
  const sent = await server(page, true);
  await uploads(page);
  await page.goto('/quick-ask');
  const input = page.getByRole('textbox', { name: 'Ask your companion' });
  await expect(input).toBeVisible();
  await dropFiles(page, { name: 'report.pdf', size: 9 });
  await expect(page.getByRole('button', { name: 'Remove report.pdf' })).toBeVisible();
  await expect(page.getByLabel('Attachment sensitivity')).toHaveCount(0);
  await page.route('**/api/modules', route => json(route, 200, { modules: [], enabled: ['protection'], capabilities: [] }));
  await input.press('Enter');
  await expect(page.getByLabel('Attachment sensitivity')).toBeVisible();
  expect(sent).toEqual([]);
});

test('files go when the panel is dismissed; an upload that fails while it is hidden brings it back', async ({ authenticatedPage: page }) => {
  await desktop(page, false);
  await server(page, true);
  await uploads(page);
  let fail!: () => void;
  const gate = new Promise<void>(resolve => { fail = resolve; });
  await page.route('**/api/sessions/sess-1/attachments', async route => { await gate; return json(route, 500, { error: 'The disk is full.' }); });
  await page.goto('/quick-ask');
  const input = page.getByRole('textbox', { name: 'Ask your companion' });
  await expect(input).toBeVisible();
  const remove = page.getByRole('button', { name: 'Remove report.pdf' });
  await dropFiles(page, { name: 'report.pdf', size: 9 });
  await expect(remove).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(remove).toHaveCount(0);

  await dropFiles(page, { name: 'report.pdf', size: 9 });
  await input.fill('sum this up');
  await input.press('Enter');
  await expect(page.getByText('Thinking…')).toBeVisible();
  await page.keyboard.press('Escape');
  await expect.poll(async () => (await asked(page, 'quick_ask_hide')).length).toBe(2);
  fail();
  await expect.poll(async () => (await asked(page, 'quick_ask_show')).length).toBe(1);
  await expect(page.getByText('Not sent: The disk is full.')).toBeVisible();
  await expect(remove).toBeVisible();
});

test('files are not taken while the panel is busy', async ({ authenticatedPage: page }) => {
  await desktop(page, false);
  await server(page, true);
  await page.route('**/api/chat', () => {});
  await page.goto('/quick-ask');
  await page.getByRole('textbox', { name: 'Ask your companion' }).fill('write the notes');
  await page.keyboard.press('Enter');
  await expect(page.getByText('Thinking…')).toBeVisible();
  expect(await dropFiles(page, { name: 'report.pdf', size: 9 })).toBe(true);
  await expect(page.getByText('Thinking…')).toBeVisible();
});

test('a file or link dropped where nothing takes it does not replace the desktop app, signed in or not', async ({ page }) => {
  await desktop(page, false);
  await stubGateway(page);
  await page.goto('/login');
  const field = page.locator('input').first();
  await expect(field).toBeVisible();
  const refused = (what: 'file' | 'link' | 'text', where: 'body' | 'input') => page.evaluate(([what, where]) => {
    const dataTransfer = new DataTransfer();
    if (what === 'file') dataTransfer.items.add(new File(['x'], 'report.pdf'));
    else dataTransfer.setData(what === 'link' ? 'text/uri-list' : 'text/plain', 'https://example.invalid/');
    return !document.querySelector(where)!.dispatchEvent(new DragEvent('drop', { dataTransfer, bubbles: true, cancelable: true }));
  }, [what, where] as const);
  await expect.poll(() => refused('file', 'body')).toBe(true);
  expect(await refused('file', 'input')).toBe(true);
  expect(await refused('link', 'body')).toBe(true);
  expect(await refused('link', 'input')).toBe(false);
  expect(await refused('text', 'body')).toBe(false);
});
