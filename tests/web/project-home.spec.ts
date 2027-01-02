import AxeBuilder from '@axe-core/playwright';
import type { Page } from '@playwright/test';
import { test, expect } from './fixtures/auth';
import { json } from './fixtures/api-stubs';
import { stubGateway } from './fixtures/gateway';
import { openProject, thread, threadList } from './fixtures/threads';

const all = [
  thread('Pay the invoice', 'needs_you', { activity: 'A pending request needs your answer.' }),
  thread('goal-4', 'needs_you', { kind: 'goal', title: 'Choose a supplier', activity: 'Companion needs your decision.', sessionId: null }),
  thread('goal-1', 'review', { kind: 'goal', title: 'Release notes', activity: 'The last run finished. Its result is in the session.', finishedAt: '2026-12-20T09:30:00.000Z', sessions: [{ id: 'a', title: 'Draft' }, { id: 'b', title: 'Review' }] }),
  thread('Roof model', 'working', { activity: 'Measure the south side' }),
  thread('goal-2', 'working', { kind: 'goal', title: 'Import the map', queued: true, activity: 'Waiting: Companion already works on as many sessions as you allow at once' }),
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
  const gateway = await stubGateway(page);
  await openProject(page);
  await page.route('**/api/companion/settings', route => json(route, 200, settings));
  await page.route('**/api/companion/threads?*', route => json(route, 200, threads));
  await page.route('**/api/sessions/controller/messages?*', route => json(route, 200, { messages }));
  await page.goto('/');
  return gateway;
}
const fits = (page: Page) => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth);

test('a project opens on its conversation and its threads; the default workspace keeps its desktop', async ({ authenticatedPage: page }) => {
  await open(page);
  await expect(page.getByRole('heading', { name: 'Solar map', level: 1 })).toBeVisible();
  await expect(page.getByRole('tablist')).toHaveCount(0);
  await expect(page.getByRole('log', { name: 'Conversation with Companion' })).toContainText('I started two sessions.');
  const list = page.getByRole('region', { name: 'Threads' });
  await expect(list.getByRole('heading', { level: 3 })).toHaveText(['Needs you2', 'Ready for review1', 'Working2', 'Paused1', 'Idle1', 'Done1']);
  await expect(list.getByRole('region', { name: 'Working' }).getByRole('listitem').filter({ hasText: 'Import the map' })).toContainText('Queued');
  await expect(list.getByRole('link', { name: 'Roof model' })).toHaveAttribute('href', '/chat?session=session-Roof+model&workspace=ws-solar');
  await expect(list.getByRole('link', { name: 'Later idea', exact: true })).toHaveAttribute('href', '/companion?goal=goal-3&workspace=ws-solar');
  // Done stays folded away until asked for.
  await expect(list.getByRole('link', { name: 'Old plan' })).toBeHidden();
  await list.locator('summary').press('Enter');
  await expect(list.getByRole('link', { name: 'Old plan' })).toBeVisible();
  // A decision is made on the goal's page.
  await expect(list.getByRole('link', { name: 'Choose a supplier', exact: true })).toHaveAttribute('href', '/companion?goal=goal-4&workspace=ws-solar');
  // This is the start page: nothing to close it to.
  await expect(page.getByRole('button', { name: /^Close Project home/ })).toHaveCount(0);

  await page.evaluate(() => localStorage.setItem('octipus.activeWorkspace', 'ws-1'));
  await page.reload();
  await expect(page.getByRole('region', { name: 'Desktop', exact: true })).toBeVisible();
  await expect(page.getByRole('region', { name: 'Threads' })).toHaveCount(0);
  await page.getByRole('link', { name: 'Project home' }).click();
  await expect(page.getByRole('region', { name: 'Threads' })).toBeVisible();
});

const box = (page: Page) => page.getByRole('textbox', { name: 'Message Companion' });
const log = (page: Page) => page.getByRole('log', { name: 'Conversation with Companion' });
const sendButton = (page: Page) => page.getByRole('button', { name: 'Send to Companion' });
function held() {
  let release!: () => void;
  const gate = new Promise<void>(resolve => { release = resolve; });
  return { gate, release };
}
/** The stored conversation, which a test extends as the server would. */
async function conversation(page: Page) {
  const stored = [...messages];
  await page.route('**/api/sessions/controller/messages?*', route => json(route, 200, { messages: stored }));
  return (role: 'user' | 'assistant', content: string) => { stored.push({ id: `s${stored.length}`, role, content }); };
}

test('a message goes to Companion and leaves the box at once', async ({ authenticatedPage: page }) => {
  await open(page);
  const store = await conversation(page);
  const { gate, release } = held();
  const sent: unknown[] = [];
  const saved: { title: string }[] = [];
  await page.route('**/api/chat', async route => {
    sent.push(route.request().postDataJSON());
    await gate;
    store('user', 'Look into slow search'); store('assistant', 'On it.');
    return json(route, 200, { response: 'On it.' });
  });
  await page.route('**/api/tasks', route => { saved.push(route.request().postDataJSON()); return json(route, 200, { id: 'todo' }); });
  await box(page).fill('Look into slow search');
  await box(page).press('Shift+Enter');
  expect(sent).toHaveLength(0);
  await box(page).fill('Look into slow search');
  await box(page).press('Enter');
  await expect(box(page)).toHaveValue('');
  await expect(log(page)).toContainText('Look into slow search');
  await expect(log(page)).toContainText('Companion is working on a reply…');
  await expect(page.getByRole('button', { name: 'Waiting for reply…' })).toBeDisabled();
  // What was sent cannot be saved as well; the next thought can.
  await expect(page.getByRole('button', { name: 'Save for later' })).toBeDisabled();
  await box(page).fill('Buy more panels');
  await page.getByRole('button', { name: 'Save for later' }).click();
  await expect(page.getByText('Saved for later.')).toBeVisible();
  expect(saved.map(todo => todo.title)).toEqual(['Buy more panels']);
  await box(page).fill('A next thought');
  release();
  await expect(sendButton(page)).toBeEnabled();
  await expect(box(page)).toHaveValue('A next thought');
  await expect(log(page).getByText('Look into slow search')).toHaveCount(1);
  expect(sent).toEqual([{ sessionId: 'controller', message: 'Look into slow search', outputMode: 'inline', turnId: expect.any(String) }]);
});

test('a refused message comes back with the reason, in front of what was typed since', async ({ authenticatedPage: page }) => {
  await open(page);
  const { gate, release } = held();
  await page.route('**/api/chat', async route => { await gate; return json(route, 200, { response: 'This session used up its token budget.', outcome: 'failed' }); });
  await box(page).fill('Prepare the invoice');
  await sendButton(page).click();
  await box(page).fill('and the offer');
  release();
  await expect(page.getByRole('alert')).toHaveText('This session used up its token budget.');
  await expect(box(page)).toHaveValue('Prepare the invoice\nand the offer');
  await expect(log(page)).not.toContainText('Prepare the invoice');
});

test('a failed turn that is in the conversation is not shown twice', async ({ authenticatedPage: page }) => {
  await open(page);
  const store = await conversation(page);
  const reply = 'I encountered an error while processing your request: the model is away';
  const keys: string[] = [];
  await page.route('**/api/chat', route => {
    keys.push(route.request().headers()['idempotency-key']);
    store('user', 'Draw the map'); store('assistant', reply);
    return json(route, 200, { response: reply, outcome: 'failed' });
  });
  for (const round of [1, 2]) {
    await box(page).fill('Draw the map');
    await sendButton(page).click();
    await expect(log(page).getByText(reply)).toHaveCount(round);
    await expect(box(page)).toHaveValue('');
    await expect(page.getByRole('alert')).toHaveCount(0);
  }
  // It was answered, so asking again is a new request.
  expect(new Set(keys).size).toBe(2);
});

test('sending again after a lost connection asks for the same turn', async ({ authenticatedPage: page }) => {
  await open(page);
  const store = await conversation(page);
  const keys: (string | undefined)[] = [];
  let answer: 'lost' | 'error' | 'done' = 'lost';
  await page.route('**/api/chat', route => {
    keys.push(route.request().headers()['idempotency-key']);
    if (answer === 'lost') return route.abort('connectionreset');
    if (answer === 'error') return json(route, 502, { error: 'Bad gateway' });
    return json(route, 200, { response: 'ok' });
  });
  await box(page).fill('Order the inverter');
  await sendButton(page).click();
  await expect(page.getByRole('alert')).toContainText('The connection was lost');
  await expect(box(page)).toHaveValue('Order the inverter');
  answer = 'error';
  await sendButton(page).click();
  await expect.poll(() => keys.length).toBe(2);
  await expect(box(page)).toHaveValue('Order the inverter');
  // Another message has a key of its own and does not take this one's.
  answer = 'done';
  await box(page).fill('Something else');
  await sendButton(page).click();
  await expect(box(page)).toHaveValue('');
  await box(page).fill('Order the inverter');
  await sendButton(page).click();
  await expect.poll(() => keys.length).toBe(4);
  expect(keys[0]).toBeTruthy();
  expect([keys[1], keys[3]]).toEqual([keys[0], keys[0]]);
  expect(keys[2]).not.toBe(keys[0]);
  await expect(sendButton(page)).toBeVisible();

  // Lost again, but this time the answer turns up in the conversation: the
  // text leaves the box, and the same words are a new request.
  answer = 'lost';
  await box(page).fill('Order the inverter');
  await sendButton(page).click();
  await expect(page.getByRole('alert')).toBeVisible();
  store('user', 'Order the inverter'); store('assistant', 'Ordered.');
  await expect(log(page)).toContainText('Ordered.', { timeout: 20_000 });
  await expect(box(page)).toHaveValue('');
  await expect(page.getByRole('alert')).toHaveCount(0);
  answer = 'done';
  await box(page).fill('Order the inverter');
  await sendButton(page).click();
  await expect.poll(() => keys.length).toBe(6);
  expect(new Set([keys[0], keys[4], keys[5]]).size).toBe(3);
});

/** The floating dialog has the same conversation as the project home. */
const leave = async (page: Page) => {
  await page.keyboard.press('Control+k');
  await page.getByRole('searchbox', { name: 'Search destinations' }).fill('notifications');
  await page.keyboard.press('Enter');
  await expect(page).toHaveURL('/notifications');
};
const comeBack = (page: Page) => page.getByRole('link', { name: 'Project home' }).click();

test('a message whose connection is lost after leaving the page does not run twice', async ({ authenticatedPage: page }) => {
  await open(page);
  const store = await conversation(page);
  const keys: string[] = [];
  let { gate, release } = held();
  await page.route('**/api/chat', async route => {
    keys.push(route.request().headers()['idempotency-key']);
    await gate;
    return route.abort('connectionreset');
  });
  const lost = () => page.waitForEvent('requestfailed', request => request.url().endsWith('/api/chat'));
  const send = async (text: string) => {
    ({ gate, release } = held());
    const sent = keys.length;
    await box(page).fill(text);
    await sendButton(page).click();
    await expect.poll(() => keys.length).toBe(sent + 1);
  };

  // Not answered: the text is back, and goes out with the same key.
  await send('Pay the invoice');
  await leave(page);
  let failed = lost(); release(); await failed;
  await comeBack(page);
  await expect(box(page)).toHaveValue('Pay the invoice');
  await expect(page.getByRole('alert')).toContainText('does not run it twice');
  // With more in the box it is another message, so nothing is promised.
  await box(page).fill('Pay the invoice today');
  await expect(page.getByRole('alert')).toHaveText('The connection was lost. Companion may be working on it already.');
  await send('Pay the invoice');
  expect(keys[1]).toBe(keys[0]);

  // Answered meanwhile: neither the text nor the promise is still there.
  await leave(page);
  store('user', 'Pay the invoice'); store('assistant', 'It is paid.');
  failed = lost(); release(); await failed;
  await comeBack(page);
  await expect(log(page)).toContainText('It is paid.');
  await expect(box(page)).toHaveValue('');
  await expect(page.getByRole('alert')).toHaveCount(0);

  // Still under way when the user is back.
  await send('Order more panels');
  await leave(page);
  await comeBack(page);
  await expect(log(page)).toContainText('Order more panels');
  await expect(page.getByRole('button', { name: 'Waiting for reply…' })).toBeDisabled();
  release();
  await expect(box(page)).toHaveValue('Order more panels');
});

/** Sends a message whose turn runs on, and says who answers for it: this page, or a notification. */
async function underWay(page: Page) {
  await page.addInitScript(() => {
    const shown: string[] = [];
    class Recording { static permission = 'granted'; constructor(_title: string, options: NotificationOptions) { shown.push(options.body ?? ''); } close() {} }
    Object.defineProperty(window, 'Notification', { value: Recording, configurable: true });
    Object.assign(window, { __shown: shown });
    localStorage.setItem('octipus.companion.prefs', JSON.stringify({ notify: true }));
  });
  const gateway = await open(page);
  await expect.poll(() => gateway.subscribed()).toBe(1);
  await page.bringToFront();
  const { gate, release } = held();
  let turnId = '';
  await page.route('**/api/chat', async route => {
    turnId = route.request().postDataJSON().turnId;
    await gate;
    return json(route, 200, { response: 'The roof is fine.' });
  });
  await box(page).fill('Survey the roof');
  await sendButton(page).click();
  await expect.poll(() => turnId).not.toBe('');
  return {
    release, gateway,
    claimed: async () => (await page.evaluate(() => localStorage.getItem('octipus.companion.notified') ?? '')).includes(turnId),
    answer: () => gateway.event('chat.response', { response: { response: 'The roof is fine.' }, turnId }, 'controller'),
    shown: () => page.evaluate(() => (window as unknown as { __shown: string[] }).__shown),
  };
}

test('coming back to a message under way shows its answer without a notification as well', async ({ authenticatedPage: page }) => {
  const turn = await underWay(page);
  await expect.poll(turn.claimed).toBe(true);
  await leave(page);
  await expect.poll(turn.claimed).toBe(false);
  await comeBack(page);
  await expect(page.getByRole('button', { name: 'Waiting for reply…' })).toBeDisabled();
  await expect.poll(turn.claimed).toBe(true);
  turn.answer();
  // Events arrive in order: only the next one is notified.
  turn.gateway.event('chat.error', { error: 'Provider timed out' }, 'elsewhere');
  await expect.poll(turn.shown).toEqual(['Provider timed out']);
  turn.release();
});

test('on a phone, the conversation behind the other tab leaves its answer to the notification', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 390, height: 800 });
  const turn = await underWay(page);
  await expect.poll(turn.claimed).toBe(true);
  await page.getByRole('tab', { name: /Threads/ }).click();
  await expect.poll(turn.claimed).toBe(false);
  turn.answer();
  await expect.poll(turn.shown).toEqual(['The roof is fine.']);
  await page.getByRole('tab', { name: 'Companion' }).click();
  await expect.poll(turn.claimed).toBe(true);
  turn.release();
});

test('an old message with the same words does not count as the answer to a lost one', async ({ authenticatedPage: page }) => {
  await open(page);
  // The conversation is not loaded yet when the message goes out.
  const { gate, release } = held();
  await page.route('**/api/sessions/controller/messages?*', async route => { await gate; return json(route, 200, { messages }); });
  await page.route('**/api/chat', route => route.abort('connectionreset'));
  await page.reload();
  await box(page).fill('Prepare the release');
  await sendButton(page).click();
  await expect(page.getByRole('alert')).toContainText('The connection was lost');
  release();
  await expect(log(page)).toContainText('I started two sessions.');
  await expect(box(page)).toHaveValue('Prepare the release');
});

test('an idea for later is no unsent message to Companion', async ({ authenticatedPage: page }) => {
  await open(page, { settings: { ...on, enabled: false, dailyTokenBudget: 750_000, settingsId: null } });
  const idea = page.getByRole('textbox', { name: 'Idea for later' });
  await idea.fill('Paint the fence');
  await leave(page);
  await page.getByRole('button', { name: 'Open Octipus companion' }).click();
  const dialog = page.getByRole('dialog', { name: 'Octipus companion' });
  await expect(dialog.getByRole('textbox', { name: 'Message Companion' })).toHaveValue('');
  await dialog.getByRole('textbox', { name: 'Message Companion' }).fill('How is the roof?');
  await page.getByRole('button', { name: 'Close companion' }).click();
  await comeBack(page);
  await expect(idea).toHaveValue('Paint the fence');
});

test('a turn that still runs is waited for, not reported as an error', async ({ authenticatedPage: page }) => {
  await page.clock.install();
  await open(page);
  const store = await conversation(page);
  await page.route('**/api/chat', route => json(route, 409, { error: 'A request with this Idempotency-Key is still running; retry with the same key for its result', code: 'idempotency_in_progress' }));
  await box(page).fill('Survey the roof');
  await sendButton(page).click();
  await expect(log(page)).toContainText('Companion is still working on this message. Its reply will appear here.');
  await expect(log(page)).toContainText('Survey the roof');
  await expect(page.getByRole('alert')).toHaveCount(0);
  await expect(box(page)).toHaveValue('');
  store('user', 'Survey the roof'); store('assistant', 'The roof is fine.');
  await page.clock.fastForward(15_000);
  await expect(log(page)).toContainText('The roof is fine.');
  await expect(log(page).getByText('Survey the roof')).toHaveCount(1);
  await expect(log(page)).not.toContainText('still working');
});

test('a slow save holds the text and a failed one keeps it', async ({ authenticatedPage: page }) => {
  await open(page);
  const { gate, release } = held();
  let failing = true;
  await page.route('**/api/tasks', async route => {
    if (failing) return json(route, 500, { error: 'Could not save it' });
    await gate;
    return json(route, 200, { id: 'todo' });
  });
  const save = page.getByRole('button', { name: 'Save for later' });
  await box(page).fill('Buy more panels');
  await save.click();
  await expect(page.getByRole('alert')).toHaveText('Could not save it');
  await expect(box(page)).toHaveValue('Buy more panels');
  failing = false;
  await save.click();
  await expect(box(page)).toBeDisabled();
  await expect(save).toBeDisabled();
  await expect(sendButton(page)).toBeDisabled();
  release();
  await expect(page.getByText('Saved for later.')).toBeVisible();
  await expect(box(page)).toBeEnabled();
  await expect(box(page)).toHaveValue('');
});

test('a message under way stays with the workspace it was sent in', async ({ authenticatedPage: page }) => {
  await open(page);
  const { gate, release } = held();
  const reads: (string | undefined)[] = [];
  const sent: (string | undefined)[] = [];
  page.on('request', request => {
    if (request.url().includes('/api/sessions/controller/messages')) reads.push(request.headers()['x-octipus-workspace']);
  });
  await page.route('**/api/chat', async route => {
    sent.push(route.request().headers()['x-octipus-workspace']);
    await gate;
    return json(route, 200, { response: 'No budget.', outcome: 'failed' });
  });
  await box(page).fill('Only for the solar map');
  await sendButton(page).click();
  await expect.poll(() => sent.length).toBe(1);
  await page.route('**/api/companion/settings', route => json(route, 200, { ...on, supervisorSessionId: route.request().headers()['x-octipus-workspace'] === 'ws-solar' ? 'controller' : 'other' }));
  await page.route('**/api/sessions/other/messages?*', route => json(route, 200, { messages: [] }));
  await page.getByRole('button', { name: /Switch workspace/ }).click();
  await page.getByText('Garden', { exact: true }).click();
  await expect(page.getByRole('heading', { name: 'Garden', level: 1 })).toBeVisible();
  const before = reads.length;
  release();
  await expect(sendButton(page)).toBeVisible();
  await page.waitForTimeout(300);
  await expect(box(page)).toHaveValue('');
  await expect(page.getByRole('alert')).toHaveCount(0);
  await expect(log(page)).not.toContainText('Only for the solar map');
  expect(sent).toEqual(['ws-solar']);
  expect(reads).toHaveLength(before);
  // It was not answered, so the text waits where it was written.
  await page.getByRole('button', { name: /Switch workspace/ }).click();
  await page.getByRole('dialog', { name: 'Workspaces' }).getByText('Solar map', { exact: true }).click();
  await expect(box(page)).toHaveValue('Only for the solar map');
  await expect(page.getByRole('alert')).toContainText('No budget.');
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
  const threads = page.getByRole('tab', { name: 'Threads 2 need you' });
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

test('on a phone the conversation comes back where the reader left it', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.clock.install();
  await open(page);
  const long = Array.from({ length: 24 }, (_, n) => ({ id: `l${n}`, role: n % 2 ? 'assistant' : 'user', content: `Message ${n}` }));
  await page.route('**/api/sessions/controller/messages?*', route => json(route, 200, { messages: long }));
  await page.reload();
  await expect(log(page)).toContainText('Message 23');
  const place = () => log(page).evaluate(el => ({ top: Math.round(el.scrollTop), rest: Math.round(el.scrollHeight - el.clientHeight - el.scrollTop) }));
  // Something new comes in while the other tab is open.
  const roundTrip = async () => { await page.getByRole('tab', { name: /^Threads/ }).click(); await expect(page.locator('.project-log')).toBeHidden(); long.push({ id: `l${long.length}`, role: 'assistant', content: `Message ${long.length}` }); await page.clock.fastForward(15_000); await expect(page.locator('.project-log')).toContainText(`Message ${long.length - 1}`); await page.getByRole('tab', { name: 'Companion' }).click(); };
  await expect.poll(async () => (await place()).rest).toBeLessThan(2);
  await roundTrip();
  await expect.poll(async () => (await place()).rest).toBeLessThan(2);
  await log(page).evaluate(el => { el.scrollTop = 40; });
  await expect.poll(async () => (await place()).top).toBe(40);
  await page.clock.runFor(100);
  await roundTrip();
  await expect.poll(async () => (await place()).top).toBe(40);
});

test('with Companion off one card sets it up and the threads still work', async ({ authenticatedPage: page }) => {
  let settings: Record<string, unknown> = { ...on, enabled: false, supervisorSessionId: null, modelName: '', autonomy: 'observe', dailyTokenBudget: 750_000, revision: 0, settingsId: null };
  let write: unknown;
  await open(page);
  await page.route('**/api/companion/settings', route => {
    if (route.request().method() === 'GET') return json(route, 200, settings);
    write = route.request().postDataJSON();
    settings = on;
    return json(route, 200, settings);
  });
  const model = (name: string, more = {}) => ({ name, modelId: name, provider: 'openai', supportsTools: true, isEnabled: true, ...more });
  // A CLI qualifies only when it runs with Octipus tools only (Muse Code), not one with its own tools.
  await page.route('**/api/models', route => json(route, 200, { models: [model('Steady'), model('Vendor tool', { provider: 'cli' }), model('Muse', { provider: 'cli', modelId: 'cli/muse', supportsTools: false }), model('Switched off', { isEnabled: false })] }));
  await page.reload();
  const card = page.getByRole('form', { name: 'Let Companion coordinate' });
  await expect(card).toBeVisible();
  await expect(page.getByRole('link', { name: 'Roof model' })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Send to Companion' })).toHaveCount(0);
  await page.getByRole('textbox', { name: 'Idea for later' }).fill('Paint the fence');
  await expect(card.getByRole('button', { name: 'Coordinate' })).toBeDisabled();
  await expect(card.getByRole('option')).toHaveText(['Choose a model', 'Steady', 'Muse · CLI, Octipus tools only']);
  await expect(card).toContainText('also checks in the background, within its limit of 750,000 tokens a day');
  await card.getByLabel('Companion model').selectOption('Steady');
  await card.getByRole('button', { name: 'Coordinate' }).click();
  // What was in the box is still there, under its new name.
  await expect(box(page)).toHaveValue('Paint the fence');
  await expect(card).toHaveCount(0);
  expect(write).toMatchObject({ expectedRevision: 0, settings: { enabled: true, modelName: 'Steady', autonomy: 'coordinate' } });
  expect((write as { settings: object }).settings).not.toHaveProperty('revision');
});

test('the setup card keeps a saved permission to repair', async ({ authenticatedPage: page }) => {
  let write: unknown;
  await open(page);
  await page.route('**/api/models', route => json(route, 200, { models: [{ name: 'Steady', modelId: 'steady', provider: 'openai', supportsTools: true, isEnabled: true }] }));
  await page.route('**/api/companion/settings', route => {
    if (route.request().method() === 'PUT') write = route.request().postDataJSON();
    return json(route, 200, { ...on, enabled: false, autonomy: 'repair', dailyTokenBudget: 2_000_000 });
  });
  await page.reload();
  const card = page.getByRole('form', { name: 'Let Companion coordinate' });
  await expect(card).toContainText('It may also repair, as you allowed before.');
  await card.getByRole('button', { name: 'Coordinate and repair' }).click();
  await expect.poll(() => write).toMatchObject({ settings: { enabled: true, autonomy: 'repair' } });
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

test('without a connection the list says that it may be out of date', async ({ authenticatedPage: page }) => {
  await page.clock.install();
  await open(page);
  const list = page.getByRole('region', { name: 'Threads' });
  await expect(list.getByRole('link', { name: 'Roof model' })).toBeVisible();
  const note = list.getByText(/^This list is from .* and may be out of date\.$/);
  await expect(note).toHaveCount(0);
  await page.context().setOffline(true);
  await expect.poll(() => page.evaluate(() => navigator.onLine)).toBe(false);
  await page.clock.fastForward(30_000);
  await expect(note).toBeVisible();
  await page.context().setOffline(false);
  await expect(note).toHaveCount(0);
});

test('a refresh that hangs makes the list old', async ({ authenticatedPage: page }) => {
  await page.clock.install();
  await open(page);
  const list = page.getByRole('region', { name: 'Threads' });
  await expect(list.getByRole('link', { name: 'Roof model' })).toBeVisible();
  await page.route('**/api/companion/threads?*', () => new Promise(() => {}));
  await page.clock.fastForward(60_000);
  const note = list.getByText(/may be out of date/);
  await expect(note).toHaveCount(0);
  await page.clock.fastForward(45_000);
  await expect(note).toBeVisible();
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
  await expect(list.getByText('Showing 8 of 320')).toBeVisible();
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

test('the portrait follows the device character even with a custom Persona', async ({ authenticatedPage: page }) => {
  await page.route('**/api/persona', route => json(route, 200, {
    id: 'octipus', presetId: 'octipus', name: 'Sparkle', pronouns: 'they/them', tone: 'playful',
    narration: 'minimal', signaturePhrases: [], userFacts: [], appearance: { form: 'ink', color: 'lavender' },
  }));
  await open(page);
  const portrait = page.getByRole('region', { name: 'Companion' }).locator('header img');
  await expect(portrait).toHaveAttribute('data-character', 'pebble');
});

test('project Companion opens an allowed settings destination without dispatching a turn', async ({ authenticatedPage: page }) => {
  await open(page);
  await box(page).fill('show me my vault');
  await sendButton(page).click();
  await expect(page).toHaveURL(/\/secrets/);
});
