import type { Page } from '@playwright/test';
import { json } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';

const persona = {
  id: 'octipus', presetId: 'octipus', name: 'Sparkle', pronouns: 'they/them', tone: 'playful',
  narration: 'minimal', signaturePhrases: [], userFacts: [], appearance: { form: 'ink', color: 'coral' },
};

type Device = { away: boolean; idleSeconds: number; seesIdle: boolean; seesLock: boolean };
const present: Device = { away: false, idleSeconds: 0, seesIdle: true, seesLock: true };
const gone: Device = { ...present, away: true, idleSeconds: 300 };

/** The desktop app as the main window sees it, with what the computer says about its user. */
async function desktop(page: Page, initial: Device = present) {
  await page.addInitScript((initial) => {
    const callbacks: Array<(event: unknown) => void> = [];
    const listeners = new Map<string, number[]>();
    const calls: Array<{ command: string; args?: Record<string, unknown> }> = [];
    let device = initial;
    Object.assign(window, {
      __calls: calls,
      __listening: () => listeners.has('companion:away'),
      __device: (next: Device) => { device = next; listeners.get('companion:away')?.forEach(handler => callbacks[handler]({ payload: next })); },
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
          if (command === 'companion_away') return device;
          return command === 'get_backend_url' ? window.location.origin : null;
        },
      },
    });
    // The window is behind others: every moment counts in the title.
    document.hasFocus = () => false;
  }, initial);
  await page.route('**/api/persona', route => json(route, 200, persona));
}

const notified = (page: Page) => page.evaluate(() =>
  (window as unknown as { __calls: Array<{ command: string; args?: { title: string; body: string } }> }).__calls
    .filter(call => call.command === 'companion_notify').map(call => call.args));
const device = (page: Page, next: Device) => page.evaluate(next =>
  (window as unknown as { __device: (next: Device) => void }).__device(next), next);
const listening = (page: Page) => expect.poll(() => page.evaluate(() =>
  (window as unknown as { __listening: () => boolean }).__listening())).toBe(true);

async function open(page: Page, initial?: Device) {
  await desktop(page, initial);
  const gateway = await stubGateway(page);
  await page.goto('/');
  await listening(page);
  await expect.poll(() => gateway.subscribed()).toBeGreaterThan(0);
  return gateway;
}

test('notifications wait while the computer is left, and are summed up on return', async ({ authenticatedPage: page }) => {
  const gateway = await open(page);
  await device(page, gone);

  gateway.event('chat.response', { response: { response: 'Done.' } }, 's1');
  gateway.event('chat.error', { error: 'It broke.' }, 's2');
  gateway.event('permission.request', { requestId: 'r1', toolId: 'shell', action: 'execute', toolName: 'shell', args: {} }, 's3');
  gateway.event('agent.approval_required', { requestId: 'q1', kind: 'question', summary: 'Which branch?', question: 'Which branch?' }, 's4');
  // All four arrived, and none rang.
  await expect(page).toHaveTitle(/^\(4\) /);
  expect(await notified(page)).toEqual([]);

  // Answered from the phone meanwhile.
  gateway.event('permission.resolved', { requestId: 'r1' }, 's3');
  await expect(page.locator('link[rel="icon"][data-companion]')).toHaveAttribute('data-companion', 'waiting');
  await device(page, present);
  await expect.poll(() => notified(page)).toEqual([
    { title: 'Sparkle: while you were away', body: '1 needs your input, 1 hit a problem, 1 finished.' },
  ]);
  await expect(page.getByTestId('daily-brief')).toBeVisible();

  // Present again: a moment rings as it happens.
  gateway.event('chat.response', { response: { response: 'Also done.' } }, 's5');
  await expect.poll(async () => (await notified(page)).at(-1)).toEqual({ title: 'Sparkle finished', body: 'Also done.' });
});

test('one held notification arrives as it was, also when the app started while away', async ({ authenticatedPage: page }) => {
  const gateway = await open(page, gone);
  await expect.poll(() => page.evaluate(() => (window as unknown as { __calls: Array<{ command: string }> }).__calls.some(call => call.command === 'companion_away'))).toBe(true);
  gateway.event('chat.response', { response: { response: 'The report is written.' } }, 's1');
  await expect(page).toHaveTitle(/^\(1\) /);
  expect(await notified(page)).toEqual([]);

  await device(page, present);
  await expect.poll(() => notified(page)).toEqual([{ title: 'Sparkle finished', body: 'The report is written.' }]);
});

test('holding can be switched off, and the setting says what this computer can tell', async ({ authenticatedPage: page }) => {
  const blind: Device = { away: true, idleSeconds: 0, seesIdle: false, seesLock: true };
  await desktop(page, blind);
  const gateway = await stubGateway(page);
  await page.goto('/persona');
  const setting = page.getByLabel('Hold them while I’m away, and sum them up when I’m back');
  await expect(setting).toBeChecked();
  await expect(page.getByText('Away means the screen is locked. This computer does not tell the idle time.')).toBeVisible();
  await setting.uncheck();

  await listening(page);
  await expect.poll(() => gateway.subscribed()).toBeGreaterThan(0);
  gateway.event('chat.response', { response: { response: 'Rings while away.' } }, 's1');
  await expect.poll(() => notified(page)).toEqual([{ title: 'Sparkle finished', body: 'Rings while away.' }]);
});
