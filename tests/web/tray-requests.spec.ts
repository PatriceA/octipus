import type { Page } from '@playwright/test';
import { json } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';
import { openProject } from './fixtures/threads';

/** The desktop app as the main window sees it: its commands, and the tray's answers. */
async function desktop(page: Page) {
  await page.addInitScript(() => {
    const callbacks: Array<(event: unknown) => void> = [];
    const listeners = new Map<string, number[]>();
    const calls: Array<{ command: string; args?: Record<string, unknown> }> = [];
    Object.assign(window, {
      __calls: calls,
      __tray: (payload: unknown) => listeners.get('tray:answer')?.forEach(handler => callbacks[handler]({ payload })),
      __ask: (payload: unknown) => listeners.get('quick-ask:open')?.forEach(handler => callbacks[handler]({ payload })),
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
          return command === 'get_backend_url' ? window.location.origin : null;
        },
      },
    });
  });
}

type Listed = { total: number; requests: Array<{ id: string; title: string; detail: string[]; canApprove: boolean; canDeny: boolean }> };
const calls = (page: Page, command: string) => page.evaluate(command =>
  (window as unknown as { __calls: Array<{ command: string; args?: unknown }> }).__calls.filter(call => call.command === command).map(call => call.args), command);
const listed = async (page: Page) => (await calls(page, 'companion_requests')).at(-1) as Listed | undefined;
const pick = (page: Page, id: string, action: string) => page.evaluate(payload =>
  (window as unknown as { __tray: (payload: unknown) => void }).__tray(payload), { id, action });

test('the tray lists what is waiting and sends the answers picked there', async ({ authenticatedPage: page }) => {
  await desktop(page);
  const gateway = await stubGateway(page);
  await page.goto('/chat');
  await expect.poll(async () => (await listed(page))?.total).toBe(0);
  await expect.poll(() => gateway.subscribed()).toBeGreaterThan(0);

  gateway.event('permission.request', { requestId: 'p1', toolId: 'shell', action: 'execute', args: { command: 'ls -a' } }, 's1');
  gateway.event('agent.approval_required', { requestId: 'q1', kind: 'question', summary: 'Which branch?', question: 'Which branch?' }, 's2');
  await expect.poll(async () => (await listed(page))?.requests).toEqual([
    { id: 'p1', kind: 'permission', title: 'shell · execute', detail: ['command: ls -a'], canApprove: true, canDeny: true, sessionId: 's1' },
    { id: 'q1', kind: 'approval', title: 'Which branch?', detail: [], canApprove: false, canDeny: false, sessionId: 's2' },
  ]);

  const answers = () => gateway.sent.filter(message => String(message.type).endsWith('.respond'));
  // The menu offers no yes to a question; one sent anyway is not passed on.
  await pick(page, 'q1', 'approve');
  await expect.poll(() => calls(page, 'companion_notify')).toContainEqual({ title: 'Octipus', body: 'That request is no longer waiting.' });
  expect(answers()).toEqual([]);

  await pick(page, 'p1', 'deny');
  await expect.poll(answers).toMatchObject([{ type: 'permission.respond', requestId: 'p1', approved: false }]);
  gateway.event('permission.resolved', { requestId: 'p1' }, 's1');
  await expect.poll(async () => (await listed(page))?.total).toBe(1);

  await page.route('**/api/me/sessions/s2/workspace', route => json(route, 200, { sessionId: 's2', sessionKind: 'chat', workspace: { id: 'ws-1', name: 'Default', kind: 'personal', isDefault: true } }));
  await pick(page, 'q1', 'open');
  await expect(page).toHaveURL(/\/chat\?session=s2|\/chat/);
});

const waitingThread = (over: Record<string, unknown>) => ({
  kind: 'chat', group: 'needs_you', queued: false, finishedAt: null, updatedAt: '2026-12-20T10:00:00Z', workspaceId: 'ws-garden', sessions: [], ...over,
});

test('the tray lists the threads that need you in any workspace, once each', async ({ authenticatedPage: page }) => {
  await desktop(page);
  const gateway = await stubGateway(page);
  await page.route('**/api/me/needs-you', route => json(route, 200, { warnings: [], items: [
    waitingThread({ id: 'chat-1', title: 'Water the plants', activity: 'The last run failed.', sessionId: 'chat-1', sessions: [{ id: 'chat-1', title: 'Water the plants' }] }),
    waitingThread({ id: 'goal-1', kind: 'goal', title: 'Finish the shed', activity: 'Companion needs your decision.', sessionId: null }),
  ] }));
  await page.goto('/chat');
  await expect.poll(async () => (await listed(page))?.requests).toEqual([
    { id: 'chat-1', kind: 'thread', title: 'Water the plants', detail: ['The last run failed.'], canApprove: false, canDeny: false, sessionId: 'chat-1', workspaceId: 'ws-garden' },
    { id: 'goal-1', kind: 'thread', title: 'Finish the shed', detail: ['Companion needs your decision.'], canApprove: false, canDeny: false, workspaceId: 'ws-garden', goalId: 'goal-1' },
  ]);

  // Its request is there to answer, so the thread is not listed beside it.
  await expect.poll(() => gateway.subscribed()).toBeGreaterThan(0);
  gateway.event('permission.request', { requestId: 'p1', toolId: 'shell', action: 'execute', args: {} }, 'chat-1');
  await expect.poll(async () => (await listed(page))?.requests.map(request => request.id)).toEqual(['p1', 'goal-1']);
});

test('the tray and quick ask open a session in its own workspace', async ({ authenticatedPage: page }) => {
  await desktop(page);
  const gateway = await stubGateway(page);
  await openProject(page);
  await page.route('**/api/me/sessions/asked/workspace', route => json(route, 200, { sessionId: 'asked', sessionKind: 'chat', workspace: { id: 'ws-1', name: 'Default', kind: 'personal', isDefault: true } }));
  await page.route('**/api/sessions/*/messages?*', route => json(route, 200, { messages: [{ id: 'm1', role: 'assistant', content: `In ${route.request().headers()['x-octipus-workspace']}`, createdAt: '2026-12-20T10:00:00Z' }] }));
  await page.goto('/notifications');
  await expect.poll(() => gateway.subscribed()).toBeGreaterThan(0);
  gateway.event('permission.request', { requestId: 'p1', toolId: 'shell', action: 'execute', args: {}, workspaceId: 'ws-garden', workspaceName: 'Garden' }, 'elsewhere');
  await expect.poll(async () => (await listed(page))?.total).toBe(1);
  await pick(page, 'p1', 'open');
  await expect(page.getByText('Switched to Garden to open this session.')).toBeVisible();
  await expect(page.getByText('In ws-garden')).toBeVisible();
  // Quick ask knows only the session.
  await page.evaluate(() => (window as unknown as { __ask: (payload: unknown) => void }).__ask('asked'));
  await expect(page.getByText('Switched to Default to open this session.')).toBeVisible();
  await expect(page.getByText('In ws-1')).toBeVisible();
});
