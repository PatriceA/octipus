import { execFileSync } from 'node:child_process';
import { expect, test as base, type Page } from '@playwright/test';

export { expect };

export const ADMIN = { username: 'admin', email: 'admin@example.com', password: 'Correct-horse-9' };

/** The admin's signed-in browser state, written by the first spec. */
export const ADMIN_STATE = 'test-results/live-admin.json';

/** The scripted model provider as the server under test reaches it, without `/v1`. */
export const modelUrl = (process.env.OCTIPUS_LIVE_MODEL_URL ?? '').replace(/\/v1$/, '');

/** Whether the server counts the browser as another machine (the Docker image). */
export const remoteServer = process.env.OCTIPUS_LIVE_REMOTE === '1';

/** The first-account setup code the server under test wrote to its log. */
export function setupCode(): string {
  const log = execFileSync('bash', [process.env.OCTIPUS_LIVE_SERVER ?? '', 'log'], { encoding: 'utf8' });
  const codes = [...log.matchAll(/setup_code"?[:=]\s*"?([A-Z0-9]{5}-[A-Z0-9]{5})/g)].map((m) => m[1]);
  expect(codes.length, 'the server logged a setup code').toBeGreaterThan(0);
  return codes[codes.length - 1];
}

/** An error of the page's own code fails the test it happens in. */
export const test = base.extend<{ noPageErrors: void }>({
  noPageErrors: [async ({ page }, use) => {
    const errors: string[] = [];
    page.on('pageerror', (error) => errors.push(error.message));
    await use();
    expect(errors, 'uncaught errors in the page').toEqual([]);
  }, { auto: true }],
});

export const composer = (page: Page) => page.getByPlaceholder('Send a message or change direction...');

/** The line above the message field while an answer is being made. */
export const working = (page: Page) =>
  page.getByRole('region', { name: 'Chat activity' }).getByText(/^Working/);

export async function newChat(page: Page): Promise<void> {
  await page.goto('/chat?new=1');
  await page.getByRole('button', { name: 'Create Session', exact: true }).click();
  await expect(composer(page)).toBeVisible();
  await page.waitForURL(/[?&]session=/);
}

export async function say(page: Page, text: string): Promise<void> {
  await composer(page).fill(text);
  await page.getByTitle('Send message').click();
}

export async function signIn(page: Page, password = ADMIN.password): Promise<void> {
  await page.getByLabel('username').fill(ADMIN.username);
  await page.getByLabel('password', { exact: true }).fill(password);
  await page.locator('form button[type="submit"]').click();
}
