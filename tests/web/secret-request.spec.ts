import { test, expect } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';

const ID = '5f0c9d3e-7a53-4b0c-9a55-0a3d9b0a1c11';
const ask = (connection: unknown = { id: 'weather', origin: 'https://api.weather.example', pathPrefix: '/v1', methods: ['GET'] }) => ({
  requestId: ID, sessionId: 'sess-1', kind: 'secret', summary: 'An agent asks for a secret: weather-key', question: 'For the forecast',
  secret: { name: 'weather-key', reason: 'For the forecast. Create it under Account, API keys.', replaces: false, connection },
});

test('a secret is saved with its own request and the card shows where it may go', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  const posted: unknown[] = [];
  // The exact path: a pattern with `**` also takes `/api/api/...`, which the server does not have.
  await page.route(url => url.pathname === `/api/chat/approvals/${ID}/secret`, async route => {
    posted.push(route.request().postDataJSON());
    await route.fulfill(posted.length === 1
      ? { status: 409, contentType: 'application/json', body: JSON.stringify({ error: 'Nothing was saved. Connection name in use' }) }
      : { status: 200, contentType: 'application/json', body: '{"success":true}' });
  });
  gateway.setPending({ approvals: [ask()] });
  await page.goto('/chat?session=sess-1');
  await expect(page.getByText('https://api.weather.example/v1')).toBeVisible();
  await expect(page.getByText('Read access · GET', { exact: false })).toBeVisible();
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
  await page.goto('/chat?session=sess-1');
  await expect.poll(() => gateway.subscribed()).toBe(1);
  gateway.event('agent.approval_required', ask(null));
  await expect(page.getByRole('button', { name: 'Save', exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: /approve/i })).toHaveCount(0);
  await page.getByRole('button', { name: 'Decline' }).click();
  await expect.poll(() => gateway.sent.find(m => m.type === 'approval.respond')).toMatchObject({ requestId: ID, approved: false });
});

const login = () => {
  const request = ask({
    id: 'reports', origin: 'https://reports.example', pathPrefix: '/v1', methods: ['GET'],
    auth: { type: 'login-token', loginPath: '/v1/login', refreshPath: '/v1/refresh' },
  });
  return { ...request, secret: { ...request.secret, name: 'reports-login', reason: 'Read the monthly report.', loginOrigin: 'https://reports.example' } };
};

test('login draft scopes the sign-in and keeps private fields out of chat', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  const posted: unknown[] = [];
  await page.route(url => url.pathname === `/api/chat/approvals/${ID}/secret`, async route => {
    posted.push(route.request().postDataJSON());
    await route.fulfill({ json: { success: true } });
  });
  gateway.setPending({ approvals: [login()] });
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto('/chat?session=sess-1');
  const dialog = page.getByRole('dialog', { name: 'Review vault draft' });
  await expect(dialog).toBeVisible();
  await expect(dialog).toContainText('https://reports.example/v1');
  await expect(dialog).toContainText('/v1/login');
  await expect(dialog).toContainText('/v1/refresh');
  await expect(dialog).toContainText('Read access');
  const user = dialog.getByLabel('Username or email');
  const password = dialog.getByLabel('Password');
  const allow = dialog.getByRole('button', { name: 'Save and allow this API' });
  await user.fill('private-user');
  await expect(allow).toBeDisabled();
  await password.fill('  test-password  ');
  await password.press('Enter');
  expect(posted).toEqual([]);
  await password.press('Escape');
  await expect(dialog).toHaveCount(0);
  await page.getByRole('button', { name: /Review vault draft/ }).click();
  await expect(user).toHaveValue('');
  await expect(password).toHaveValue('');
  await user.fill('private-user');
  await password.fill('  test-password  ');
  await allow.click();
  await expect.poll(() => posted).toEqual([{ username: 'private-user', password: '  test-password  ', connect: true }]);
  await expect(dialog).toHaveCount(0);
  expect(JSON.stringify(gateway.sent)).not.toMatch(/private-user|test-password/);
  expect(await page.evaluate(() => JSON.stringify([localStorage, sessionStorage]))).not.toMatch(/private-user|test-password/);
});

test('a later approval cannot inherit the previous credentials', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  gateway.setPending({ approvals: [login()] });
  await page.goto('/chat?session=sess-1');
  await page.getByLabel('Username or email').fill('first-user');
  await page.getByLabel('Password').fill('private-pass');
  gateway.event('agent.approval_required', { ...ask(null), requestId: '5f0c9d3e-7a53-4b0c-9a55-0a3d9b0a1c12' });
  await expect(page.getByLabel('weather-key')).toHaveValue('');
  await expect(page.getByLabel('Username or email')).toHaveCount(0);
  await page.getByRole('button', { name: 'Decline' }).click();
  await expect.poll(() => gateway.sent.find(m => m.type === 'approval.respond')).toMatchObject({ approved: false });
  expect(JSON.stringify(gateway.sent)).not.toMatch(/first-user|private-pass/);
});

test('only the asking session opens the vault dialog and the draft stays out of the composer', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  await page.goto('/chat?session=sess-1');
  const composer = page.getByPlaceholder('Send a message or change direction...');
  await expect(composer).toBeVisible();
  await composer.fill('My unsent note');
  gateway.event('agent.approval_required', { ...login(), sessionId: 'sess-2' });
  await expect(page.getByRole('dialog', { name: 'Review vault draft' })).toHaveCount(0);
  const requestId = '5f0c9d3e-7a53-4b0c-9a55-0a3d9b0a1c13';
  gateway.event('agent.approval_required', { ...login(), sessionId: 'sess-1', requestId });
  const dialog = page.getByRole('dialog', { name: 'Review vault draft' });
  await expect(dialog).toBeVisible();
  await expect(page.locator('dialog:modal')).toHaveCount(1);
  await dialog.getByLabel('Username or email').fill('private-login');
  await dialog.getByLabel('Password').fill('private-pass');
  gateway.event('approval.resolved', { requestId, status: 'expired' });
  await expect(dialog).toHaveCount(0);
  await expect(composer).toHaveValue('My unsent note');
  expect(JSON.stringify(gateway.sent)).not.toMatch(/private-login|private-pass/);
});

test('a hidden chat waits for its pane before opening the draft', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto('/chat?session=sess-1');
  await expect(page.getByPlaceholder('Send a message or change direction...')).toBeVisible();
  await page.getByRole('button', { name: 'Open Octipus launcher' }).click();
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  await launcher.getByRole('searchbox').fill('documents');
  await launcher.getByRole('button', { name: 'Open Documents beside', exact: true }).click();
  await page.getByRole('button', { name: 'Focus Documents', exact: true }).click();
  gateway.event('agent.approval_required', login());
  await expect(page.locator('dialog:modal')).toHaveCount(0);
  await page.getByRole('button', { name: 'Restore split view' }).click();
  await expect(page.getByRole('dialog', { name: 'Review vault draft' })).toBeVisible();
  await expect(page.locator('dialog:modal')).toHaveCount(1);
});

test('other pages offer the draft without interrupting the current task', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  gateway.setPending({ approvals: [login()] });
  await page.goto('/settings');
  const review = page.getByRole('button', { name: /Review vault draft/ });
  await expect(review).toBeVisible();
  await expect(page.locator('dialog:modal')).toHaveCount(0);
  await review.click();
  await expect(page.getByRole('dialog', { name: 'Review vault draft' })).toBeVisible();
});
