import { test, expect } from './fixtures/auth';
import { json } from './fixtures/api-stubs';

const base = { id: 'v', name: 'Vendor', transport: 'streamable-http', command: '', sseUrl: 'https://vendor.example/mcp', isEnabled: true,
  toolCount: 0, resourceCount: 0, promptCount: 0 };

test('sign in to a remote server, entering a client when the service needs one, and sign out', async ({ authenticatedPage: page }) => {
  let signIn = 'none';
  await page.route('**/api/mcp/servers', route => json(route, 200, { servers: [
    { ...base, signIn, status: signIn === 'active' ? 'connected' : 'disconnected' },
    { ...base, id: 'local', name: 'Local', transport: 'stdio', status: 'disconnected' },
  ] }));
  const sent: unknown[] = [];
  await page.route('**/api/mcp/servers/v/oauth', route => {
    if (route.request().method() === 'DELETE') { signIn = 'none'; return json(route, 200, { success: true }); }
    sent.push(route.request().postDataJSON());
    if (sent.length === 1) return json(route, 400, { error: 'Create a client there and enter its client ID.', needsClient: true, redirectUri: 'http://localhost:3005/api/auth/oauth/mcp_1a2b/callback' });
    return json(route, 200, { url: `${new URL(page.url()).origin}/fake-sign-in` });
  });
  // Stands for the sign-in service and the callback page it returns to.
  await page.context().route('**/fake-sign-in', route => {
    signIn = 'active';
    return route.fulfill({ contentType: 'text/html', body: '<script>window.opener.postMessage({type:"oauth_callback",provider:"mcp",success:true}, location.origin);window.close()</script>' });
  });
  await page.goto('/mcp');
  const button = page.getByRole('button', { name: 'Sign in', exact: true });
  await expect(button).toHaveCount(1);
  await button.click();
  const dialog = page.getByRole('dialog', { name: 'Sign in to Vendor' });
  await expect(dialog.getByRole('alert')).toContainText('enter its client ID');
  await expect(dialog).toContainText('http://localhost:3005/api/auth/oauth/mcp_1a2b/callback');
  await dialog.getByLabel('Client ID').fill('own');
  await dialog.getByLabel('Client secret').fill('secret');
  await dialog.getByRole('button', { name: 'Sign in' }).click();
  await expect(dialog).not.toBeVisible();
  expect(sent).toEqual([{}, { clientId: 'own', clientSecret: 'secret', scope: '' }]);
  const out = page.getByRole('button', { name: 'Sign out of Vendor' });
  await expect(out).toBeVisible();
  page.once('dialog', d => void d.accept());
  await out.click();
  await expect(button).toBeVisible();
});

test('an ended sign-in and a failed one are shown', async ({ authenticatedPage: page }) => {
  await page.route('**/api/mcp/servers', route => json(route, 200, { servers: [{ ...base, signIn: 'ended', status: 'error', error: 'The sign-in of this server has ended.' }] }));
  await page.route('**/api/mcp/servers/v/oauth', route => json(route, 200, { url: `${new URL(page.url()).origin}/fake-sign-in`, redirectUri: 'http://localhost:3005/api/auth/oauth/mcp_1a2b/callback' }));
  await page.context().route('**/fake-sign-in', route => route.fulfill({ contentType: 'text/html',
    body: '<script>window.opener.postMessage({type:"oauth_callback",success:false,error:"The sign-in service refused: denied"}, location.origin)</script>' }));
  await page.goto('/mcp');
  await page.getByRole('button', { name: 'Sign in again' }).click();
  const dialog = page.getByRole('dialog', { name: 'Sign in to Vendor' });
  await expect(dialog.getByRole('alert')).toContainText('refused: denied');
  // A mistyped client can be replaced.
  await dialog.getByRole('button', { name: 'Use another client ID' }).click();
  await expect(dialog).toContainText('/api/auth/oauth/mcp_1a2b/callback');
  await dialog.getByLabel('Client ID').fill('right');
  await dialog.getByRole('button', { name: 'Close' }).click();
  await expect(page.getByRole('button', { name: 'Sign out of Vendor' })).toBeVisible();
});

test('a server that wants more permissions can be signed in to again, and a closed window is no dead end', async ({ authenticatedPage: page }) => {
  await page.route('**/api/mcp/servers', route => json(route, 200, { servers: [{ ...base, signIn: 'more', status: 'connected' }] }));
  await page.route('**/api/mcp/servers/v/oauth', route => json(route, 200, { url: `${new URL(page.url()).origin}/fake-sign-in`, redirectUri: 'http://localhost:3005/x' }));
  await page.context().route('**/fake-sign-in', route => route.fulfill({ contentType: 'text/html', body: '<script>window.close()</script>' }));
  await page.goto('/mcp');
  await expect(page.getByRole('button', { name: 'Sign out of Vendor' })).toBeVisible();
  await page.getByRole('button', { name: 'Sign in again' }).click();
  const dialog = page.getByRole('dialog', { name: 'Sign in to Vendor' });
  await expect(dialog.getByRole('alert')).toContainText('did not report back');
  await expect(dialog.getByRole('button', { name: 'Use another client ID' })).toBeVisible();
});
