import { expect, STUB_USER, test } from './fixtures/auth';
import { json, workspaceProject } from './fixtures/api-stubs';

test('sample tasks include a verifiable finance draft and keep edits in chat', async ({ authenticatedPage: page }) => {
  const writes: string[] = [];
  page.on('request', request => {
    if (request.method() === 'POST' && request.url().endsWith('/api/sessions')) writes.push(request.url());
  });
  await page.route('**/api/onboarding', route => json(route, 200, { isAdmin: false, heartbeat: {}, models: { chatAssigned: true } }));
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto('/onboarding?view=examples');
  const sample = page.getByRole('link', { name: 'Open sample draft' });
  await expect(sample).toBeVisible();
  await page.getByText('Check the expected result').click();
  await expect(page.getByText(/net overspend is €1,500/)).toBeVisible();
  const file = page.getByRole('link', { name: 'Sample Actuals.csv' });
  expect(decodeURIComponent(await file.getAttribute('href') ?? '')).toContain('Marketing,12000');
  const monthly = page.getByRole('link', { name: 'Open monthly report draft' });
  const prompt = new URL(await monthly.getAttribute('href') ?? '', page.url()).searchParams.get('prompt');
  expect(prompt).toContain('Stop and flag missing inputs');
  await page.getByRole('link', { name: 'Office work' }).click();
  await expect(page.getByRole('heading', { name: 'Turn meeting notes into a checklist' })).toBeVisible();
  await expect(monthly).toHaveCount(0);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  await sample.click();
  await expect(page.getByRole('button', { name: 'Create Session' })).toBeVisible();
  expect(writes).toEqual([]);
});

test('a missing model keeps sample checks available without offering chat', async ({ authenticatedPage: page }) => {
  await page.route('**/api/onboarding', route => json(route, 200, { isAdmin: false, heartbeat: {}, models: { chatAssigned: false } }));
  await page.goto('/onboarding?view=examples&task=people');
  await expect(page.getByText(/A chat model is needed/)).toBeVisible();
  await expect(page.getByRole('link', { name: 'Open sample draft' })).toHaveCount(0);
  await page.getByText('Check the expected result').click();
  await expect(page.getByText(/75 minutes free/)).toBeVisible();
});

test('a member can practice without a model from Getting started', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.route('**/api/auth/me', route => json(route, 200, { ...STUB_USER, isAdmin: false, installModels: true }));
  await page.route('**/api/onboarding', route => json(route, 200, { isAdmin: false, heartbeat: {}, models: { chatAssigned: false } }));
  await page.route('**/api/me/workspaces/*/project', route => json(route, 200, workspaceProject(route.request().url().split('/').at(-2)!)));
  await page.goto('/onboarding');
  await expect(page.getByRole('heading', { name: 'Chat needs a model' })).toBeVisible();
  const sample = page.getByRole('link', { name: /Try a sample task/ });
  await expect(sample).toBeInViewport();
  await sample.focus();
  await page.keyboard.press('Enter');
  await expect(page.getByRole('heading', { name: 'Try a sample task' })).toBeFocused();
  await page.getByText('Check the expected result').click();
  await expect(page.getByText(/net overspend is €1,500/)).toBeVisible();
  await expect(page.getByRole('link', { name: 'Open monthly report draft' })).toHaveCount(0);
});
