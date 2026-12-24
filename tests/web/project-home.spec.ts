import AxeBuilder from '@axe-core/playwright';
import type { Page } from '@playwright/test';
import { test, expect } from './fixtures/auth';
import { json } from './fixtures/api-stubs';
import { stubGateway } from './fixtures/gateway';
import { openProject, thread, threadList } from './fixtures/threads';

const all = [
  thread('Pay the invoice', 'needs_you', { activity: 'A pending request needs your answer.' }),
  thread('goal-1', 'review', { kind: 'goal', title: 'Release notes', activity: 'The last run finished. Its result is in the session.', finishedAt: '2026-12-20T09:30:00.000Z', sessions: [{ id: 'a', title: 'Draft' }, { id: 'b', title: 'Review' }] }),
  thread('Roof model', 'working', { activity: 'Measure the south side' }),
  thread('goal-2', 'working', { kind: 'goal', title: 'Import the map', queued: true, activity: 'Waiting: supervised concurrency limit' }),
  thread('Colours', 'paused', { activity: 'This session is paused.' }),
  thread('goal-3', 'idle', { kind: 'goal', title: 'Later idea', sessionId: null, sessions: [] }),
  thread('Old plan', 'done', { activity: 'This session is complete.' }),
];
const on = { enabled: true, supervisorSessionId: 'controller', modelName: 'Steady', autonomy: 'coordinate', revision: 4 };
const messages = [
  { id: 'm1', role: 'user', content: 'Prepare the release' },
  { id: 'm2', role: 'assistant', content: 'I started **two sessions**.' },
];

async function open(page: Page, { settings = on as object, threads = threadList(all) } = {}) {
  await stubGateway(page);
  await openProject(page);
  await page.route('**/api/companion/settings', route => json(route, 200, settings));
  await page.route('**/api/companion/threads?*', route => json(route, 200, threads));
  await page.route('**/api/sessions/controller/messages?*', route => json(route, 200, { messages }));
  await page.goto('/');
}
const fits = (page: Page) => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth);

test('a project opens on its conversation and its threads; the default workspace keeps its desktop', async ({ authenticatedPage: page }) => {
  await open(page);
  await expect(page.getByRole('heading', { name: 'Solar map', level: 1 })).toBeVisible();
  await expect(page.getByRole('tablist')).toHaveCount(0);
  await expect(page.getByRole('log', { name: 'Conversation with Companion' })).toContainText('I started two sessions.');
  const list = page.getByRole('region', { name: 'Threads' });
  await expect(list.getByRole('heading', { level: 3 })).toHaveText(['Needs you1', 'Ready for review1', 'Working2', 'Paused1', 'Idle1', 'Done1']);
  await expect(list.getByRole('region', { name: 'Working' }).getByRole('listitem').filter({ hasText: 'Import the map' })).toContainText('Queued');
  await expect(list.getByRole('link', { name: 'Roof model' })).toHaveAttribute('href', '/chat?session=session-Roof%20model');
  await expect(list.getByRole('link', { name: 'Later idea', exact: true })).toHaveAttribute('href', '/companion?goal=goal-3');
  // Done stays folded away until asked for.
  await expect(list.getByRole('link', { name: 'Old plan' })).toBeHidden();
  await list.locator('summary').press('Enter');
  await expect(list.getByRole('link', { name: 'Old plan' })).toBeVisible();
  // This is the start page: nothing to close it to.
  await expect(page.getByRole('button', { name: /^Close Project home/ })).toHaveCount(0);

  await page.evaluate(() => localStorage.setItem('octipus.activeWorkspace', 'ws-1'));
  await page.reload();
  await expect(page.getByRole('region', { name: 'Desktop', exact: true })).toBeVisible();
  await expect(page.getByRole('region', { name: 'Threads' })).toHaveCount(0);
  await page.getByRole('link', { name: 'Project home' }).click();
  await expect(page.getByRole('region', { name: 'Threads' })).toBeVisible();
});

test('a message goes to Companion and saving for later keeps the draft on failure', async ({ authenticatedPage: page }) => {
  await open(page);
  let reply!: () => void;
  const gate = new Promise<void>(resolve => { reply = resolve; });
  const sent: unknown[] = [];
  await page.route('**/api/chat', async route => { sent.push(route.request().postDataJSON()); await gate; return json(route, 200, { response: 'ok' }); });
  const box = page.getByRole('textbox', { name: 'Message Companion' });
  await box.fill('Look into slow search');
  await box.press('Shift+Enter');
  expect(sent).toHaveLength(0);
  await box.fill('Look into slow search');
  await box.press('Enter');
  const log = page.getByRole('log', { name: 'Conversation with Companion' });
  await expect(log).toContainText('Look into slow search');
  await expect(log).toContainText('Companion is working on a reply…');
  await expect(page.getByRole('button', { name: 'Waiting for reply…' })).toBeDisabled();
  expect(sent).toEqual([{ sessionId: 'controller', message: 'Look into slow search', outputMode: 'inline' }]);
  reply();
  await expect(box).toHaveValue('');

  let failing = true;
  const saved: { title: string }[] = [];
  await page.route('**/api/tasks', route => {
    if (failing) return json(route, 500, { error: 'Could not save it' });
    saved.push(route.request().postDataJSON());
    return json(route, 200, { id: 'todo' });
  });
  await box.fill('Buy more panels');
  await page.getByRole('button', { name: 'Save for later' }).click();
  await expect(page.getByRole('alert')).toHaveText('Could not save it');
  await expect(box).toHaveValue('Buy more panels');
  failing = false;
  await page.getByRole('button', { name: 'Save for later' }).click();
  await expect(page.getByText('Saved for later.')).toBeVisible();
  await expect(box).toHaveValue('');
  expect(saved[0].title).toBe('Buy more panels');
  expect(sent).toHaveLength(1);
});

test('a reviewed goal leaves its group and the keyboard stays in the list', async ({ authenticatedPage: page }) => {
  await open(page);
  let reviewed: unknown = null;
  await page.route('**/api/companion/threads?*', route => json(route, 200, threadList(reviewed ? all.map(t => t.id === 'goal-1' ? { ...t, group: 'idle' as const } : t) : all)));
  await page.route('**/api/companion/threads/goal-1/reviewed', route => { reviewed = route.request().postDataJSON(); return json(route, 200, { id: 'goal-1' }); });
  await page.getByRole('button', { name: 'Mark reviewed: Release notes' }).click();
  await expect(page.getByRole('region', { name: 'Ready for review' })).toHaveCount(0);
  await expect(page.getByText('“Release notes” is marked as reviewed.')).toBeVisible();
  await expect(page.getByRole('heading', { name: 'Threads' })).toBeFocused();
  // Exactly what the page showed: a run that ended meanwhile stays unreviewed.
  expect(reviewed).toEqual({ through: '2026-12-20T09:30:00.000Z' });
});

test('on a phone the conversation and the threads are two tabs', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await open(page);
  const companion = page.getByRole('tab', { name: 'Companion' });
  const threads = page.getByRole('tab', { name: 'Threads 1 need you' });
  await expect(companion).toHaveAttribute('aria-selected', 'true');
  await expect(page.getByRole('tabpanel', { name: 'Companion' })).toBeVisible();
  await expect(page.getByRole('region', { name: 'Threads' })).toBeHidden();
  await page.getByRole('textbox', { name: 'Message Companion' }).fill('Half a thought');
  await companion.focus();
  await page.keyboard.press('ArrowRight');
  await expect(threads).toBeFocused();
  await expect(threads).toHaveAttribute('aria-selected', 'true');
  await expect(page.getByRole('region', { name: 'Needs you' })).toBeVisible();
  await expect(page.getByRole('region', { name: 'Companion' })).toBeHidden();
  expect(await fits(page)).toBe(true);
  await page.keyboard.press('Home');
  await expect(page.getByRole('textbox', { name: 'Message Companion' })).toHaveValue('Half a thought');
  expect(await fits(page)).toBe(true);
});

test('with Companion off one card sets it up and the threads still work', async ({ authenticatedPage: page }) => {
  let settings: Record<string, unknown> = { ...on, enabled: false, supervisorSessionId: null, modelName: '', autonomy: 'observe', revision: 0, settingsId: null };
  let write: unknown;
  await open(page);
  await page.route('**/api/companion/settings', route => {
    if (route.request().method() === 'GET') return json(route, 200, settings);
    write = route.request().postDataJSON();
    settings = on;
    return json(route, 200, settings);
  });
  const model = (name: string, more = {}) => ({ name, modelId: name, provider: 'openai', supportsTools: true, isEnabled: true, ...more });
  await page.route('**/api/models', route => json(route, 200, { models: [model('Steady'), model('Vendor tool', { provider: 'cli' }), model('Switched off', { isEnabled: false })] }));
  await page.reload();
  const card = page.getByRole('form', { name: 'Let Companion coordinate' });
  await expect(card).toBeVisible();
  await expect(page.getByRole('link', { name: 'Roof model' })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Send to Companion' })).toHaveCount(0);
  await expect(page.getByRole('textbox', { name: 'Idea for later' })).toBeVisible();
  await expect(card.getByRole('button', { name: 'Coordinate' })).toBeDisabled();
  await expect(card.getByRole('option')).toHaveText(['Choose an API or local model', 'Steady']);
  await card.getByLabel('Companion model').selectOption('Steady');
  await card.getByRole('button', { name: 'Coordinate' }).click();
  await expect(page.getByRole('textbox', { name: 'Message Companion' })).toBeVisible();
  await expect(card).toHaveCount(0);
  expect(write).toMatchObject({ expectedRevision: 0, settings: { enabled: true, modelName: 'Steady', autonomy: 'coordinate' } });
  expect((write as { settings: object }).settings).not.toHaveProperty('revision');
});

test('loading, empty and failing lists say what they are', async ({ authenticatedPage: page }) => {
  let answer!: () => void;
  const gate = new Promise<void>(resolve => { answer = resolve; });
  let state: 'empty' | 'failing' | 'full' = 'empty';
  await open(page);
  await page.route('**/api/companion/threads?*', async route => {
    await gate;
    return state === 'failing' ? json(route, 503, { error: 'Database is away' }) : json(route, 200, threadList(state === 'full' ? all : []));
  });
  await page.reload();
  const list = page.getByRole('region', { name: 'Threads' });
  await expect(list.getByText('Loading your threads…')).toBeVisible();
  answer();
  await expect(list.getByText(/No threads yet/)).toBeVisible();
  state = 'failing';
  await page.reload();
  await expect(list.getByText('Your threads could not be loaded.')).toBeVisible();
  await expect(list.getByText('Database is away')).toBeVisible();
  await expect(list.getByText(/No threads yet/)).toHaveCount(0);
  state = 'full';
  await list.getByRole('button', { name: 'Retry' }).click();
  await expect(list.getByRole('link', { name: 'Roof model' })).toBeVisible();
});

test('a failed refresh keeps the list and says how old it is', async ({ authenticatedPage: page }) => {
  await page.clock.install();
  await open(page);
  const list = page.getByRole('region', { name: 'Threads' });
  await expect(list.getByRole('link', { name: 'Roof model' })).toBeVisible();
  await page.route('**/api/companion/threads?*', route => json(route, 503, { error: 'Disconnected' }));
  const failed = page.waitForResponse(response => response.url().includes('/companion/threads') && response.status() === 503);
  await page.clock.fastForward(30_000);
  await failed;
  await expect(list.getByText(/^This list is from .* and may be out of date\.$/)).toBeVisible();
  await expect(list.getByRole('link', { name: 'Roof model' })).toBeVisible();
});

test('a long list says how much it shows and leads to the rest', async ({ authenticatedPage: page }) => {
  await open(page);
  const asked: string[] = [];
  await page.route('**/api/companion/threads?*', route => {
    const limit = new URL(route.request().url()).searchParams.get('limit')!;
    asked.push(limit);
    return json(route, 200, threadList(limit === '200' ? all : all.slice(0, 3), { total: 320, limit: Number(limit), warnings: ['Plan unavailable for Roof model.'] }));
  });
  await page.reload();
  const list = page.getByRole('region', { name: 'Threads' });
  await expect(list.getByText('Showing 3 of 320')).toBeVisible();
  await expect(list.getByText('Plan unavailable for Roof model.')).toBeVisible();
  await list.getByRole('button', { name: 'Show more threads' }).click();
  await expect(list.getByText('Showing 7 of 320')).toBeVisible();
  await expect(list.getByRole('button', { name: 'Show more threads' })).toHaveCount(0);
  expect(asked.at(-1)).toBe('200');
  await expect(list.getByRole('link', { name: 'All goals' })).toHaveAttribute('href', '/companion');
  await list.getByRole('button', { name: 'View all sessions' }).click();
  await expect(page.getByRole('dialog', { name: 'Octipus launcher' })).toBeVisible();
});

for (const colorScheme of ['light', 'dark'] as const) {
  for (const [size, viewport] of [['desktop', { width: 1440, height: 1000 }], ['phone', { width: 390, height: 844 }]] as const) {
    test(`the project home is readable in ${colorScheme} on a ${size}`, async ({ authenticatedPage: page }) => {
      await page.setViewportSize(viewport);
      await page.emulateMedia({ colorScheme, reducedMotion: 'reduce' });
      await open(page);
      await expect(page.getByRole('log')).toContainText('I started two sessions.');
      for (const tab of size === 'phone' ? ['Companion', /^Threads/] : [null]) {
        if (tab) await page.getByRole('tab', { name: tab }).click();
        const audit = await new AxeBuilder({ page }).include('.project-home').analyze();
        expect(audit.violations, JSON.stringify(audit.violations.map(v => [v.id, v.nodes.map(n => n.html)]))).toEqual([]);
      }
    });
  }
}

test('the portrait follows the saved companion appearance', async ({ authenticatedPage: page }) => {
  await page.route('**/api/persona', route => json(route, 200, {
    id: 'octipus', presetId: 'octipus', name: 'Sparkle', pronouns: 'they/them', tone: 'playful',
    narration: 'minimal', signaturePhrases: [], userFacts: [], appearance: { form: 'ink', color: 'lavender' },
  }));
  await open(page);
  const portrait = page.getByRole('region', { name: 'Companion' }).locator('header img');
  await expect(portrait).toHaveAttribute('src', '/companions/ink-lavender.webp');
});
