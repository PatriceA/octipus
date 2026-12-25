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
      // It said where it is, and nothing was read in the workspace left behind.
      expect(asked).toEqual([]);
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
