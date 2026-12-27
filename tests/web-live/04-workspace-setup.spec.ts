import type { Page } from '@playwright/test';
import { ADMIN_STATE, expect, newChat, say, test } from './fixtures';

/** The setup of a workspace, and that its instructions reach the model: model-script.json answers by what the request carries. */
test.use({ storageState: ADMIN_STATE });

const RULE = 'Always greet with ahoy.';
const instructions = (page: Page) => page.getByRole('textbox', { name: 'Instructions' });
const menu = async (page: Page) => {
  await page.getByRole('button', { name: /Switch workspace/ }).click();
  return page.getByRole('dialog', { name: 'Workspaces' });
};

test('saved instructions reach a new chat of their workspace, and no other', async ({ page }) => {
  await page.goto('/');
  const picker = await menu(page);
  await picker.getByRole('button', { name: 'create workspace…' }).click();
  await picker.getByPlaceholder('my-project').fill('harbour');
  await picker.getByPlaceholder('My Project').fill('Harbour');
  await picker.getByRole('button', { name: 'create', exact: false }).click();
  await expect(page.getByRole('heading', { name: 'Harbour', level: 1 })).toBeVisible();

  await page.getByRole('link', { name: 'Workspace setup' }).click();
  await expect(instructions(page)).toHaveValue('');
  await instructions(page).fill(RULE);
  await page.getByRole('button', { name: 'Save', exact: true }).click();
  await expect(page.getByText('Saved. New conversations use it.')).toBeVisible();
  await page.reload();
  await expect(instructions(page)).toHaveValue(RULE);
  await expect(page.getByText('Unsaved changes.')).toHaveCount(0);

  await newChat(page);
  await say(page, 'Which greeting is right here?');
  await expect(page.getByText('Ahoy, as this workspace asks.')).toBeVisible();

  await (await menu(page)).getByTestId('my-workspaces').getByRole('button').filter({ hasText: '[default]' }).click();
  await newChat(page);
  await say(page, 'Which greeting is right here?');
  await expect(page.getByText('No workspace rule about greetings.')).toBeVisible();
});
