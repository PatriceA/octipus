import { json, selectChatSession } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';

test('slash commands filter, complete, dismiss and preserve arguments', async ({ authenticatedPage: page }) => {
  await page.route('**/api/chat/commands', route => json(route, 200, { commands: [
    { name: 'help', description: 'List commands' },
    { name: 'compact', description: 'Summarize older context' },
    { name: 'clear', description: 'Reset context' },
  ] }));
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  const input = page.getByPlaceholder('Send a message or change direction...');
  const commands = page.getByRole('listbox', { name: 'Chat commands' });
  await input.fill('/');
  // The server's three, and the web client's own /btw after them.
  await expect(commands.getByRole('option')).toHaveCount(4);
  await expect(commands.getByRole('option').last()).toContainText('/btw');
  await input.press('ArrowDown');
  await input.press('Tab');
  await expect(input).toHaveValue('/compact ');
  await expect(commands).toHaveCount(0);
  await input.fill('/co');
  await expect(commands.getByRole('option')).toHaveCount(1);
  await commands.getByRole('option').click();
  await expect(input).toHaveValue('/compact ');
  await input.fill('/compact keep decisions');
  await expect(commands).toHaveCount(0);
  await input.fill('/');
  await input.press('Escape');
  await expect(commands).toHaveCount(0);
  await input.fill('text /');
  await expect(commands).toHaveCount(0);
});
