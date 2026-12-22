import { test, expect } from './fixtures/auth';
import { json } from './fixtures/api-stubs';
import { stubGateway } from './fixtures/gateway';

const sessions = { sessions: [{ id: 'sess-2', title: 'Second chat', channelType: 'web', status: 'active', messageCount: 1, updatedAt: '2026-10-15T10:00:00Z' }] };
const desk = { observedAt: new Date().toISOString(), total: 1, warnings: [], sessions: [{ id: 'sess-2', title: 'Second chat', state: 'idle', activity: 'No active run is recorded.', outcome: null, next: null, updatedAt: '2026-10-15T10:00:00Z', plan: null, pipelineId: null, events: [] }] };

test('dashboard resumes the selected conversation', async ({ authenticatedPage: page }) => {
  await stubGateway(page);
  await page.route('**/api/sessions?*', route => json(route, 200, sessions));
  await page.route('**/api/sessions/desk', route => json(route, 200, desk));
  await page.route('**/api/sessions/sess-2/messages**', route => json(route, 200, { messages: [{ id: 'm2', role: 'user', content: 'Continue our launch plan', createdAt: '2026-10-15T10:00:00Z' }] }));
  await page.goto('/?view=project');
  await page.locator('.desk-session').getByRole('link', { name: 'Open session', exact: true }).click();
  await expect(page).toHaveURL(/\/chat\?session=sess-2$/);
  await expect(page.getByText('Continue our launch plan', { exact: true })).toBeVisible();
  const nav = page.getByRole('navigation', { name: 'Workspace dock' });
  await expect(nav.getByRole('link', { name: 'Sessions' })).toHaveAttribute('aria-current', 'page');
  await page.setViewportSize({ width: 390, height: 844 });
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  await page.screenshot({ path: '/tmp/octipus-work-flow-mobile.png' });
});

test('dashboard distinguishes failed loading from an empty history and can retry', async ({ authenticatedPage: page }) => {
  await stubGateway(page);
  let failed = true;
  await page.route('**/api/sessions/desk', route => json(route, failed ? 400 : 200, failed ? { error: 'Unavailable' } : desk));
  await page.goto('/?view=project');
  await expect(page.getByText('Workspace status is unavailable.')).toBeVisible();
  await expect(page.getByText('Your conversations will appear here.')).toHaveCount(0);
  failed = false;
  await page.getByRole('button', { name: 'Retry', exact: true }).click();
  await expect(page.locator('.desk-session').getByRole('link', { name: 'Open session', exact: true })).toBeVisible();
});

for (const kind of ['shared', 'remote'] as const) {
  test(`${kind} workspace navigation stays within supported work surfaces`, async ({ authenticatedPage: page }) => {
    await stubGateway(page);
    await page.addInitScript(() => localStorage.setItem('octipus.activeWorkspace', 'space-flow'));
    if (kind === 'shared') {
      await page.route('**/api/spaces', route => json(route, 200, { spaces: [{ id: 'space-flow', name: 'Team studio', slug: 'studio', role: 'editor', memberCount: 2, archivedAt: null, funding: 'own' }] }));
    } else {
      await page.route('**/api/remote-spaces', route => json(route, 200, { remoteSpaces: [{ id: 'space-flow', hostInstanceId: 'host-1', hostBadge: '[B:abcd1234]', hostFingerprint: 'abcd', hostUrl: 'https://host.example', spaceId: 'host-space', spaceName: 'Remote studio', role: 'editor', memberHandle: 'me', joinedAt: '2026-10-15T10:00:00Z', leftAt: null, link: 'up' }], pendingLeaves: [] }));
    }
    await page.goto('/tasks');
    await expect(page.getByRole('button', { name: /Switch workspace:.*studio/i })).toBeVisible();
    await page.getByRole('button', { name: 'Open Octipus launcher' }).click();
    const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
    const search = launcher.getByRole('searchbox');
    await search.fill('Rooms');
    await expect(launcher.getByRole('link', { name: 'Rooms', exact: true })).toBeVisible();
    await search.fill('Documents');
    await expect(launcher.getByRole('link', { name: 'Documents', exact: true })).toHaveCount(kind === 'remote' ? 0 : 1);
    await search.fill('To-dos');
    await expect(launcher.getByRole('link', { name: 'To-dos', exact: true })).toHaveAttribute('href', '/tasks');
  });
}
