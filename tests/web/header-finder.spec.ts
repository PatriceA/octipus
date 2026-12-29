import { json } from './fixtures/api-stubs';
import { expect, STUB_USER, test } from './fixtures/auth';

test('workspace search puts existing work first and opens a guide by keyboard', async ({ authenticatedPage: page }) => {
  await page.route('**/api/search?**', route => json(route, 200, { results: [
    { type: 'session', id: 'existing', title: 'Budget review', subtitle: 'December', href: '/chat?session=existing' },
  ] }));
  await page.goto('/');
  const input = page.getByRole('textbox', { name: 'Search workspace content' });
  await input.fill('budget');
  const existing = page.getByRole('button', { name: /Budget review/ });
  await expect(existing).toBeVisible();
  await input.press('ArrowDown');
  await expect(existing).toBeFocused();
  await existing.press('Escape');
  await expect(existing).toBeHidden();
  await input.fill("find last month's report");
  const help = page.getByRole('button', { name: /Help Start a session or find earlier work/ });
  await help.press('Enter');
  const dialog = page.getByRole('dialog', { name: 'Help', exact: true });
  await expect(dialog).toBeVisible();
  await expect(dialog.getByText('Start a session or find earlier work', { exact: true })).toBeVisible();
});

test('workspace search keeps accessible pages available during a search error', async ({ authenticatedPage: page }) => {
  await page.route('**/api/auth/me', route => json(route, 200, { ...STUB_USER, isAdmin: false }));
  await page.route('**/api/search?**', route => json(route, 403, { error: 'Denied' }));
  await page.goto('/');
  const input = page.getByRole('textbox', { name: 'Search workspace content' });
  await input.fill('users');
  await expect(page.getByText(/Couldn’t search workspace content/)).toBeVisible();
  await expect(page.getByRole('button', { name: 'Open Users' })).toHaveCount(0);
  await input.fill('documents');
  await page.getByRole('button', { name: 'Open Documents', exact: true }).click();
  await expect(page).toHaveURL(/\/documents$/);
});

test('a remote search never queries or writes local work', async ({ authenticatedPage: page }) => {
  await page.route('**/api/remote-spaces', route => json(route, 200, { remoteSpaces: [{ id: 'far', spaceName: 'Far away', hostBadge: 'other.example', role: 'editor' }] }));
  await page.addInitScript(() => localStorage.setItem('octipus.activeWorkspace', 'far'));
  const requests: string[] = [];
  await page.route('**/api/search?**', route => { requests.push(route.request().url()); return json(route, 200, { results: [] }); });
  await page.goto('/');
  await expect(page.getByRole('button', { name: /Switch workspace/ })).toContainText('Far away');
  await page.clock.install();
  await page.getByRole('textbox', { name: 'Search workspace content' }).fill('notes');
  await expect(page.getByText(/In a remote space/)).toBeVisible();
  await page.clock.fastForward(1000);
  await expect(page.getByTestId('search-add-todo')).toHaveCount(0);
  await expect(page.getByTestId('search-capture-note')).toHaveCount(0);
  expect(requests).toEqual([]);
});

test('search reveals a new page when a side window fills the phone', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto('/settings?tab=appearance');
  await page.getByRole('button', { name: 'Open Octipus launcher' }).click();
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  await launcher.getByRole('searchbox').fill('documents');
  await launcher.getByRole('button', { name: 'Open Documents beside', exact: true }).click();
  await page.setViewportSize({ width: 390, height: 844 });
  await expect(page.getByRole('region', { name: 'Documents pane' })).toBeVisible();
  const search = page.getByRole('textbox', { name: 'Search workspace content' });
  await search.fill('activity');
  await page.getByRole('button', { name: 'Open Activity', exact: true }).click();
  await expect(page.getByRole('heading', { name: 'Activity', exact: true })).toBeVisible();
  await search.fill('sessions');
  await page.getByRole('button', { name: 'Open Sessions', exact: true }).first().click();
  await expect(page.getByRole('searchbox', { name: 'Search sessions' })).toBeVisible();
});
