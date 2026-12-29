import { ADMIN, ADMIN_STATE, composer, expect, modelUrl, remoteServer, say, setupCode, signIn, test } from './fixtures';

/** An empty install: the first account, its model, and signing in again. */
test.describe.configure({ mode: 'serial' });

test('the first visitor becomes admin, sets up a model and gets an answer', async ({ page }) => {
  await page.goto('/');
  await page.waitForURL(/\/login/);
  await page.getByTestId('register-tab').click();
  await page.getByLabel('username').fill(ADMIN.username);
  await page.getByLabel('email').fill(ADMIN.email);
  await page.getByLabel('password', { exact: true }).fill(ADMIN.password);
  await page.getByLabel('confirm password').fill(ADMIN.password);
  // From outside the container the first account needs the logged setup code.
  const code = page.getByLabel('setup code');
  if (remoteServer) {
    await code.fill(setupCode());
  } else {
    await expect(code).toHaveCount(0);
  }
  await page.locator('form button[type="submit"]').click();
  await page.waitForURL((url) => url.pathname === '/');

  const guide = page.getByTestId('onboarding');
  await guide.getByRole('button', { name: 'Start with the basics' }).click();
  await guide.getByRole('radio', { name: /Local models with Ollama/ }).click();
  await guide.getByLabel(/Where Ollama runs/).fill(modelUrl);
  await guide.getByLabel(/^Ollama model/).fill('fake-model');
  await guide.getByRole('button', { name: 'See my plan' }).click();
  await guide.getByRole('button', { name: 'Go, set it up' }).click();
  const done = guide.getByRole('list', { name: 'What was done' });
  await expect(done).toBeVisible();
  await expect(done.locator('li:not([data-status="done"])')).toHaveCount(0);

  await guide.getByRole('link', { name: /Try your first chat|Ask something else/ }).click();
  await page.getByRole('button', { name: 'Create Session', exact: true }).click();
  await expect(composer(page)).toBeVisible();
  await say(page, 'Greet me');
  await expect(page.getByText('Hello from the scripted model.')).toBeVisible();
  await page.context().storageState({ path: ADMIN_STATE });
});

test('a wrong password is refused, the right one lets in, signing out ends it', async ({ page }) => {
  await page.goto('/login');
  await signIn(page, 'not-the-password');
  await expect(page.locator('form').getByText(/^! /)).toBeVisible();
  await expect(page).toHaveURL(/\/login/);

  await signIn(page);
  await page.waitForURL((url) => url.pathname === '/');
  await page.reload();
  await expect(page.getByRole('button', { name: /admin/ })).toBeVisible();

  await page.getByRole('button', { name: /admin/ }).click();
  await page.getByRole('button', { name: 'sign out' }).click();
  await page.waitForURL(/\/login/);
  await page.goto('/chat');
  await page.waitForURL(/\/login/);
});
