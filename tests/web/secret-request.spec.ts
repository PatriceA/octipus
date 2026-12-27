import { test, expect } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';

const ID = '5f0c9d3e-7a53-4b0c-9a55-0a3d9b0a1c11';
const ask = (connection: unknown = { id: 'weather', origin: 'https://api.weather.example', pathPrefix: '/v1', methods: ['GET'] }) => ({
  requestId: ID, sessionId: 's', kind: 'secret', summary: 'An agent asks for a secret: weather-key', question: 'For the forecast',
  secret: { name: 'weather-key', reason: 'For the forecast. Create it under Account, API keys.', replaces: false, connection },
});

test('a secret is saved with its own request and the card shows where it may go', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  const posted: unknown[] = [];
  // The exact path: a pattern with `**` also takes `/api/api/...`, which the server does not have.
  await page.route(url => url.pathname === `/api/chat/approvals/${ID}/secret`, async route => {
    posted.push(route.request().postDataJSON());
    await route.fulfill(posted.length === 1
      ? { status: 409, contentType: 'application/json', body: JSON.stringify({ error: 'The secret is stored, but the API could not be allowed: name in use' }) }
      : { status: 200, contentType: 'application/json', body: '{"success":true}' });
  });
  gateway.setPending({ approvals: [ask()] });
  await page.goto('/settings');
  await expect(page.getByText('https://api.weather.example/v1')).toBeVisible();
  await expect(page.getByText('could send GET requests', { exact: false })).toBeVisible();
  const allow = page.getByRole('button', { name: 'Save and allow this API' });
  await expect(allow).toBeDisabled();
  const field = page.getByLabel('weather-key');
  await expect(field).toHaveAttribute('type', 'password');
  await field.fill('wk-1');
  // Enter does not choose between the two.
  await field.press('Enter');
  expect(posted).toEqual([]);
  await allow.click();
  await expect(page.getByRole('alert').filter({ hasText: 'name in use' })).toBeVisible();
  await page.getByRole('button', { name: 'Only save' }).click();
  await expect.poll(() => posted).toEqual([{ value: 'wk-1', connect: true }, { value: 'wk-1', connect: false }]);
  expect(JSON.stringify(gateway.sent)).not.toContain('wk-1');
  gateway.event('approval.resolved', { requestId: ID, status: 'approved' });
  await expect(field).toHaveCount(0);
});

test('a live request without an API can be declined', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  await page.goto('/settings');
  await expect.poll(() => gateway.subscribed()).toBe(1);
  gateway.event('agent.approval_required', ask(null));
  await expect(page.getByRole('button', { name: 'Save', exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: /approve/i })).toHaveCount(0);
  await page.getByRole('button', { name: 'Decline' }).click();
  await expect.poll(() => gateway.sent.find(m => m.type === 'approval.respond')).toMatchObject({ requestId: ID, approved: false });
});
