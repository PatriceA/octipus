import type { WebSocketRoute } from '@playwright/test';
import { ADMIN_STATE, composer, expect, newChat, say, test, working } from './fixtures';

/** What the scripted model answers is in model-script.json. */
test.use({ storageState: ADMIN_STATE });

test('an answer is still there after a reload', async ({ page }) => {
  await newChat(page);
  await say(page, 'Greet me');
  await expect(page.getByText('Hello from the scripted model.')).toBeVisible();
  await page.reload();
  await expect(page.getByText('Greet me', { exact: true }).last()).toBeVisible();
  await expect(page.getByText('Hello from the scripted model.')).toHaveCount(1);
});

test('a tool waits for approval in the open page: allowed it runs, denied it does not', async ({ page }) => {
  await newChat(page);
  const allow = page.getByRole('button', { name: 'Allow', exact: true });

  await say(page, 'Ask for the service manager');
  await expect(allow).toBeVisible();
  await allow.click();
  await expect(page.getByText('The command was started.')).toBeVisible();
  await expect(allow).toBeHidden();

  await say(page, 'Ask for the service manager again');
  await page.getByRole('button', { name: 'Deny', exact: true }).click();
  await expect(page.getByText('The command was refused.')).toBeVisible();
  await expect(allow).toBeHidden();
});

test('an approval that waits survives a reload and goes away when the agent is stopped', async ({ page }) => {
  await newChat(page);
  const allow = page.getByRole('button', { name: 'Allow', exact: true });
  await say(page, 'Ask for the service manager');
  await expect(allow).toBeVisible();
  await page.reload();
  await expect(allow).toBeVisible();
  await say(page, '/stop');
  await expect(allow).toBeHidden();
  await page.reload();
  await expect(composer(page)).toBeVisible();
  await expect(allow).toBeHidden();
});

test('/stop ends a running answer, and the chat goes on', async ({ page }) => {
  await newChat(page);
  await say(page, 'Think for a long time');
  await expect(working(page)).toBeVisible();
  await say(page, '/stop');
  await expect(working(page)).toBeHidden();
  await say(page, 'Greet me');
  await expect(page.getByText('Hello from the scripted model.')).toBeVisible();
  await expect(page.getByText('This answer came too late.')).toHaveCount(0);
});

test('an answer that arrives while the connection is down shows once it is back', async ({ page, context }) => {
  // Offline mode leaves open sockets alone, so the test closes them itself.
  let online = true;
  const sockets: WebSocketRoute[] = [];
  await page.routeWebSocket(/\/gateway/, (socket) => {
    if (!online) return void socket.close();
    socket.connectToServer();
    sockets.push(socket);
  });
  await newChat(page);
  await say(page, 'Answer after a while');
  await expect(working(page)).toBeVisible();
  online = false;
  await context.setOffline(true);
  for (const socket of sockets) await socket.close();
  // The model answers after 4 seconds, in the middle of the break.
  await page.waitForTimeout(6_000);
  await expect(page.getByText('The answer after the break.')).toHaveCount(0);
  online = true;
  await context.setOffline(false);
  await expect(page.getByText('The answer after the break.')).toBeVisible({ timeout: 30_000 });
  await expect(page.getByText('The answer after the break.')).toHaveCount(1);
});
