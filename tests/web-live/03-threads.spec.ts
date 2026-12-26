import type { Page } from '@playwright/test';
import { ADMIN_STATE, expect, test } from './fixtures';

/** Light threads from the project home, run by the real dispatcher. Companion supervision is off in a new install. */
test.use({ storageState: ADMIN_STATE });
// The dispatcher looks for work every 5 seconds.
test.setTimeout(90_000);

const threads = (page: Page) => page.getByRole('region', { name: 'Threads' });
const group = (page: Page, name: string) => threads(page).getByRole('region', { name });

async function start(page: Page, title: string, request: string) {
  await page.goto('/?view=project');
  await page.getByRole('button', { name: 'New thread' }).click();
  await page.getByRole('textbox', { name: 'What should be done?' }).fill(request);
  await page.getByRole('textbox', { name: 'Title (optional)' }).fill(title);
  await page.getByRole('button', { name: 'Start thread' }).click();
  await expect(threads(page).getByRole('status').filter({ hasText: `“${title}” is started.` })).toBeVisible();
}

/** The list refreshes every 30 seconds; a reload does not wait for that. */
async function until(page: Page, name: string, title: string) {
  await expect(async () => {
    await page.reload();
    await expect(group(page, name).getByText(title, { exact: true })).toBeVisible({ timeout: 3_000 });
  }).toPass({ timeout: 45_000 });
}

async function choose(page: Page, title: string, action: string) {
  await threads(page).getByRole('button', { name: `More actions: ${title}` }).click();
  await page.getByRole('menuitem', { name: action }).click();
}

test('a thread runs, waits for a review, and its owner marks it done', async ({ page }) => {
  await start(page, 'Say hello', 'Greet me');
  await until(page, 'Ready for review', 'Say hello');
  await threads(page).getByRole('link', { name: 'Say hello', exact: true }).click();
  await expect(page.getByText('Hello from the scripted model.')).toBeVisible();

  await page.goto('/?view=project');
  await choose(page, 'Say hello', 'Mark as done');
  await expect(threads(page).getByText('“Say hello” is done.')).toBeVisible();
  await page.reload();
  await expect(threads(page)).toBeVisible();
  await expect(group(page, 'Ready for review')).toHaveCount(0);
  await threads(page).locator('summary').click();
  await expect(threads(page).getByRole('listitem').filter({ hasText: 'Say hello' })).toBeVisible();
});

test('cancelling a working thread stops its answer', async ({ page }) => {
  await start(page, 'Think it over', 'Think for a long time');
  const link = threads(page).getByRole('link', { name: 'Open it' });
  const session = await link.getAttribute('href');
  // Working, not only queued: the answer is being made.
  await expect(async () => {
    await page.reload();
    await expect(group(page, 'Working').getByRole('listitem').filter({ hasText: 'Think it over' })).toBeVisible({ timeout: 3_000 });
    await expect(threads(page).getByText('Queued', { exact: true })).toHaveCount(0);
  }).toPass({ timeout: 30_000 });

  await choose(page, 'Think it over', 'Cancel thread…');
  await page.getByRole('dialog').getByRole('button', { name: 'Cancel thread' }).click();
  await expect(threads(page).getByText('“Think it over” is cancelled.')).toBeVisible();
  // Longer than the answer takes.
  await page.waitForTimeout(22_000);
  await page.goto(session ?? '');
  await expect(page.getByText('Think for a long time').last()).toBeVisible();
  await expect(page.getByText('This answer came too late.')).toHaveCount(0);
});

test('a thread becomes a goal, which its owner cannot simply mark done', async ({ page }) => {
  await start(page, 'Greet again', 'Greet me');
  await until(page, 'Ready for review', 'Greet again');
  await choose(page, 'Greet again', 'Turn into a goal…');
  const dialog = page.getByRole('dialog');
  await dialog.getByRole('textbox', { name: 'Desired outcome' }).fill('A friendly greeting');
  await dialog.getByRole('textbox', { name: /^How to tell it is done/ }).fill('It says hello');
  await dialog.getByRole('button', { name: 'Turn into a goal' }).click();
  await expect(threads(page).getByText('“Greet again” is a goal now.')).toBeVisible();
  await expect(threads(page).getByRole('button', { name: 'More actions: Greet again' })).toHaveCount(0);
  await threads(page).getByRole('link', { name: 'Goal details: Greet again' }).click();
  await expect(page.getByText('It says hello')).toBeVisible();
});
