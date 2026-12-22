import { FULLSTACK, expect, test } from './fixtures/auth';

test('launcher limits pins and remembers them across reloads', async ({ authenticatedPage: page }) => {
  await page.goto('/settings?tab=appearance');
  const open = page.getByRole('button', { name: 'Open Octipus launcher' });
  await open.click();
  const dialog = page.getByRole('dialog', { name: 'Octipus launcher' });
  const pinned = dialog.getByRole('region', { name: 'Pinned destinations' });
  const search = dialog.getByRole('searchbox');
  await dialog.getByRole('button', { name: 'Manage shortcuts' }).click();
  await expect(pinned.getByRole('link')).toHaveCount(3);

  for (const title of ['Notes', 'Appearance', 'Activity']) {
    await search.fill(title);
    await dialog.getByRole('button', { name: `More actions for ${title}`, exact: true }).click();
    await dialog.getByRole('button', { name: `Pin ${title}`, exact: true }).click();
  }
  await search.fill('Profile');
  const profile = dialog.getByRole('button', { name: 'Pin Profile', exact: true });
  await dialog.getByRole('button', { name: 'More actions for Profile', exact: true }).click();
  await expect(profile).toBeDisabled();
  await search.clear();
  await expect(pinned.getByRole('link')).toHaveCount(6);
  await pinned.getByRole('button', { name: 'More actions for Today', exact: true }).click();
  await pinned.getByRole('button', { name: 'Unpin Today', exact: true }).click();
  await search.fill('Profile');
  await dialog.getByRole('button', { name: 'More actions for Profile', exact: true }).click();
  await profile.click();
  await page.reload();
  await open.click();
  await dialog.getByRole('button', { name: 'Manage shortcuts' }).click();
  await expect(pinned.getByRole('link')).toHaveCount(6);
  await expect(pinned.getByRole('link', { name: 'Profile' })).toBeVisible();
  await expect(pinned.getByRole('link', { name: 'Today' })).toHaveCount(0);
});

test('launcher recents deduplicate titles, restore deep links, and can be hidden', async ({ authenticatedPage: page }) => {
  await page.goto('/settings?tab=appearance');
  await page.goto('/settings?tab=notifications');
  const open = page.getByRole('button', { name: 'Open Octipus launcher' });
  const dialog = page.getByRole('dialog', { name: 'Octipus launcher' });
  const recent = dialog.getByRole('region', { name: 'Recent destinations' });
  await open.click();
  await expect(recent.getByRole('link', { name: 'Notifications', exact: true })).toBeVisible();
  await page.goto('/settings?tab=appearance&from=launcher#workspace-layout');
  await open.click();
  await expect(recent.getByRole('link', { name: 'Appearance' })).toHaveAttribute('href', '/settings?tab=appearance&from=launcher#workspace-layout');
  await expect(recent.getByRole('link', { name: 'Notifications', exact: true })).toHaveCount(1);

  await recent.getByRole('button', { name: 'Hide recents' }).click();
  await page.reload();
  await open.click();
  await expect(recent.getByRole('link')).toHaveCount(0);
  await recent.getByRole('button', { name: 'Show recents' }).click();
  await recent.getByRole('link', { name: 'Notifications', exact: true }).click();
  await expect(page).toHaveURL(/\/settings\?tab=notifications$/);
});

test('launcher search can open the new-note command from the keyboard', async ({ authenticatedPage: page }) => {
  await page.goto('/settings?tab=appearance');
  await page.getByRole('button', { name: 'Open Octipus launcher' }).click();
  const dialog = page.getByRole('dialog', { name: 'Octipus launcher' });
  const search = dialog.getByRole('searchbox');
  await search.fill('new note');
  await expect(dialog.getByRole('button', { name: 'New note', exact: true })).toBeVisible();
  await search.press('Enter');
  await expect(page).toHaveURL(/\/notes$/);
  await expect(page.getByTestId('note-editor')).toBeVisible();
});

test('unavailable pins can be removed without exposing the disabled page', async ({ authenticatedPage: page }) => {
  test.skip(!!FULLSTACK, 'Changes plugin availability in the browser fixture');
  let installed = true;
  await page.route('**/api/plugin-ui', route => route.fulfill({
    json: { pages: installed ? [{ plugin: 'test-plugin', path: 'report', title: 'Private report' }] : [], dashboards: [] },
  }));
  await page.goto('/settings?tab=appearance');
  const dialog = page.getByRole('dialog', { name: 'Octipus launcher' });
  const open = page.getByRole('button', { name: 'Open Octipus launcher' });
  const pins = dialog.getByRole('region', { name: 'Pinned destinations' });
  await open.click();
  await dialog.getByRole('searchbox').fill('Private report');
  await dialog.getByRole('button', { name: 'More actions for Private report', exact: true }).click();
  await dialog.getByRole('button', { name: 'Pin Private report', exact: true }).click();

  installed = false;
  await page.reload();
  await open.click();
  await dialog.getByRole('button', { name: 'Manage shortcuts' }).click();
  await expect(pins.getByText('Private report')).toHaveCount(0);
  await pins.getByRole('button', { name: 'Remove unavailable shortcut 1' }).click();
  await expect(pins.getByText('Unavailable shortcut')).toHaveCount(0);
  await dialog.getByRole('searchbox').fill('todos');
  await expect(dialog.getByRole('link', { name: 'To-dos', exact: true })).toBeVisible();
});

test('only an explicit launcher choice records an inherited route in the new workspace', async ({ authenticatedPage: page }) => {
  test.skip(!!FULLSTACK, 'Provides two personal workspaces in the browser fixture');
  await page.route('**/api/me/workspaces', route => route.fulfill({
    json: { workspaces: [
      { id: 'ws-1', userId: 'e2e-user-id', slug: 'default', name: 'Default', isDefault: true },
      { id: 'ws-2', userId: 'e2e-user-id', slug: 'second', name: 'Second workspace', isDefault: false },
    ] },
  }));
  await page.goto('/settings?tab=appearance');
  await page.getByRole('button', { name: 'Switch workspace: default' }).click();
  await page.getByRole('button', { name: /Second workspace second/ }).click();
  await expect(page.getByRole('button', { name: 'Switch workspace: Second workspace' })).toBeVisible();

  const open = page.getByRole('button', { name: 'Open Octipus launcher' });
  const dialog = page.getByRole('dialog', { name: 'Octipus launcher' });
  const recent = dialog.getByRole('region', { name: 'Recent destinations' });
  await open.click();
  await expect(recent.getByRole('link', { name: 'Appearance' })).toHaveCount(0);
  await dialog.getByRole('searchbox').fill('Appearance');
  await dialog.getByRole('searchbox').press('Enter');
  await open.click();
  await expect(recent.getByRole('link', { name: 'Appearance' })).toHaveAttribute('href', '/settings?tab=appearance');
});
