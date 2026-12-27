import { test, expect } from './fixtures/auth';
import { json, stubAllDefaults } from './fixtures/api-stubs';

test('the calendar link is made, shown once, replaced and removed only after a confirmation', async ({ authenticatedPage: page }) => {
  await stubAllDefaults(page);
  let active = false;
  let made = 0;
  const writes: string[] = [];
  await page.route('**/api/me/calendar-feed', (route) => {
    const method = route.request().method();
    if (method === 'GET') {
      return json(route, 200, { active, createdAt: active ? '2026-03-01T09:00:00.000Z' : null, lastReadAt: null });
    }
    writes.push(method);
    active = method === 'POST';
    if (method === 'DELETE') return json(route, 200, { success: true });
    made += 1;
    return json(route, 200, { path: `/api/feeds/calendar/secret-${made}.ics`, url: null });
  });

  await page.goto('/settings?tab=calendar-feed');
  await expect(page.getByText('Anyone who has the link can read the titles and times')).toBeVisible();
  await page.getByRole('button', { name: 'Create link' }).click();
  const link = page.getByLabel('Your link. Copy it now: it is not shown again.');
  await expect(link).toHaveValue(/^http:\/\/[^/]+\/api\/feeds\/calendar\/secret-1\.ics$/);
  // The test server is on this computer: a calendar service cannot reach it.
  await expect(page.getByText('a service such as Google Calendar cannot reach it')).toBeVisible();
  await expect(page.getByText('Nothing has read it yet.')).toBeVisible();

  // It is not shown again.
  await page.reload();
  await expect(page.getByRole('button', { name: 'New link' })).toBeVisible();
  await expect(link).toHaveCount(0);

  await page.getByRole('button', { name: 'New link' }).click();
  await expect(page.getByText('Calendars that use the current link stop updating.')).toBeVisible();
  await page.getByRole('button', { name: 'Cancel' }).click();
  expect(writes).toEqual(['POST']);
  await page.getByRole('button', { name: 'New link' }).click();
  await page.getByRole('button', { name: 'Make a new link' }).click();
  await expect(link).toHaveValue(/secret-2\.ics$/);

  await page.getByRole('button', { name: 'Remove link' }).click();
  await page.getByRole('button', { name: 'Remove the link' }).click();
  await expect(page.getByRole('button', { name: 'Create link' })).toBeVisible();
  await expect(link).toHaveCount(0);
  expect(writes).toEqual(['POST', 'POST', 'DELETE']);
});

test('an installation with a public address gives that link', async ({ authenticatedPage: page }) => {
  await stubAllDefaults(page);
  await page.route('**/api/me/calendar-feed', (route) =>
    route.request().method() === 'GET'
      ? json(route, 200, { active: false, createdAt: null, lastReadAt: null })
      : json(route, 200, { path: '/api/feeds/calendar/s.ics', url: 'https://o.example/api/feeds/calendar/s.ics' }),
  );
  await page.goto('/settings?tab=calendar-feed');
  await page.getByRole('button', { name: 'Create link' }).click();
  await expect(page.getByLabel(/Your link/)).toHaveValue('https://o.example/api/feeds/calendar/s.ics');
  await expect(page.getByText('cannot reach it')).toHaveCount(0);
  await expect(page.getByText('not encrypted')).toHaveCount(0);
});
