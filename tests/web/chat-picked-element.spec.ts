import { selectChatSession } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';

const PNG = 'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=';

/** An element picked in the browser extension reaches the composer when the person takes it. */
test('a picked element is added to the message only on request', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  await page.route('**/api/sessions/sess-1/messages**', route => route.fulfill({ json: { messages: [] } }));
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  await expect.poll(() => gateway.subscribed()).toBe(1);
  const input = page.getByPlaceholder(/send a message/i).first();
  const element = { type: 'browser.element', url: 'https://shop.example/cart', title: 'Cart', selector: '#pay',
    html: '<button id="pay">``` Pay</button>', styles: 'color: red;', screenshot: PNG };
  const card = page.getByRole('region', { name: 'Picked element' });

  gateway.send(element);
  await expect(card).toContainText('Element picked on Cart');
  await expect(input).toHaveValue('');
  await page.getByRole('button', { name: 'Dismiss' }).click();
  await expect(card).toHaveCount(0);
  await expect(input).toHaveValue('');

  gateway.send(element);
  await page.getByRole('button', { name: 'Add to message' }).click();
  await expect(card).toHaveCount(0);
  // The page's backticks do not end the fence around them.
  await expect(input).toHaveValue(/Element picked on https:\/\/shop\.example\/cart[\s\S]*````html\n<button id="pay">``` Pay<\/button>\n````[\s\S]*color: red;/);
  await expect(page.getByRole('button', { name: 'Remove element.png' })).toBeVisible();
});
