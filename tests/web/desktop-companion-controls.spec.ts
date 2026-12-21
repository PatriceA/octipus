import { FULLSTACK, expect, test } from './fixtures/auth';
import { json } from './fixtures/api-stubs';

test.describe('desktop companion controls', () => {
  test.skip(!!FULLSTACK, 'Drives the saved settings revision through a browser fixture');

  test('a rejected revision keeps the companion available and an acknowledged disable survives reload', async ({ authenticatedPage: page }) => {
    let settings = { revision: 3, enabled: true, modelName: 'supervisor', supervisorSessionId: 'session-supervisor' };
    let conflict = true;
    const writes: unknown[] = [];
    await page.route('**/api/companion/settings', route => {
      if (route.request().method() === 'GET') return json(route, 200, settings);
      const body = route.request().postDataJSON();
      writes.push(body);
      if (conflict) return json(route, 409, { error: 'Companion settings changed' });
      settings = { ...settings, ...body.settings, revision: settings.revision + 1 };
      return json(route, 200, settings);
    });
    await page.goto('/settings?tab=appearance');
    await page.getByLabel('Workspace layout').selectOption('desktop');
    const control = page.getByRole('button', { name: 'Turn off companion and supervision' });
    const bubble = page.getByRole('button', { name: 'Open Octipus companion' });
    await expect(bubble).toBeVisible();

    await control.click();
    await expect(page.getByRole('alert')).toHaveText('Companion settings changed');
    await expect(bubble).toBeVisible();

    conflict = false;
    await control.click();
    await expect(page.getByText('Desktop companion is off here. Background supervision is off for this workspace.')).toBeVisible();
    await expect(bubble).toBeHidden();
    expect(writes.at(-1)).toMatchObject({ expectedRevision: 3, settings: { enabled: false, modelName: 'supervisor' } });

    await page.reload();
    await expect(page.getByRole('link', { name: 'Background supervision settings' })).toBeVisible();
    await expect(bubble).toBeHidden();
    await page.getByRole('button', { name: 'Restore desktop companion' }).click();
    await expect(bubble).toBeVisible();
    expect(writes).toHaveLength(2);
  });

  test('session updates and motion can be disabled while companion chat stays available', async ({ authenticatedPage: page }) => {
    await page.route('**/api/companion/settings', route => json(route, 200, {
      enabled: true, modelName: 'supervisor', supervisorSessionId: 'session-supervisor',
    }));
    await page.route('**/api/sessions/session-supervisor/messages?*', route => json(route, 200, { messages: [] }));
    const desks: string[] = [];
    page.on('request', request => {
      const url = new URL(request.url());
      if (url.pathname === '/api/sessions/desk' && url.search === '') desks.push(request.url());
    });
    await page.goto('/settings?tab=appearance');
    await page.getByLabel('Workspace layout').selectOption('desktop');
    await page.getByLabel('Animate companion').uncheck();
    await page.getByLabel('Show session updates in companion').uncheck();
    const bubble = page.getByRole('button', { name: 'Open Octipus companion' });
    await expect(bubble.locator('img')).toHaveAttribute('src', /\/still\.png$/);
    await bubble.click();
    const dialog = page.getByRole('dialog', { name: 'Octipus companion' });
    await expect(dialog.getByRole('textbox', { name: 'Message Companion' })).toBeVisible();
    expect(desks).toHaveLength(0);
  });
});
