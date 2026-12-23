import type { Route } from '@playwright/test';
import { json, openChatTool, selectChatSession } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';

test.describe('chat page', () => {
  test('model inspector follows actual runs when switching sessions, not the global default', async ({ authenticatedPage: page }) => {
    await page.route('**/api/models', route => json(route, 200, { models: [{ name: 'cli/claude', isDefault: true }] }));
    await page.route('**/api/agents?sessionId=**', route => {
      const sid = new URL(route.request().url()).searchParams.get('sessionId');
      const common = { sessionId: sid, iteration: 1 };
      return json(route, 200, { agents: sid === 'sess-1' ? [
        { ...common, id: 'old-coordinator', role: 'general', root: true, model: 'cli/claude', status: 'completed', createdAt: '2026-11-12T10:00:00Z' },
        { ...common, id: 'project-worker', role: 'coding', model: 'cli/codex', status: 'completed', createdAt: '2026-11-12T10:01:00Z' },
      ] : [
        { ...common, id: 'current-coordinator', role: 'general', root: true, model: 'deepseek/project-model', status: 'running', createdAt: '2026-11-12T10:00:00Z' },
        { ...common, id: 'finished-worker', role: 'review', model: 'older-review-model', status: 'completed', createdAt: '2026-11-12T10:01:00Z' },
      ] });
    });
    await page.route('**/api/sessions/*/model-controls', route => {
      const first = route.request().url().includes('/sess-1/');
      return json(route, 200, { revision: 0, bindings: [], overrides: [], runs: [{ id: 'run', role: first ? 'coding' : 'general', root: !first, topic: 'build', status: first ? 'completed' : 'running', adapter: first ? 'Codex CLI' : 'openrouter', model: first ? 'actual-codex-model' : 'deepseek/project-model', at: '2026-11-12T10:01:00Z' }] });
    });
    await page.goto('/chat');
    await selectChatSession(page, 'sess-1');
    await openChatTool(page, 'Models');
    await expect(page.getByTestId('session-run-model')).toHaveText('actual-codex-model');
    await selectChatSession(page, 'sess-2');
    await openChatTool(page, 'Models');
    await expect(page.getByTestId('session-run-model')).toHaveText('deepseek/project-model');
    await expect(page.getByText('Coordinator · running', { exact: true })).toBeVisible();
    await selectChatSession(page, 'sess-1');
    await openChatTool(page, 'Models');
    await expect(page.getByTestId('session-run-model')).toHaveText('actual-codex-model');
  });

  test('a session with no runs does not invent a model from the registry', async ({ authenticatedPage: page }) => {
    await page.goto('/chat');
    await selectChatSession(page, 'sess-1');
    await openChatTool(page, 'Models');
    await expect(page.getByText('No model recorded yet.', { exact: true })).toBeVisible();
  });

  test.beforeEach(async ({ authenticatedPage: page }) => {
    await page.route('**/api/chat/send**', (route) =>
      json(route, 200, {
        response: 'Hello from the stubbed assistant.',
        sessionId: 'sess-1',
        tokens: 12,
      }),
    );
    // A stand-in `/gateway`, so the page never tries a live socket.
    await stubGateway(page);
  });

  test('loads a conversation without session navigation or default inspectors', async ({ authenticatedPage: page }) => {
    await page.goto('/chat');
    await selectChatSession(page, 'sess-1');
    await expect(page).toHaveURL(/\/chat/);
    await expect(page.getByTestId('current-session-title')).toHaveText('First chat');
    await expect(page.locator('[aria-label="Conversation header"]').getByRole('button')).toHaveCount(1);
    await expect(page.getByRole('button', { name: /New work|Switch conversation|Open Companion chat/ })).toHaveCount(0);
    await expect(page.getByTestId('session-usage')).toHaveCount(0);
    await expect(page.getByRole('region', { name: 'Work plan' })).toHaveCount(0);
  });

  test('empty input cannot be submitted', async ({ authenticatedPage: page }) => {
    await page.goto('/chat');
    await selectChatSession(page, 'sess-1');
    // The Send button is rendered by PromptInput; it may be absent when no session active.
    const submit = page.getByRole('button', { name: /send/i }).first();
    if (await submit.isVisible().catch(() => false)) {
      // With empty input, button should be disabled.
      await expect(submit).toBeDisabled();
    }
  });

  test('typing a message updates the input', async ({ authenticatedPage: page }) => {
    await page.goto('/chat');
    await selectChatSession(page, 'sess-1');
    const input = page.getByPlaceholder(/send a message|create a session/i).first();
    await input.waitFor({ state: 'visible', timeout: 10_000 });
    await input.fill('Hello world');
    await expect(input).toHaveValue('Hello world');
  });

  test('long message fills without truncation', async ({ authenticatedPage: page }) => {
    await page.goto('/chat');
    await selectChatSession(page, 'sess-1');
    const input = page.getByPlaceholder(/send a message|create a session/i).first();
    await input.waitFor({ state: 'visible' });
    const longMsg = 'A'.repeat(2000);
    await input.fill(longMsg);
    await expect(input).toHaveValue(longMsg);
  });

  test('a direct route change switches the conversation', async ({ authenticatedPage: page }) => {
    await page.goto('/chat?session=sess-1');
    await expect(page.getByTestId('current-session-title')).toHaveText('First chat');
    await selectChatSession(page, 'sess-2');
    await expect(page.getByTestId('current-session-title')).toHaveText('Second chat');
    await selectChatSession(page, 'sess-1');
    await expect(page.getByTestId('current-session-title')).toHaveText('First chat');
  });

  test('phone session tools use a keyboard-dismissible inspector and leave the conversation unobstructed', async ({ authenticatedPage: page }) => {
    await page.setViewportSize({ width: 390, height: 844 });
    await page.goto('/chat?session=sess-1');

    const opener = page.getByRole('button', { name: 'Session tools', exact: true });
    const dialog = await openChatTool(page, 'Environment');
    await expect(dialog.getByText('No execution environments are configured.', { exact: false })).toBeVisible();
    await expect(opener).toHaveAttribute('aria-expanded', 'true');
    await page.keyboard.press('Escape');
    await expect(dialog).toHaveCount(0);
    await expect(opener).toBeFocused();
    await expect(page.getByPlaceholder('Send a message or change direction...')).toBeVisible();
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  });

  test('restores all 53 tool calls from a 243-event durable agent history', async ({ authenticatedPage: page }) => {
    const now = new Date().toISOString();
    const toolStarts = Array.from({ length: 53 }, (_, index) => ({
      seq: index + 1,
      type: 'action',
      agentId: 'history-agent',
      data: { toolCalls: [{ id: `call-${index + 1}`, name: `tool-${index + 1}` }] },
      timestamp: now,
    }));
    const toolCompletions = Array.from({ length: 53 }, (_, index) => ({
      seq: index + 54,
      type: 'action',
      agentId: 'history-agent',
      data: {
        type: 'tool_call_complete',
        toolCallId: `call-${index + 1}`,
        name: `tool-${index + 1}`,
        status: 'completed',
      },
      timestamp: now,
    }));
    const remaining = Array.from({ length: 137 }, (_, index) => ({
      seq: index + 107,
      type: 'thought',
      agentId: 'history-agent',
      data: { text: `thought-${index + 1}` },
      timestamp: now,
    }));
    const allEvents = [...toolStarts, ...toolCompletions, ...remaining];
    const requestedCursors: number[] = [];
    const pendingFirstPages: Route[] = [];
    let releaseHistory = false;

    await page.route('**/api/agents?sessionId=**', (route) =>
      json(route, 200, {
        agents: [{
          id: 'history-agent',
          sessionId: 'sess-1',
          role: 'general',
          root: false,
          model: 'gemini-general',
          status: 'completed',
          completionReason: 'iteration_limit',
          createdAt: now,
          completedAt: now,
          durationMs: 1000,
          iteration: 25,
        }],
      }),
    );
    const fulfillEventPage = (route: Route, after: number) => {
      const events = allEvents.filter((event) => event.seq > after).slice(0, 200);
      return json(route, 200, {
        source: 'persisted',
        events,
        nextCursor: events.at(-1)?.seq ?? after,
        hasMore: after + events.length < allEvents.length,
      });
    };
    await page.route('**/api/agents/history-agent/events**', (route) => {
      const url = new URL(route.request().url());
      expect(url.searchParams.get('source')).toBe('persisted');
      const after = Number(url.searchParams.get('after') ?? 0);
      requestedCursors.push(after);
      if (after === 0 && !releaseHistory) {
        pendingFirstPages.push(route);
        return;
      }
      return fulfillEventPage(route, after);
    });
    const gateway = await stubGateway(page);

    await page.clock.install();
    await page.goto('/chat');

    await selectChatSession(page, 'sess-1');

    await expect.poll(() => gateway.subscribed() > 0 && pendingFirstPages.length > 0).toBe(true);
    gateway.event('agent.spawned', { workerId: 'history-agent', role: 'general', model: 'gemini-general' }, 'sess-1');
    gateway.event('agent.action', {
      agentId: 'history-agent', agentEvent: 'action',
      toolCalls: toolStarts.slice(-44).flatMap((event) => event.data.toolCalls),
    }, 'sess-1');
    const activity = (await openChatTool(page, 'Activity')).getByRole('region', { name: 'Agent activity' });
    await activity.locator('summary').filter({ hasText: 'general' }).click();
    await expect(activity.getByText('44 tool calls')).toBeVisible();

    releaseHistory = true;
    await Promise.all(pendingFirstPages.map((route) => fulfillEventPage(route, 0)));

    await expect(activity.getByText('53 tool calls')).toBeVisible();
    await expect(activity.getByText('25 model turns')).toBeVisible();
    await expect(activity.getByText('Stopped at turn limit')).toBeVisible();
    // Chat backfills one page per polling cycle; the first page already
    // contains all tool calls, so rendering them does not imply pagination finished.
    await page.clock.fastForward(10_000);
    await expect.poll(() => requestedCursors.slice(0, 2)).toEqual([0, 200]);
  });
});
