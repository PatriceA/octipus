import { test, expect } from './fixtures/auth';

const reason = 'This reference could not be read. Save the access token for it as a secret named OP_SERVICE_ACCOUNT_TOKEN';

test('a reference that cannot be read is explained when a secret is added or rotated', async ({ authenticatedPage: page }) => {
  const saved: unknown[] = [];
  await page.route('**/api/vault**', async route => {
    const request = route.request();
    if (request.method() === 'GET') {
      return route.fulfill({ json: { credentials: [{ id: 'v1', name: 'weather', credentialType: 'api_key', scope: 'user', createdAt: '2026-12-01T10:00:00Z', tags: [], allowedSkills: [], allowedAgents: [], accessCount: '0' }] } });
    }
    saved.push([new URL(request.url()).pathname, (request.postDataJSON() as { value: string }).value]);
    return saved.length < 3 ? route.fulfill({ status: 400, json: { error: reason } }) : route.fulfill({ json: { success: true } });
  });
  await page.goto('/secrets');
  await page.getByRole('button', { name: /add secret/i }).first().click();
  await expect(page.getByText('op://vault/item/field')).toBeVisible();
  await page.getByLabel(/^name$/i).fill('other');
  await page.getByLabel('Value', { exact: true }).fill('op://a/b/c');
  await page.getByRole('dialog').getByRole('button', { name: /add|save/i }).last().click();
  await expect(page.getByText(reason)).toBeVisible();
  await page.keyboard.press('Escape');

  await page.getByTitle('Rotate').click();
  const dialog = page.getByRole('dialog', { name: 'Rotate Secret' });
  await dialog.getByLabel('New Value').fill('op://a/b/c');
  await dialog.getByRole('button', { name: 'Rotate' }).click();
  await expect(dialog.getByRole('alert')).toHaveText(reason);
  await dialog.getByRole('button', { name: 'Rotate' }).click();
  await expect(dialog).toHaveCount(0);
  expect(saved.at(-1)).toEqual(['/api/vault/v1/rotate', 'op://a/b/c']);
});
