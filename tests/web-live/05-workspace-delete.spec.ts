import type { Page } from '@playwright/test';
import { ADMIN_STATE, expect, newChat, say, test, working } from './fixtures';

/** Deleting a workspace on the real server, while a chat in it is being answered. */
test.use({ storageState: ADMIN_STATE });

const picker = (page: Page) => page.getByRole('button', { name: /Switch workspace/ });
const menu = async (page: Page) => {
  await picker(page).click();
  return page.getByRole('dialog', { name: 'Workspaces', exact: true });
};

test('a deleted workspace is gone with its chats, and the default one goes on', async ({ page }) => {
  await page.goto('/');
  const list = await menu(page);
  await list.getByRole('button', { name: 'create workspace…' }).click();
  await list.getByPlaceholder('my-project').fill('lighthouse');
  await list.getByPlaceholder('My Project').fill('Lighthouse');
  await list.getByRole('button', { name: 'create', exact: false }).click();
  await expect(page.getByRole('heading', { name: 'Lighthouse', level: 1 })).toBeVisible();
  await newChat(page);
  await say(page, 'Greet me');
  await expect(page.getByText('Hello from the scripted model.')).toBeVisible();
  const chat = page.url();
  await say(page, 'Think for a long time');
  await expect(working(page)).toBeVisible();

  await (await menu(page)).getByRole('button', { name: 'delete Lighthouse…' }).click();
  const dialog = page.getByRole('dialog', { name: 'Delete Lighthouse?' });
  await expect(dialog.getByRole('region', { name: 'What is deleted' })).toContainText('1 chat with its messages');
  await expect(dialog.getByRole('region', { name: 'Running work is stopped' })).toContainText('1 chat');
  await dialog.getByRole('textbox').fill('Lighthouse');
  await dialog.getByRole('button', { name: 'Delete workspace' }).click();
  await expect(page.getByTestId('workspace-notice')).toHaveText('Deleted Lighthouse.', { timeout: 30_000 });
  await expect(picker(page)).not.toContainText('Lighthouse');

  await page.goto(chat);
  await expect(page.getByText('Hello from the scripted model.')).toHaveCount(0);
  await expect((await menu(page)).getByTestId('my-workspaces')).not.toContainText('Lighthouse');
  await page.keyboard.press('Escape');
  await newChat(page);
  await say(page, 'Greet me');
  await expect(page.getByText('Hello from the scripted model.')).toBeVisible();
});
