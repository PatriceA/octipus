import AxeBuilder from '@axe-core/playwright';
import type { Page } from '@playwright/test';
import type { CompanionThread } from '../../src/shared/companion-threads';
import { test, expect } from './fixtures/auth';
import { json } from './fixtures/api-stubs';
import { stubGateway } from './fixtures/gateway';
import { openProject, thread, threadList } from './fixtures/threads';

const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
const light = (id: string, group: CompanionThread['group'], more: Partial<CompanionThread> = {}) => thread(id, group, { kind: 'thread', ...more });
const FINISHED = '2026-12-20T09:30:00.000Z';
const STILL = 'This thread still has work that is queued, running or waiting for your answer; let it end or cancel the thread';
const seen = [
  light('login', 'review', { title: 'Fix the login', activity: 'The last run finished. Its result is in the session.', finishedAt: FINISHED }),
  light('search', 'working', { title: 'Look into slow search', activity: 'Reading the query plan' }),
  light('docs', 'working', { title: 'Update the docs', queued: true, activity: 'Waiting: Companion already works on as many sessions as you allow at once' }),
  light('logo', 'idle', { title: 'Draw a logo', sessionId: null }),
  light('old', 'done', { title: 'Old thread', activity: 'You marked this thread done.', sessionId: null }),
  thread('goal-1', 'idle', { kind: 'goal', title: 'Release' }),
  thread('Roof model', 'idle'),
];

type Post = { path: string; body: Record<string, unknown>; workspace?: string };
/** The project home with a list the test may change; every write to a thread lands in `posts`. */
async function open(page: Page, answer: (post: Post) => { status: number; body: unknown } | 'lost' | Promise<{ status: number; body: unknown }>, start = seen) {
  await stubGateway(page);
  await openProject(page);
  const posts: Post[] = [];
  const state = { threads: [...start], reads: 0 };
  // Supervision is off in every test here: the owner's own threads do not need it.
  await page.route('**/api/companion/settings', route => json(route, 200, { enabled: false, supervisorSessionId: null, modelName: '', autonomy: 'observe', dailyTokenBudget: 750_000, revision: 0, settingsId: null }));
  await page.route('**/api/companion/threads?*', route => {
    state.reads++;
    return json(route, 200, threadList(route.request().headers()['x-octipus-workspace'] === 'ws-garden' ? [] : state.threads));
  });
  const write = async (route: Parameters<Parameters<Page['route']>[1]>[0]) => {
    const post = { path: new URL(route.request().url()).pathname.replace('/api/companion/threads', ''), body: route.request().postDataJSON(), workspace: route.request().headers()['x-octipus-workspace'] };
    posts.push(post);
    const reply = await answer(post);
    return reply === 'lost' ? route.abort('connectionreset') : json(route, reply.status, reply.body);
  };
  await page.route('**/api/companion/threads', write);
  await page.route('**/api/companion/threads/*/*', write);
  await page.goto('/');
  return { posts, state };
}
const list = (page: Page) => page.getByRole('region', { name: 'Threads' });
const newThread = (page: Page) => page.getByRole('button', { name: 'New thread' });
const request = (page: Page) => page.getByRole('textbox', { name: 'What should be done?' });
const start = (page: Page) => page.getByRole('button', { name: 'Start thread' });
const menu = async (page: Page, title: string) => {
  await page.getByRole('button', { name: `More actions: ${title}` }).click();
  return page.getByRole('menu', { name: `Actions: ${title}` });
};
const started = ({ body }: Post) => ({ status: 200, body: { id: 'new', sessionId: 'session-new', actionId: 'a', title: body.title, state: 'active', revision: 1 } });
function held() {
  let release!: () => void;
  const gate = new Promise<void>(resolve => { release = resolve; });
  return { gate, release };
}

test('a new thread starts from one text, by keyboard and with Companion off', async ({ authenticatedPage: page }) => {
  // An install at home may have no HTTPS, and then no `crypto.randomUUID`.
  await page.addInitScript(() => { Reflect.deleteProperty(Crypto.prototype, 'randomUUID'); });
  const { posts, state } = await open(page, post => {
    state.threads.unshift(light('new', 'working', { title: 'Tidy the garden 🌱', queued: true, activity: 'Waiting: Companion already works on as many sessions as you allow at once' }));
    return started(post);
  });
  await expect(page.getByRole('form', { name: 'Let Companion coordinate' })).toBeVisible();
  await newThread(page).focus();
  await page.keyboard.press('Enter');
  await expect(request(page)).toBeFocused();
  await expect(start(page)).toBeDisabled();
  await page.keyboard.type('Tidy the garden 🌱\nand water it');
  await expect(page.getByRole('textbox', { name: 'Title (optional)' })).toHaveAttribute('placeholder', 'Tidy the garden 🌱');
  await start(page).press('Enter');
  await expect(page.getByText('“Tidy the garden 🌱” is started.')).toBeVisible();
  await expect(page.getByRole('link', { name: 'Open it' })).toHaveAttribute('href', '/chat?session=session-new&workspace=ws-solar');
  await expect(list(page).getByRole('link', { name: 'Tidy the garden 🌱', exact: true })).toHaveAttribute('href', '/chat?session=session-new&workspace=ws-solar');
  await expect(request(page)).toHaveCount(0);
  await expect(newThread(page)).toBeFocused();
  expect(posts).toEqual([{ path: '', workspace: 'ws-solar', body: { title: 'Tidy the garden 🌱', request: 'Tidy the garden 🌱\nand water it', projectPath: null, requestKey: expect.stringMatching(UUID) } }]);

  // Started: the same words are another thread, here under a title of its own.
  await newThread(page).click();
  await expect(request(page)).toHaveValue('');
  await request(page).fill('Tidy the garden 🌱\nand water it');
  await page.getByRole('textbox', { name: 'Title (optional)' }).fill('  Garden  ');
  await start(page).click();
  await expect.poll(() => posts.length).toBe(2);
  expect(posts[1]!.body.title).toBe('Garden');
  expect(posts[1]!.body.requestKey).not.toBe(posts[0]!.body.requestKey);
});

test('the cursor does not jump back while the title is typed', async ({ authenticatedPage: page }) => {
  await open(page, started);
  // A busy browser paints late: the form is there, and used, before its next frame.
  await page.evaluate(() => {
    const paint = window.requestAnimationFrame.bind(window);
    window.requestAnimationFrame = callback => window.setTimeout(() => paint(callback), 1_000);
  });
  await newThread(page).click();
  const title = page.getByRole('textbox', { name: 'Title (optional)' });
  await title.focus();
  await page.waitForTimeout(1_500);
  await expect(title).toBeFocused();
});

test('a double click starts one thread', async ({ authenticatedPage: page }) => {
  const { gate, release } = held();
  const { posts } = await open(page, async post => { await gate; return started(post); });
  await newThread(page).click();
  await request(page).fill('Paint the fence');
  await start(page).dblclick();
  await expect(page.getByRole('button', { name: 'Starting…' })).toBeDisabled();
  // Nor does the form take Enter in the title meanwhile.
  await page.getByRole('textbox', { name: 'Title (optional)' }).press('Enter');
  release();
  await expect(page.getByText('“Paint the fence” is started.')).toBeVisible();
  expect(posts).toHaveLength(1);
});

test('a retry has the same key, a changed text a new one', async ({ authenticatedPage: page }) => {
  let reply: 'lost' | 'refused' | 'done' = 'lost';
  const { posts } = await open(page, post => reply === 'lost' ? 'lost' : reply === 'refused' ? { status: 500, body: { error: 'Companion request could not be completed' } } : started(post));
  await newThread(page).click();
  await request(page).fill('Paint the fence');
  await start(page).click();
  await expect(page.getByRole('alert')).toContainText('does not start it twice');
  await expect(request(page)).toHaveValue('Paint the fence');
  await expect(request(page)).toBeFocused();
  reply = 'refused';
  await start(page).click();
  await expect(page.getByRole('alert')).toHaveText('Companion request could not be completed');
  await request(page).fill('Paint the shed');
  await expect(page.getByRole('alert')).toHaveCount(0);
  await start(page).click();
  await expect.poll(() => posts.length).toBe(3);
  await expect(page.getByRole('alert')).toBeVisible();
  // Leaving the page forgets neither the text nor the keys.
  await page.getByRole('link', { name: 'To-dos', exact: true }).last().click();
  await expect(page).toHaveURL(/\/tasks/);
  await page.goBack();
  await expect(request(page)).toHaveValue('Paint the shed');
  // Back to the first text: that thread may exist already.
  reply = 'done';
  await request(page).fill('Paint the fence');
  await start(page).click();
  await expect(page.getByText('“Paint the fence” is started.')).toBeVisible();
  const keys = posts.map(post => post.body.requestKey);
  expect([keys[1], keys[3]]).toEqual([keys[0], keys[0]]);
  expect(keys[2]).not.toBe(keys[0]);
});

test('a retry of a thread that has ended since starts a new one', async ({ authenticatedPage: page }) => {
  let lost = true;
  const { posts } = await open(page, post => {
    if (lost) return 'lost';
    const { status, body } = started(post);
    return { status, body: post.body.requestKey === posts[0]!.body.requestKey ? { ...body, id: 'old', sessionId: 'session-old', state: 'cancelled', revision: 2 } : body };
  });
  await newThread(page).click();
  await request(page).fill('Paint the fence');
  await start(page).click();
  await expect(page.getByRole('alert')).toBeVisible();
  lost = false;
  await start(page).click();
  await expect(page.getByRole('link', { name: 'Open it' })).toHaveAttribute('href', '/chat?session=session-new&workspace=ws-solar');
  const keys = posts.map(post => post.body.requestKey);
  expect(keys).toHaveLength(3);
  expect(keys[1]).toBe(keys[0]);
  expect(keys[2]).not.toBe(keys[0]);
});

test('a refused key is not sent again', async ({ authenticatedPage: page }) => {
  let refuse = true;
  const { posts } = await open(page, post => refuse ? { status: 409, body: { error: 'The session of this thread was deleted; start a new thread', code: 'conflict' } } : started(post));
  await newThread(page).click();
  await request(page).fill('Paint the fence');
  await start(page).click();
  await expect(page.getByRole('alert')).toHaveText('The session of this thread was deleted; start a new thread');
  refuse = false;
  await start(page).click();
  await expect(page.getByText('“Paint the fence” is started.')).toBeVisible();
  expect(posts[1]!.body.requestKey).not.toBe(posts[0]!.body.requestKey);
});

test('a start that fails behind a closed form opens it again', async ({ authenticatedPage: page }) => {
  let { gate, release } = held();
  await open(page, async () => { await gate; return { status: 500, body: { error: 'No room' } }; });
  await newThread(page).click();
  await request(page).fill('Paint the fence');
  await start(page).click();
  await page.getByRole('button', { name: 'Close', exact: true }).click();
  await expect(request(page)).toHaveCount(0);
  release();
  await expect(page.getByRole('alert')).toHaveText('No room');
  await expect(request(page)).toHaveValue('Paint the fence');
  await expect(request(page)).toBeFocused();
  // Somebody typing elsewhere keeps the keyboard.
  ({ gate, release } = held());
  await start(page).click();
  await page.getByRole('button', { name: 'Close', exact: true }).click();
  const idea = page.getByRole('textbox', { name: 'Idea for later' });
  await idea.fill('Buy');
  release();
  await expect(page.getByRole('alert')).toHaveText('No room');
  await page.keyboard.type(' paint');
  await expect(idea).toHaveValue('Buy paint');
});

test('a change whose answer is lost may have been done', async ({ authenticatedPage: page }) => {
  const { state } = await open(page, () => { state.threads = state.threads.map(item => item.id === 'login' ? { ...item, group: 'done', sessionId: null } : item); return 'lost'; });
  await (await menu(page, 'Fix the login')).getByRole('menuitem', { name: 'Mark as done' }).click();
  await expect(list(page).getByRole('alert')).toHaveText('The connection was lost, so this may have been done. The list shows how the thread is now.');
  await expect(page.getByRole('region', { name: 'Ready for review' })).toHaveCount(0);
});

test('Escape closes the form and keeps the text', async ({ authenticatedPage: page }) => {
  await open(page, started);
  await newThread(page).click();
  await request(page).fill('Half a thought');
  await page.keyboard.press('Escape');
  await expect(request(page)).toHaveCount(0);
  await expect(newThread(page)).toBeFocused();
  await newThread(page).click();
  await expect(request(page)).toHaveValue('Half a thought');
});

test('only open light threads have actions, and a queued one says what it waits for', async ({ authenticatedPage: page }) => {
  await open(page, started);
  await expect(list(page).getByRole('button', { name: /^More actions/ })).toHaveCount(4);
  for (const title of ['Release', 'Roof model', 'Old thread']) await expect(list(page).getByRole('button', { name: `More actions: ${title}`, includeHidden: true })).toHaveCount(0);
  const queued = list(page).getByRole('listitem').filter({ hasText: 'Update the docs' });
  await expect(queued).toContainText('Queued');
  await expect(queued).toContainText('Waiting: Companion already works on as many sessions as you allow at once');
  await expect(list(page).getByRole('link', { name: 'Thread details: Fix the login' })).toHaveAttribute('href', '/companion?goal=login&workspace=ws-solar');

  // The menu works from the keyboard. What is still working cannot be done.
  const button = page.getByRole('button', { name: 'More actions: Look into slow search' });
  await button.press('Enter');
  const items = page.getByRole('menuitem');
  await expect(items).toHaveText(['Turn into a goal…', 'Cancel thread…']);
  await expect(items.first()).toBeFocused();
  await page.keyboard.press('ArrowDown');
  await expect(items.last()).toBeFocused();
  await page.keyboard.press('ArrowDown');
  await expect(items.first()).toBeFocused();
  await page.keyboard.press('Escape');
  await expect(items).toHaveCount(0);
  await expect(button).toBeFocused();
  await button.click();
  await page.getByRole('heading', { name: 'Threads' }).click();
  await expect(items).toHaveCount(0);
});

test('a thread is done up to the run the owner saw', async ({ authenticatedPage: page }) => {
  const { posts, state } = await open(page, () => {
    state.threads = state.threads.map(item => item.id === 'login' ? { ...item, group: 'done' } : item);
    return { status: 200, body: { id: 'login', kind: 'thread', title: 'Fix the login', state: 'completed', revision: 2 } };
  });
  await (await menu(page, 'Fix the login')).getByRole('menuitem', { name: 'Mark as done' }).click();
  await expect(page.getByText('“Fix the login” is done.')).toBeVisible();
  await expect(page.getByRole('region', { name: 'Ready for review' })).toHaveCount(0);
  await expect(page.getByRole('heading', { name: 'Threads' })).toBeFocused();
  expect(posts).toMatchObject([{ path: '/login/done', body: { through: FINISHED } }]);
  // One that never ran has nothing to go by.
  await (await menu(page, 'Draw a logo')).getByRole('menuitem', { name: 'Mark as done' }).click();
  await expect.poll(() => posts[1]).toMatchObject({ path: '/logo/done', body: { through: null } });
});

test('a light thread can be marked as reviewed like a goal', async ({ authenticatedPage: page }) => {
  const { posts } = await open(page, () => ({ status: 200, body: { id: 'login' } }));
  await page.getByRole('button', { name: 'Mark reviewed: Fix the login' }).click();
  await expect(page.getByText('“Fix the login” is marked as reviewed.')).toBeVisible();
  expect(posts).toMatchObject([{ path: '/login/reviewed', body: { through: FINISHED } }]);
});

test('cancelling asks first when the thread is working', async ({ authenticatedPage: page }) => {
  const { posts, state } = await open(page, ({ path }) => {
    state.threads = state.threads.filter(item => !path.startsWith(`/${item.id}/`));
    return { status: 200, body: {} };
  });
  await (await menu(page, 'Look into slow search')).getByRole('menuitem', { name: 'Cancel thread…' }).click();
  const dialog = page.getByRole('dialog', { name: 'Cancel this thread?' });
  await expect(dialog).toContainText('“Look into slow search” stops working at once');
  await dialog.getByRole('button', { name: 'Keep it' }).click();
  await expect(dialog).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'More actions: Look into slow search' })).toBeFocused();
  expect(posts).toHaveLength(0);
  await (await menu(page, 'Look into slow search')).getByRole('menuitem', { name: 'Cancel thread…' }).click();
  await dialog.getByRole('button', { name: 'Cancel thread' }).click();
  await expect(page.getByText('“Look into slow search” is cancelled.')).toBeVisible();
  await expect(page.getByRole('heading', { name: 'Threads' })).toBeFocused();
  // Nothing runs in an idle one.
  await (await menu(page, 'Draw a logo')).getByRole('menuitem', { name: 'Cancel thread' }).click();
  await expect(page.getByText('“Draw a logo” is cancelled.')).toBeVisible();
  expect(posts).toMatchObject([{ path: '/search/cancel', body: {} }, { path: '/logo/cancel', body: {} }]);
});

test('a thread becomes a goal with an outcome and criteria', async ({ authenticatedPage: page }) => {
  let refuse = true;
  const { posts, state } = await open(page, () => {
    if (refuse) return { status: 409, body: { error: 'This thread has ended', code: 'conflict' } };
    state.threads = state.threads.map(item => item.id === 'login' ? { ...item, kind: 'goal' } : item);
    return { status: 200, body: {} };
  });
  await (await menu(page, 'Fix the login')).getByRole('menuitem', { name: 'Turn into a goal…' }).click();
  const dialog = page.getByRole('dialog', { name: 'Turn into a goal' });
  const save = dialog.getByRole('button', { name: 'Turn into a goal' });
  await expect(dialog.getByLabel('Desired outcome')).toBeFocused();
  await expect(save).toBeDisabled();
  await dialog.getByLabel('Desired outcome').fill(' Everyone can sign in ');
  await dialog.getByLabel('How to tell it is done').fill('Tests pass\n\n  Checked on a phone ');
  const reads = state.reads;
  await save.click();
  // Refused: the reason is here, the text stays, and the list behind it is fresh.
  await expect(dialog.getByRole('alert')).toHaveText('This thread has ended');
  await expect(dialog.getByLabel('Desired outcome')).toBeFocused();
  await expect(dialog.getByLabel('Desired outcome')).toHaveValue(' Everyone can sign in ');
  await expect.poll(() => state.reads).toBeGreaterThan(reads);
  refuse = false;
  await save.click();
  await expect(dialog).toHaveCount(0);
  await expect(page.getByRole('heading', { name: 'Threads' })).toBeFocused();
  await expect(page.getByText('“Fix the login” is a goal now.')).toBeVisible();
  await expect(page.getByRole('button', { name: 'More actions: Fix the login' })).toHaveCount(0);
  expect(posts[1]).toMatchObject({ path: '/login/promote', body: { outcome: 'Everyone can sign in', acceptanceCriteria: ['Tests pass', 'Checked on a phone'] } });
});

test('a conflict shows the reason and what the thread does now', async ({ authenticatedPage: page }) => {
  const { state } = await open(page, () => {
    state.threads = state.threads.map(item => item.id === 'login' ? { ...item, group: 'working', activity: 'Checking the tests again' } : item);
    return { status: 409, body: { error: STILL, code: 'conflict' } };
  });
  await (await menu(page, 'Fix the login')).getByRole('menuitem', { name: 'Mark as done' }).click();
  await expect(list(page).getByRole('alert')).toHaveText(STILL);
  await expect(page.getByRole('region', { name: 'Working' })).toContainText('Checking the tests again');
  await expect(page.getByText('is done.')).toHaveCount(0);
});

test('a thread under way stays with the workspace it was started in', async ({ authenticatedPage: page }) => {
  let { gate, release } = held();
  let fail = true;
  const { posts } = await open(page, async post => { await gate; return fail ? { status: 500, body: { error: 'No room' } } : started(post); });
  const go = async (name: string) => {
    await page.getByRole('button', { name: /Switch workspace/ }).click();
    await page.getByRole('dialog', { name: 'Workspaces' }).getByText(name, { exact: true }).click();
    await expect(page.getByRole('heading', { name, level: 1 })).toBeVisible();
  };
  await newThread(page).click();
  await request(page).fill('Only for the solar map');
  await start(page).click();
  await expect.poll(() => posts.length).toBe(1);
  await go('Garden');
  await expect(request(page)).toHaveCount(0);
  let answered = page.waitForResponse(response => response.url().endsWith('/api/companion/threads'));
  release();
  await answered;
  await expect(list(page)).toContainText('No threads yet');
  await expect(page.getByRole('alert')).toHaveCount(0);
  await newThread(page).click();
  await expect(request(page)).toHaveValue('');
  await page.keyboard.press('Escape');
  // It did not start, so the text waits where it was written.
  await go('Solar map');
  await expect(request(page)).toHaveValue('Only for the solar map');
  await expect(page.getByRole('alert')).toHaveText('No room');

  ({ gate, release } = held());
  fail = false;
  await start(page).click();
  await expect.poll(() => posts.length).toBe(2);
  await go('Garden');
  answered = page.waitForResponse(response => response.url().endsWith('/api/companion/threads'));
  release();
  await answered;
  await expect(page.getByText('is started.')).toHaveCount(0);
  await expect(list(page).getByRole('link', { name: 'Only for the solar map' })).toHaveCount(0);
  await go('Solar map');
  await expect(list(page).getByRole('link', { name: 'Fix the login', exact: true })).toBeVisible();
  await expect(request(page)).toHaveCount(0);
  expect(posts.map(post => post.workspace)).toEqual(['ws-solar', 'ws-solar']);
  expect(posts[1]!.body.requestKey).toBe(posts[0]!.body.requestKey);
});

for (const [size, viewport] of [['desktop', { width: 1440, height: 1000 }], ['phone', { width: 390, height: 844 }], ['small phone', { width: 320, height: 640 }]] as const) {
  test(`the form, the menu and the dialogs fit a ${size}`, async ({ authenticatedPage: page }) => {
    await page.setViewportSize(viewport);
    await page.emulateMedia({ reducedMotion: 'reduce' });
    await open(page, started);
    if (size !== 'desktop') await page.getByRole('tab', { name: /^Threads/ }).click();
    const check = async (part: string) => {
      expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
      const audit = await new AxeBuilder({ page }).include(part).analyze();
      expect(audit.violations, JSON.stringify(audit.violations.map(v => [v.id, v.nodes.map(n => n.html)]))).toEqual([]);
    };
    await newThread(page).click();
    await request(page).fill('Paint the fence');
    await check('.project-home');
    await page.keyboard.press('Escape');
    const items = await menu(page, 'Fix the login');
    await expect(items).toBeInViewport({ ratio: 1 });
    await check('.project-home');
    await items.getByRole('menuitem', { name: 'Turn into a goal…' }).click();
    await expect(page.getByRole('dialog')).toBeInViewport({ ratio: 1 });
    await check('dialog[open]');
  });
}

// Fonts and zoom put the list between two pixels, while scrolling stops at whole ones.
for (const fraction of [0, 0.25, 0.5, 0.75]) {
  test(`the menu of a thread at the lower edge is shown whole (+${fraction}px)`, async ({ authenticatedPage: page }) => {
    await page.setViewportSize({ width: 320, height: 640 });
    await open(page, started);
    await page.getByRole('tab', { name: /^Threads/ }).click();
    const more = page.getByRole('button', { name: 'More actions: Fix the login' });
    // There is room for the first entry below the button, not for the others: focus alone does not scroll then.
    await more.evaluate((button, part) => {
      const pane = (function scroller(el: HTMLElement): HTMLElement {
        return /auto|scroll/.test(getComputedStyle(el).overflowY) || !el.parentElement ? el : scroller(el.parentElement);
      })(button.parentElement!);
      const space = document.createElement('div');
      space.style.height = `${pane.clientHeight + part}px`;
      button.closest('.project-home')!.prepend(space);
      pane.scrollTop += button.getBoundingClientRect().bottom + 60 - pane.getBoundingClientRect().bottom;
    }, fraction);
    const items = await menu(page, 'Fix the login');
    await expect(items).toBeInViewport({ ratio: 1 });
  });
}
