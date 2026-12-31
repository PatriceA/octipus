import { expect, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';

test('on a phone a request shows all of what it asks above its buttons', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  const gateway = await stubGateway(page);
  gateway.setPending({ requests: [{ requestId: 'p1', toolId: 'shell', action: 'execute', toolName: 'shell', args: { command: 'ls' }, sessionId: 's1' }] });
  await page.goto('/agents');
  const asks = page.getByRole('paragraph').filter({ hasText: 'shell · execute' });
  await expect(asks).toBeVisible();
  expect(await asks.evaluate(element => element.scrollWidth <= element.clientWidth)).toBe(true);
  // All at one moment: the banner slides in.
  const gaps = await asks.evaluate(element => {
    const { bottom } = element.getBoundingClientRect();
    return [...document.querySelectorAll('button')].filter(button => ['Details', 'Allow', 'Deny'].includes(button.textContent!.trim()))
      .map(button => button.getBoundingClientRect().top - bottom);
  });
  expect(gaps).toHaveLength(3);
  expect(Math.min(...gaps)).toBeGreaterThanOrEqual(0);
});

test('a request shows every digit of a large number', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  // As the server sends it: a whole number that JavaScript would round goes out as text.
  gateway.setPending({ requests: [{ requestId: 'p1', toolId: 'crm', action: 'delete', toolName: 'crm__delete', args: { id: '9007199254740993', list: ['9007199254740995', 7] }, sessionId: 's1' }] });
  await page.goto('/agents');
  await page.getByRole('button', { name: 'Details' }).click();
  await expect(page.getByText('9007199254740993', { exact: true })).toBeVisible();
  await expect(page.getByText(/9007199254740995/)).toBeVisible();
});
