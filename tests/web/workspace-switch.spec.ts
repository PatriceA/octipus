import AxeBuilder from '@axe-core/playwright';
import type { Page, Route } from '@playwright/test';
import { json } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';
import { openProject, threadList } from './fixtures/threads';

const counts = (id: string, name: string, needsYou: number, working: number) =>
  ({ id, name, kind: 'personal', isDefault: id === 'ws-1', needsYou, working, lastActivity: null });
const overview = [counts('ws-1', 'Default', 0, 0), counts('ws-solar', 'Solar map', 1, 2), counts('ws-garden', 'Garden', 3, 1)];
const names: Record<string, string> = { 'ws-1': 'Default', 'ws-solar': 'Solar map', 'ws-garden': 'Garden' };
const header = (route: Route) => route.request().headers()['x-octipus-workspace'];

/** Solar map is selected; each session is in one workspace, and one is nowhere. */
async function setup(page: Page, sessions: Record<string, string> = { plan: 'ws-garden', roof: 'ws-solar' }) {
  const gateway = await stubGateway(page);
  await openProject(page);
  const asked: string[] = [];
  const reads: { path: string; workspace: string | undefined }[] = [];
  page.on('request', request => {
    const { pathname } = new URL(request.url());
    // The dock reads the desk of the selected workspace on every page.
    if (/^\/api\/(sessions\/(?!desk)|chat)/.test(pathname)) reads.push({ path: pathname, workspace: request.headers()['x-octipus-workspace'] });
  });
  await page.route('**/api/me/workspaces/overview', route => json(route, 200, { workspaces: overview, warnings: [] }));
  await page.route('**/api/me/sessions/*/workspace', route => {
    const id = new URL(route.request().url()).pathname.split('/')[4];
    asked.push(id);
    const workspace = sessions[id];
    if (!workspace) return json(route, 404, { error: 'Session not found' });
    return json(route, 200, { sessionId: id, sessionKind: 'chat', workspace: { id: workspace, name: names[workspace], kind: 'personal', isDefault: workspace === 'ws-1' } });
  });
  await page.route('**/api/sessions?*', route => json(route, 200, { sessions: Object.entries(sessions).filter(([, workspace]) => workspace === header(route))
    .map(([id]) => ({ id, title: `Chat ${id}`, status: 'active', channelType: 'webchat', messageCount: 1, createdAt: '2026-12-20T10:00:00Z', updatedAt: '2026-12-20T10:00:00Z' })) }));
  await page.route('**/api/sessions/*/messages?*', route => {
    const id = new URL(route.request().url()).pathname.split('/')[3];
    return json(route, 200, { messages: [{ id: `m-${id}`, role: 'assistant', content: `The answer in ${id}`, createdAt: '2026-12-20T10:00:00Z' }] });
  });
  await page.route('**/api/companion/settings', route => json(route, 200, {
    enabled: false, supervisorSessionId: null, modelName: '', autonomy: 'observe', dailyTokenBudget: 750_000, revision: 0, settingsId: null,
  }));
  await page.route('**/api/companion/threads?*', route => json(route, 200, threadList([])));
  return { gateway, asked, reads };
}
const picker = (page: Page) => page.getByRole('button', { name: /Switch workspace/ });
const popup = (page: Page) => page.getByRole('dialog', { name: 'Workspaces', exact: true });
const options = (page: Page) => popup(page).getByTestId('my-workspaces').getByRole('button');
const idea = (page: Page) => page.getByRole('textbox', { name: 'Idea for later' });
const fits = (page: Page) => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth);

for (const [device, viewport] of [['desktop', { width: 1280, height: 800 }], ['phone', { width: 390, height: 844 }]] as const) {
  test.describe(device, () => {
    test.use({ viewport });

    test('the picker says what waits where, and lists the last used first', async ({ authenticatedPage: page }) => {
      await setup(page);
      await page.goto('/');
      await expect(picker(page).getByTestId('needs-you-elsewhere')).toContainText('3 waiting for you in other workspaces');
      await picker(page).click();
      await expect(options(page)).toHaveText([/Solar map.*2 working.*1 needs you/, /Default/, /Garden.*1 working.*3 need you/]);
      await expect(options(page).first()).toHaveAttribute('aria-current', 'true');
      await expect(options(page).nth(1)).not.toContainText(/working|you$/);
      for (const action of [/^rename Solar map/, /^transfer Solar map/, /^create workspace/, /^new shared space/]) await expect(popup(page).getByRole('button', { name: action })).toBeInViewport();
      const area = (await popup(page).boundingBox())!;
      expect(area.x).toBeGreaterThanOrEqual(0);
      expect(area.x + area.width).toBeLessThanOrEqual(viewport.width);
      expect(area.y + area.height).toBeLessThanOrEqual(viewport.height);
      expect(await fits(page)).toBe(true);
      expect((await new AxeBuilder({ page }).include('[aria-label="Workspaces"]').analyze()).violations).toEqual([]);

      await options(page).filter({ hasText: 'Garden' }).click();
      await expect(page.getByRole('heading', { name: 'Garden', level: 1 })).toBeVisible();
      await expect(picker(page).getByTestId('needs-you-elsewhere')).toContainText('1 waiting');
      await page.reload();
      await picker(page).click();
      await expect(options(page)).toHaveText([/Garden/, /Solar map/, /Default/]);
    });

    test('a link from another workspace opens there and says so', async ({ authenticatedPage: page }) => {
      const { asked, reads } = await setup(page);
      await page.goto('/chat?session=plan&workspace=ws-garden');
      await expect(page.getByText('The answer in plan')).toBeVisible();
      await expect(picker(page)).toContainText('Garden');
      await expect(page.getByRole('status').filter({ hasText: 'Switched to Garden to open this session.' })).toBeVisible();
      await expect(page).toHaveURL('/chat?session=plan');
      // Asked once, for the kind; nothing was read in the workspace left behind.
      expect(asked).toEqual(['plan']);
      expect(reads.filter(read => read.workspace !== 'ws-garden')).toEqual([]);
      expect(await fits(page)).toBe(true);
    });

    test('the picker fits below its button when a bar moves it down', async ({ authenticatedPage: page }) => {
      await setup(page);
      await page.setViewportSize({ width: viewport.width, height: 480 });
      await page.goto('/chat?session=plan&workspace=ws-garden');
      await expect(page.getByText('Switched to Garden to open this session.')).toBeVisible();
      await picker(page).click();
      const button = (await picker(page).boundingBox())!;
      const area = (await popup(page).boundingBox())!;
      expect(area.y).toBeGreaterThanOrEqual(button.y + button.height);
      expect(area.y + area.height).toBeLessThanOrEqual(480);
    });

    test('a link to a session one cannot open says so and stays', async ({ authenticatedPage: page }) => {
      const { reads } = await setup(page);
      for (const link of ['/chat?session=gone', '/chat?session=gone&workspace=', '/chat?session=gone&workspace=ws-foreign']) {
        await page.goto(link);
        await expect(page.getByTestId('link-refused')).toContainText('You cannot open this session');
        await expect(page.getByTestId('link-refused')).toContainText('You are still in Solar map.');
        await expect(picker(page)).toContainText('Solar map');
      }
      expect(reads.filter(read => read.path.includes('gone'))).toEqual([]);
      await page.goto('/notes?workspace=ws-foreign');
      await expect(page.getByTestId('link-refused')).toContainText('You cannot open this page');
      await page.getByRole('button', { name: 'Go to the start page' }).click();
      await expect(page.getByRole('heading', { name: 'Solar map', level: 1 })).toBeVisible();
    });
  });
}

test('the picker names and switches when the overview fails', async ({ authenticatedPage: page }) => {
  await setup(page);
  let failing = true;
  await page.route('**/api/me/workspaces/overview', route => failing ? json(route, 500, { error: 'no' }) : json(route, 200, { workspaces: overview, warnings: [] }));
  await page.goto('/');
  await picker(page).click();
  await expect(popup(page).getByRole('status')).toContainText('What needs you could not be loaded.');
  await expect(options(page)).toHaveText([/Solar map/, /Default/, /Garden/]);
  failing = false;
  await popup(page).getByRole('button', { name: 'Retry' }).click();
  await expect(options(page).filter({ hasText: 'Garden' })).toContainText('3 need you');
  failing = true;
  await options(page).filter({ hasText: 'Garden' }).click();
  await expect(page.getByRole('heading', { name: 'Garden', level: 1 })).toBeVisible();
});

test('a request elsewhere refreshes the count without a reload', async ({ authenticatedPage: page }) => {
  const { gateway } = await setup(page);
  let waiting = 0;
  await page.route('**/api/me/workspaces/overview', route => json(route, 200, { workspaces: [overview[1], counts('ws-garden', 'Garden', waiting, 0)], warnings: [] }));
  await page.goto('/');
  await expect.poll(() => gateway.subscribed()).toBeGreaterThan(0);
  await picker(page).click();
  await expect(options(page).filter({ hasText: 'Solar map' })).toContainText('1 needs you');
  await page.keyboard.press('Escape');
  await expect(picker(page).getByTestId('needs-you-elsewhere')).toHaveCount(0);
  waiting = 1;
  gateway.event('permission.request', { requestId: 'p1', toolId: 'shell', action: 'execute', args: {}, workspaceId: 'ws-garden', workspaceName: 'Garden' }, 'plan');
  await expect(picker(page).getByTestId('needs-you-elsewhere')).toContainText('1 waiting');
  // The banner names the workspace, and leads there.
  gateway.setPending({ requests: [{ requestId: 'p1', toolId: 'shell', action: 'execute', toolName: 'shell', args: {}, sessionId: 'plan', workspaceId: 'ws-garden', workspaceName: 'Garden' }] });
  await page.goto('/agents');
  await expect(page.getByTestId('request-workspace')).toContainText('in Garden');
  await page.getByTestId('request-workspace').getByRole('link', { name: 'Open session' }).click();
  await expect(page.getByText('The answer in plan')).toBeVisible();
  await expect(picker(page)).toContainText('Garden');
});

test('the shortcut opens the picker to search, also from a text field, without touching the text', async ({ authenticatedPage: page }) => {
  await setup(page);
  await page.goto('/');
  await idea(page).fill('Half a thought');
  await page.keyboard.press('Control+Shift+O');
  const search = popup(page).getByRole('searchbox', { name: 'Find a workspace' });
  await expect(search).toBeFocused();
  await expect(idea(page)).toHaveValue('Half a thought');
  await page.keyboard.press('ArrowDown');
  await expect(options(page).first()).toBeFocused();
  await page.keyboard.press('ArrowUp');
  await expect(search).toBeFocused();
  await page.keyboard.press('Escape');
  await expect(popup(page)).toHaveCount(0);
  await expect(picker(page)).toBeFocused();
  // Another open dialog keeps its keys.
  await page.keyboard.press('Control+k');
  await expect(page.getByRole('dialog', { name: 'Octipus launcher' })).toBeVisible();
  await page.keyboard.press('Control+Shift+O');
  await expect(popup(page)).toHaveCount(0);
  await page.keyboard.press('Escape');
  await page.keyboard.press('Control+Shift+O');
  await search.fill('gar');
  await expect(options(page)).toHaveCount(1);
  await page.keyboard.press('Enter');
  await expect(page.getByRole('heading', { name: 'Garden', level: 1 })).toBeVisible();
});

test('the selected workspace is renamed below the list', async ({ authenticatedPage: page }) => {
  await setup(page);
  let name = 'Solar map';
  await page.route('**/api/me/workspaces', route => json(route, 200, { workspaces: [{ id: 'ws-1', name: 'Default', slug: 'default', isDefault: true }, { id: 'ws-solar', name, slug: 'solar', isDefault: false }] }));
  await page.route('**/api/me/workspaces/ws-solar', route => {
    expect(route.request().method()).toBe('PATCH');
    name = route.request().postDataJSON().name;
    return json(route, 200, { id: 'ws-solar', name });
  });
  await page.goto('/');
  await picker(page).click();
  await popup(page).getByRole('button', { name: /^rename Solar map/ }).click();
  await popup(page).getByLabel('rename workspace').fill('Roof plan');
  await page.keyboard.press('Enter');
  await expect(picker(page)).toContainText('Roof plan');
  await expect(options(page).first()).toContainText('Roof plan');
});

test('the launcher finds a workspace by name', async ({ authenticatedPage: page }) => {
  await setup(page);
  await page.goto('/');
  await expect(page.getByRole('heading', { name: 'Solar map', level: 1 })).toBeVisible();
  await page.keyboard.press('Control+k');
  await page.getByRole('searchbox', { name: 'Search destinations' }).fill('garden');
  await expect(page.getByRole('region', { name: 'Matching workspaces' }).getByRole('button')).toHaveText(['Garden']);
  await page.keyboard.press('Enter');
  await expect(page.getByRole('heading', { name: 'Garden', level: 1 })).toBeVisible();
});

test('a link without a workspace asks where its session is, once', async ({ authenticatedPage: page }) => {
  const { asked, reads } = await setup(page);
  await page.goto('/chat?session=plan');
  await expect(page.getByText('The answer in plan')).toBeVisible();
  await expect(picker(page)).toContainText('Garden');
  expect(asked).toEqual(['plan']);
  expect(reads.filter(read => read.workspace !== 'ws-garden')).toEqual([]);
  // One in the selected workspace opens without a word.
  await page.goto('/chat?session=plan');
  await expect(page.getByText('The answer in plan')).toBeVisible();
  await expect(page.getByTestId('workspace-notice')).toHaveCount(0);
});

test('the text of a link goes into the draft of its workspace once', async ({ authenticatedPage: page }) => {
  await setup(page);
  await page.goto('/chat?session=plan&prompt=Water%20the%20beds&workspace=ws-garden');
  await expect(page.getByRole('textbox', { name: /message/i })).toHaveValue('Water the beds');
  await expect(page).toHaveURL('/chat?session=plan');
  await expect(picker(page)).toContainText('Garden');
});

test('a link whose workspace nobody can tell waits instead of opening in the wrong one', async ({ authenticatedPage: page }) => {
  const { reads } = await setup(page);
  let away = true;
  await page.route('**/api/me/sessions/plan/workspace', route => away ? json(route, 503, { error: 'away' }) : route.fallback());
  await page.goto('/chat?session=plan&workspace=');
  await expect(page.getByTestId('link-unknown')).toBeVisible();
  expect(reads).toEqual([]);
  away = false;
  await page.getByRole('button', { name: 'Try again' }).click();
  await expect(page.getByText('The answer in plan')).toBeVisible();
  await expect(picker(page)).toContainText('Garden');
});

test('a notification opens its session where it happened, and Back returns to the other workspace', async ({ authenticatedPage: page }) => {
  await setup(page);
  await page.route('**/api/notifications?*', route => json(route, 200, { unreadCount: 1, notifications: [
    { id: 'n1', type: 'approval_required', title: 'Asks', metadata: { sessionId: 'plan', requestId: 'r' }, workspaceId: 'ws-garden', workspaceName: 'Garden', read: false, createdAt: '2026-12-20T10:00:00Z' },
  ] }));
  await page.route('**/api/notifications/n1/read', route => json(route, 200, { success: true }));
  await page.goto('/chat?session=roof');
  await expect(page.getByText('The answer in roof')).toBeVisible();
  await page.keyboard.press('Control+k');
  await page.getByRole('searchbox', { name: 'Search destinations' }).fill('notifications');
  await page.keyboard.press('Enter');
  const link = page.getByRole('link', { name: 'review in session in Garden' });
  await expect(link).toHaveAttribute('href', '/chat?session=plan&workspace=ws-garden');
  await link.click();
  await expect(page.getByText('The answer in plan')).toBeVisible();
  await expect(picker(page)).toContainText('Garden');
  await expect(page).toHaveURL('/chat?session=plan');
  await page.goBack();
  await expect(page).toHaveURL('/notifications');
  await page.goBack();
  await expect(page.getByText('The answer in roof')).toBeVisible();
  await expect(picker(page)).toContainText('Solar map');
});

test('what is typed on the project home stays with its workspace and goes with the account', async ({ authenticatedPage: page }) => {
  await setup(page);
  let saved = 0;
  await page.route('**/api/tasks', route => { saved++; return json(route, 201, { id: 't1' }); });
  await page.goto('/');
  await idea(page).fill('For the solar map');
  const go = async (name: string) => {
    await picker(page).click();
    await options(page).filter({ hasText: name }).click();
    await expect(page.getByRole('heading', { name, level: 1 })).toBeVisible();
  };
  await go('Garden');
  await expect(idea(page)).toHaveValue('');
  await idea(page).fill('For the garden');
  await go('Solar map');
  await expect(idea(page)).toHaveValue('For the solar map');
  // Another page and back.
  await page.getByRole('link', { name: 'Go to Assigned to me' }).or(page.getByRole('button', { name: 'Open Octipus launcher' })).first().click();
  await page.getByRole('searchbox', { name: 'Search destinations' }).fill('notifications');
  await page.keyboard.press('Enter');
  await expect(page).toHaveURL('/notifications');
  await page.getByRole('link', { name: 'Project home' }).click();
  await expect(idea(page)).toHaveValue('For the solar map');
  await page.getByRole('button', { name: 'Save for later' }).click();
  await expect(page.getByText('Saved for later.')).toBeVisible();
  await expect(idea(page)).toHaveValue('');
  expect(saved).toBe(1);
  await go('Garden');
  await expect(idea(page)).toHaveValue('For the garden');

  await page.getByRole('button', { name: 'e2etest' }).click();
  await page.getByRole('button', { name: /log ?out|sign ?out/i }).click();
  await expect(page).toHaveURL(/\/login/);
  await page.goBack();
  expect(await page.evaluate(() => JSON.stringify({ ...localStorage, ...sessionStorage }))).not.toContain('For the garden');
});

test('the next account in the same tab sees nothing of the one before', async ({ authenticatedPage: page }) => {
  await setup(page);
  const space = { id: 'sp', name: 'Shared plans', slug: 'shared', role: 'editor', memberCount: 2, archivedAt: null, createdBy: null, createdAt: '2026-12-01T00:00:00Z', funding: 'own', sponsorUserId: null, sponsorModels: [] };
  const asked = { overview: 0, notifications: 0 };
  let second = false;
  const only = <T,>(value: T[]) => second ? [] : value;
  await page.route('**/api/spaces', route => json(route, 200, { spaces: only([space]) }));
  await page.route('**/api/spaces/sp', route => json(route, 200, space));
  await page.route('**/api/me/workspaces/overview', route => { if (second) asked.overview++; return json(route, 200, { workspaces: only(overview), warnings: [] }); });
  await page.route('**/api/notifications', route => {
    if (second) asked.notifications++;
    return json(route, 200, { unreadCount: second ? 0 : 1, notifications: only([{ id: 'n', type: 'info', title: 'A private reminder', read: false, createdAt: '2026-12-20T10:00:00Z' }]) });
  });
  await page.goto('/agents');
  await picker(page).click();
  await popup(page).getByText('Shared plans', { exact: true }).click();
  await expect(picker(page)).toContainText('4 waiting');
  await page.getByRole('button', { name: 'e2etest' }).click();
  await page.getByRole('button', { name: /log ?out|sign ?out/i }).click();
  await expect(page).toHaveURL(/\/login/);

  second = true;
  const bob = { id: 'user-b', username: 'bob', isAdmin: false };
  await page.route('**/api/auth/login', route => json(route, 200, { token: 'token-b', user: bob }));
  await page.route('**/api/auth/me', route => json(route, 200, bob));
  await page.getByPlaceholder('alice').fill('bob');
  await page.getByPlaceholder('••••••••').first().fill('TestP@ssw0rd!');
  await page.locator('form').getByRole('button', { name: /sign in/i }).click();
  await expect(page.getByRole('button', { name: 'bob', exact: true })).toBeVisible();
  await expect.poll(() => asked.overview).toBeGreaterThan(0);
  await expect.poll(() => asked.notifications).toBeGreaterThan(0);
  await expect(picker(page)).toContainText('default');
  await expect(picker(page).getByTestId('needs-you-elsewhere')).toHaveCount(0);
  await expect(page.getByText('You no longer have access to')).toHaveCount(0);
  expect(await page.evaluate(() => JSON.stringify({ ...localStorage }))).not.toContain('Shared plans');
});

/** The server without Solar map from `gone.now` on: what names it is refused, but for the reads a client recovers with. */
async function losing(page: Page) {
  const gone = { now: false };
  const refused: string[] = [];
  const recovers = /^\/api\/(auth|health|me\/workspaces|me\/orgs|me\/needs-you|me\/sessions|spaces$|remote-spaces$)/;
  await page.route('**/api/me/workspaces/overview', route => json(route, 200, { workspaces: overview.filter(w => !gone.now || w.id !== 'ws-solar'), warnings: [] }));
  await page.route('**/api/remote-spaces', route => json(route, 200, { remoteSpaces: [
    { id: 'far', spaceName: 'Far away', hostBadge: 'other.example', role: 'editor', status: 'active' }] }));
  await page.route('**/api/me/workspaces', route => gone.now && route.request().method() === 'GET'
    ? json(route, 200, { workspaces: ['ws-1', 'ws-garden'].map(id => ({ id, slug: id, name: names[id], isDefault: id === 'ws-1' })) })
    : route.fallback());
  await page.route('**/api/**', route => {
    const { pathname } = new URL(route.request().url());
    if (!gone.now || header(route) !== 'ws-solar' || recovers.test(pathname)) return route.fallback();
    refused.push(pathname);
    return json(route, 404, { error: 'Workspace not found', code: 'workspace_denied' });
  });
  return { gone, refused };
}
/** Within the app: a reload would forget what is kept in memory. */
const go = (page: Page, to: string) => page.evaluate(path => { history.pushState(null, '', path); dispatchEvent(new PopStateEvent('popstate')); }, to);
const notice = (page: Page) => page.getByTestId('workspace-notice');

test('a workspace deleted while its page is open is left for the default one, and a typed line stays', async ({ authenticatedPage: page }) => {
  await setup(page);
  const { gone, refused } = await losing(page);
  await page.goto('/tasks');
  await expect(picker(page)).toContainText('Solar map');
  const line = page.getByRole('textbox', { name: 'Add a to-do' });
  await line.fill('Buy panels');
  gone.now = true;
  await line.press('Enter');
  await expect(notice(page)).toHaveText(/You no longer have access to Solar map/);
  await expect(picker(page)).not.toContainText('Solar map');
  await expect(line).toHaveValue('Buy panels');
  // Cleared, it does not come back with the next input.
  await line.fill('');
  for (const path of ['/notes', '/tasks']) await go(page, path);
  await expect(line).toBeVisible();
  await expect(line).toHaveValue('');
  expect(refused).toContain('/api/tasks');
  await picker(page).click();
  await expect(options(page).filter({ hasText: 'Default' })).toHaveAttribute('aria-current', 'true');
  await expect(options(page).filter({ hasText: 'Solar map' })).toHaveCount(0);
  await expect(popup(page).getByText('Far away')).toBeVisible();
});

test('a new note whose workspace is deleted is offered in the default one', async ({ authenticatedPage: page }) => {
  await setup(page);
  const { gone } = await losing(page);
  await page.goto('/notes');
  await expect(picker(page)).toContainText('Solar map');
  await page.getByTitle('New note').first().click();
  await page.locator('.cm-content, textarea').first().click();
  await page.keyboard.type('Panels on the south side\n');
  gone.now = true;
  await expect(notice(page)).toHaveText(/You no longer have access to Solar map/);
  const kept = () => page.evaluate(() => Object.keys(localStorage).filter(k => k.startsWith('octipus.note-draft.') && localStorage[k].includes('Panels on the south side')).map(k => k.split('.')[2]));
  await expect.poll(kept).toEqual(['ws-1']);
});

test('a workspace deleted while away is named at the next load', async ({ authenticatedPage: page }) => {
  await setup(page);
  const { gone } = await losing(page);
  await page.goto('/');
  await expect(picker(page)).toContainText('Solar map');
  await page.evaluate(() => localStorage.setItem('octipus.note-draft.ws-solar.new-x', JSON.stringify({ title: '', body: 'Panels', tags: [], noteKind: 'note', savedAt: 1 })));
  gone.now = true;
  await page.reload();
  await expect(notice(page)).toHaveText(/You no longer have access to Solar map/);
  expect(await page.evaluate(() => localStorage.getItem('octipus.note-draft.ws-1.new-x'))).toContain('Panels');
});

test('handing a workspace to someone else says nothing about lost access', async ({ authenticatedPage: page }) => {
  await setup(page);
  const { gone } = await losing(page);
  await page.route('**/api/me/workspaces/ws-solar/transfer', async route => {
    gone.now = true;
    // A background read is refused before the transfer has answered.
    await page.evaluate(() => window.dispatchEvent(new CustomEvent('workspace:denied', { detail: { workspaceId: 'ws-solar' } })));
    await json(route, 200, { success: true });
  });
  await page.goto('/');
  await picker(page).click();
  await popup(page).getByRole('button', { name: /^transfer Solar map/ }).click();
  const recipient = page.getByPlaceholder('alice');
  await recipient.fill('bob');
  await page.getByRole('button', { name: '❯ transfer', exact: true }).click();
  await expect(picker(page)).not.toContainText('Solar map');
  await expect(recipient).toHaveCount(0);
  await expect(notice(page)).toHaveCount(0);
  if (!(await popup(page).isVisible())) await picker(page).click();
  await expect(popup(page).getByText('Far away')).toBeVisible();
});

for (const expires of [true, false]) test(`the next account finds nothing of the one before, ${expires ? 'after an expired sign-in' : 'without a sign-out'}`, async ({ authenticatedPage: page }) => {
  await setup(page);
  const draft = JSON.stringify({ title: '', body: 'Panels', tags: [], noteKind: 'note', savedAt: 1 });
  await page.goto('/tasks');
  await expect(picker(page)).toContainText('Solar map');
  await page.evaluate(text => localStorage.setItem('octipus.note-draft.ws-solar.new-x', text), draft);
  const bob = { id: 'user-b', username: 'bob', isAdmin: false };
  let expired = true;
  await page.route(/\/api\/tasks(\?|$)/, route => expired && route.request().method() === 'POST' ? json(route, 401, { error: 'Unauthorized' }) : route.fallback());
  const line = page.getByRole('textbox', { name: 'Add a to-do' });
  await line.fill('Buy panels');
  if (expires) await line.press('Enter');
  else await go(page, '/login');
  await expect(page).toHaveURL(/\/login/);

  expired = false;
  await page.route('**/api/auth/login', route => json(route, 200, { token: 'token-b', user: bob }));
  await page.route('**/api/auth/me', route => json(route, 200, bob));
  await page.route('**/api/me/workspaces', route => json(route, 200, { workspaces: [{ id: 'ws-bob', slug: 'default', name: 'Bobs own', isDefault: true }] }));
  await page.getByPlaceholder('alice').fill('bob');
  await page.getByPlaceholder('••••••••').first().fill('TestP@ssw0rd!');
  await page.locator('form').getByRole('button', { name: /sign in/i }).click();
  await expect(picker(page)).toContainText('default');
  // Within the page: a reload would forget the line anyway.
  await go(page, '/tasks');
  await expect(line).toHaveValue('');
  await line.fill('Water the plants');
  await line.fill('');
  await expect(line).toHaveValue('');
  await expect(notice(page)).toHaveCount(0);
  expect(await page.evaluate(() => [localStorage.getItem('octipus.note-draft.ws-solar.new-x'), localStorage.getItem('octipus.note-draft.ws-bob.new-x')])).toEqual([draft, null]);
});

test('losing a workspace a second time keeps every draft', async ({ authenticatedPage: page }) => {
  await setup(page);
  const { gone } = await losing(page);
  await page.route('**/api/me/workspaces/ws-1', route => json(route, 200, { id: 'ws-1', slug: 'default', name: 'Default', isDefault: true }));
  const keep = (key: string) => page.evaluate(k => localStorage.setItem(`octipus.note-draft.${k}`, JSON.stringify({ title: '', body: k, tags: [], noteKind: 'note', savedAt: 1 })), key);
  const line = page.getByRole('textbox', { name: 'Add a to-do' });
  const lose = async (text: string) => {
    await line.fill(text);
    gone.now = true;
    await line.press('Enter');
    await expect(notice(page)).toHaveText(/Solar map/);
    await expect(line).toHaveValue(text);
  };
  await page.goto('/tasks');
  await expect(picker(page)).toContainText('Solar map');
  await keep('ws-1.new-own');
  await keep('ws-solar.new-first');
  await lose('One');

  // It is there again: renaming another one reads the list.
  gone.now = false;
  await picker(page).click();
  await popup(page).getByRole('button', { name: /^rename/ }).click();
  await popup(page).getByRole('button', { name: '❯ rename', exact: true }).click();
  await expect(popup(page).getByRole('textbox', { name: 'rename workspace' })).toHaveCount(0);
  if (!(await popup(page).isVisible())) await picker(page).click();
  await options(page).filter({ hasText: 'Solar map' }).click();
  await expect(picker(page)).toContainText('Solar map');
  await keep('ws-solar.new-second');
  await lose('Two');
  expect(await page.evaluate(() => Object.keys(localStorage).filter(k => k.startsWith('octipus.note-draft.')).sort()))
    .toEqual(['first', 'own', 'second'].map(n => `octipus.note-draft.ws-1.new-${n}`));
});

/** Answers that a test holds back until it releases them. */
function held() {
  let release!: () => void;
  const gate = new Promise<void>(resolve => { release = resolve; });
  return { gate, release };
}
const garden = { id: 'ws-garden', name: 'Garden', slug: 'garden', isDefault: false, userId: 'e2e-user-id', createdAt: '2026-12-01T00:00:00Z', updatedAt: '2026-12-01T00:00:00Z' };
const others = [{ ...garden, id: 'ws-1', name: 'Default', slug: 'default', isDefault: true }, { ...garden, id: 'ws-solar', name: 'Solar map', slug: 'solar' }];
/** Follows a link inside the app, as another page's click does. */
const follow = (page: Page, href: string) => page.evaluate(to => { history.pushState({}, '', to); dispatchEvent(new PopStateEvent('popstate')); }, href);

test('a link into a workspace that is not in the list yet reads the list again', async ({ authenticatedPage: page }) => {
  await setup(page);
  let made = false;
  await page.route('**/api/me/workspaces', route => json(route, 200, { workspaces: made ? [...others, garden] : others }));
  await page.goto('/agents');
  await picker(page).click();
  await expect(options(page)).toHaveCount(2);
  await page.keyboard.press('Escape');
  made = true;
  await follow(page, '/chat?session=plan&workspace=ws-garden');
  await expect(page.getByText('The answer in plan')).toBeVisible();
  await expect(page.getByTestId('workspace-notice')).toContainText('Switched to Garden');
});

test('a link whose workspace list cannot be read says so and opens on a second try', async ({ authenticatedPage: page }) => {
  const { reads } = await setup(page);
  let [failing, made] = [true, true];
  await page.route('**/api/me/workspaces', route => json(route, 200, { workspaces: made ? [...others, garden] : others }));
  await page.route('**/api/spaces', route => failing ? json(route, 500, { error: 'no' }) : json(route, 200, { spaces: [] }));
  const opens = async () => {
    await expect(page.getByTestId('link-unknown')).toBeVisible();
    expect(reads).toEqual([]);
    failing = false; made = true;
    await page.getByRole('button', { name: 'Try again' }).click();
    await expect(page.getByText('The answer in plan')).toBeVisible();
    await expect(picker(page)).toContainText('Garden');
  };
  // In a new tab, where nothing could be read yet.
  await page.goto('/chat?session=plan&workspace=ws-garden');
  await opens();
  // Inside the app, with a list that does not have it.
  made = false;
  await page.goto('/agents');
  await expect(picker(page)).toContainText('default');
  reads.length = 0;
  failing = true;
  await follow(page, '/chat?session=plan&workspace=ws-garden');
  await opens();
});

test('switching while a session is looked up asks again instead of opening it in the wrong one', async ({ authenticatedPage: page }) => {
  const { asked, reads } = await setup(page);
  const { gate, release } = held();
  // Every lookup waits: one asked again would switch back before 'default' is seen.
  await page.route('**/api/me/sessions/plan/workspace', async route => { await gate; return route.fallback(); });
  const first = page.waitForRequest('**/api/me/sessions/plan/workspace');
  await page.goto('/chat?session=plan');
  await first;
  await picker(page).click();
  await options(page).filter({ hasText: 'Default' }).click();
  await expect(picker(page)).toContainText('default');
  release();
  await expect(page.getByText('The answer in plan')).toBeVisible();
  await expect(picker(page)).toContainText('Garden');
  expect(asked.length).toBeGreaterThan(0);
  expect(reads.filter(read => read.path.includes('plan') && read.workspace !== 'ws-garden')).toEqual([]);
});

test('a link the user left does not switch when its answer comes', async ({ authenticatedPage: page }) => {
  await setup(page);
  let late = false;
  const { gate, release } = held();
  await page.route('**/api/me/workspaces', async route => {
    if (!late) return json(route, 200, { workspaces: others });
    await gate;
    return json(route, 200, { workspaces: [...others, garden] });
  });
  await page.goto('/agents');
  await expect(picker(page)).toContainText('Solar map');
  late = true;
  const asking = page.waitForRequest('**/api/me/workspaces');
  await follow(page, '/agents?workspace=ws-garden');
  await asking;
  await expect(page.getByText('Opening…')).toBeVisible();
  await page.getByRole('link', { name: 'Project home' }).click();
  await expect(page.getByRole('heading', { name: 'Solar map', level: 1 })).toBeVisible();
  release();
  // The late list is applied: the workspace is in it, and not selected.
  await picker(page).click();
  await expect(options(page)).toHaveText([/Solar map/, /Default/, /Garden/]);
  await expect(options(page).first()).toHaveAttribute('aria-current', 'true');
  await expect(page.getByTestId('workspace-notice')).toHaveCount(0);
});

test('a slow answer leaves a way on', async ({ authenticatedPage: page }) => {
  await setup(page);
  await page.clock.install();
  await page.route('**/api/me/sessions/plan/workspace', () => { /* never answers */ });
  const asking = page.waitForRequest('**/api/me/sessions/plan/workspace');
  await page.goto('/chat?session=plan&workspace=ws-garden');
  await asking;
  await expect(page.getByText('Opening…')).toBeVisible();
  await page.clock.runFor(5_000);
  await expect(page.getByText('Still opening. The server takes longer than usual.')).toBeVisible();
  await page.getByRole('button', { name: 'Open your sessions' }).click();
  await expect(page).toHaveURL('/chat');
  await expect(page.getByText('Still opening')).toHaveCount(0);
});

test('a link to a room opens the room, also when it names the workspace', async ({ authenticatedPage: page }) => {
  await setup(page);
  await page.route('**/api/me/sessions/room1/workspace', route => json(route, 200, { sessionId: 'room1', sessionKind: 'room', workspace: { id: 'ws-garden', name: 'Garden', kind: 'personal', isDefault: false } }));
  for (const link of ['/chat?session=room1&workspace=ws-garden', '/chat?session=room1', '/chat?session=room1&workspace=ws-garden']) {
    await page.goto(link);
    await expect(page).toHaveURL('/rooms?room=room1');
    await expect(picker(page)).toContainText('Garden');
  }
});

test('a link opens in the default workspace while a space on another install is selected', async ({ authenticatedPage: page }) => {
  await setup(page, { asked: 'ws-1' });
  await page.route('**/api/remote-spaces', route => json(route, 200, { remoteSpaces: [{ id: 'far', spaceName: 'Far away', hostBadge: 'other.example', role: 'editor' }] }));
  await page.addInitScript(() => { if (!sessionStorage.getItem('seen')) { sessionStorage.setItem('seen', '1'); localStorage.setItem('octipus.activeWorkspace', 'far'); } });
  await page.goto('/agents');
  await expect(picker(page)).toContainText('Far away');
  await follow(page, '/chat?session=asked&workspace=ws-1');
  await expect(page.getByText('The answer in asked')).toBeVisible();
  await expect(picker(page)).toContainText('default');
  await expect(page.getByTestId('workspace-notice')).toContainText('Switched to Default');
});

test('a server that cannot say where a session is opens it as before', async ({ authenticatedPage: page }) => {
  await setup(page);
  await page.route('**/api/me/sessions/*/workspace', route => json(route, 404, { error: 'Not found' }));
  await page.goto('/chat?session=roof&workspace=');
  await expect(page.getByText('The answer in roof')).toBeVisible();
  await page.goto('/chat?session=plan&workspace=ws-garden');
  await expect(page.getByText('The answer in plan')).toBeVisible();
  await expect(picker(page)).toContainText('Garden');
});

test.describe('on a touch screen', () => {
  test('the shortcut focuses the search and a tap the list', async ({ authenticatedPage: page }) => {
    await setup(page);
    await page.addInitScript(() => {
      const real = window.matchMedia.bind(window);
      window.matchMedia = query => query === '(pointer: coarse)' ? { matches: true } as MediaQueryList : real(query);
    });
    await page.goto('/');
    await expect(picker(page)).toContainText('Solar map');
    await page.keyboard.press('Control+Shift+O');
    await expect(popup(page).getByRole('searchbox')).toBeFocused();
    await page.keyboard.press('Escape');
    await picker(page).click();
    await expect(popup(page)).toBeFocused();
    await page.keyboard.press('Escape');
    await expect(popup(page)).toHaveCount(0);
    await expect(picker(page)).toBeFocused();
  });
});

test('events that keep coming read the overview every ten seconds, and not in a hidden tab', async ({ authenticatedPage: page }) => {
  const { gateway } = await setup(page);
  await page.clock.install();
  let reads = 0;
  await page.route('**/api/me/workspaces/overview', route => { reads++; return json(route, 200, { workspaces: overview, warnings: [] }); });
  await page.goto('/');
  await expect(picker(page)).toContainText('3 waiting');
  await expect.poll(() => gateway.subscribed()).toBeGreaterThan(0);
  const opened = reads;
  const event = async () => {
    gateway.event('chat.response', { text: 'x' }, 'roof');
    await page.evaluate(() => new Promise(resolve => { const channel = new MessageChannel(); channel.port1.onmessage = resolve; channel.port2.postMessage(0); }));
  };
  for (let second = 0; second < 20; second++) { await event(); await page.clock.runFor(1_000); }
  // After the first 2 seconds, and once in every 10 from there.
  await expect.poll(() => reads - opened).toBe(2);
  const hide = (hidden: boolean) => page.evaluate(value => {
    Object.defineProperty(document, 'hidden', { configurable: true, value });
    Object.defineProperty(document, 'visibilityState', { configurable: true, value: value ? 'hidden' : 'visible' });
    document.dispatchEvent(new Event('visibilitychange'));
  }, hidden);
  await hide(true);
  for (let second = 0; second < 30; second++) { await event(); await page.clock.runFor(1_000); }
  expect(reads - opened).toBe(2);
  await hide(false);
  await page.clock.runFor(1_000);
  await expect.poll(() => reads - opened).toBe(3);
});

test('nothing of the button is cut off on a phone', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await setup(page);
  await page.route('**/api/me/workspaces', route => json(route, 200, { workspaces: [others[0], { ...others[1], name: 'A solar map with quite a long name' }] }));
  await page.route('**/api/me/workspaces/overview', route => json(route, 200, { workspaces: [counts('ws-garden', 'Garden', 120, 0)], warnings: [] }));
  await page.goto('/');
  const badge = picker(page).getByTestId('needs-you-elsewhere');
  await expect(badge).toContainText('99+');
  expect(await badge.evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);
  const sizes = await picker(page).locator('svg').evaluateAll(icons => icons.map(icon => { const { width, height } = icon.getBoundingClientRect(); return width === height; }));
  expect(sizes).toEqual([true, true]);
  expect(await fits(page)).toBe(true);
});

test('choosing the selected workspace again changes nothing', async ({ authenticatedPage: page }) => {
  await setup(page);
  await page.goto('/chat?session=plan&workspace=ws-garden');
  await expect(page.getByTestId('workspace-notice')).toContainText('Switched to Garden');
  await picker(page).click();
  await options(page).filter({ hasText: 'Garden' }).click();
  await expect(popup(page)).toHaveCount(0);
  await expect(page.getByTestId('workspace-notice')).toContainText('Switched to Garden');
});

test('the launcher remembers a session under its own workspace', async ({ authenticatedPage: page }) => {
  await setup(page);
  await page.goto('/chat?session=plan');
  await expect(page.getByText('The answer in plan')).toBeVisible();
  const recent = () => page.evaluate(() => {
    const { state } = JSON.parse(localStorage.getItem('octipus-desktop-launcher') ?? '{"state":{"workspaces":{}}}');
    return Object.entries(state.workspaces as Record<string, { recent: { href: string }[] }>).flatMap(([key, value]) => value.recent.map(item => `${JSON.parse(key)[2]} ${item.href}`));
  });
  await expect.poll(recent).toContain('ws-garden /chat?session=plan');
  expect(await recent()).not.toContain('ws-solar /chat?session=plan');
});

test('the search shows the entries of the workspace switched to', async ({ authenticatedPage: page }) => {
  await setup(page);
  await page.route('**/api/search?*', route => json(route, 200, {
    results: [{ type: 'session', id: 's', title: `Lantern of ${header(route)}`, subtitle: null, href: '/chat?session=s' }],
  }));
  await page.goto('/chat?session=roof');
  const search = page.getByRole('textbox', { name: 'Search workspace content' });
  await search.fill('lantern');
  await expect(page.getByText('Lantern of ws-solar')).toBeVisible();
  await picker(page).click();
  await options(page).filter({ hasText: 'Garden' }).click();
  await expect(picker(page)).toContainText('Garden');
  await search.fill('lantern');
  await search.focus();
  await expect(page.getByText('Lantern of ws-garden')).toBeVisible();
  await expect(page.getByText('Lantern of ws-solar')).toHaveCount(0);
});
