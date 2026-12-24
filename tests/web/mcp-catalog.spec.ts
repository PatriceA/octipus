import { test, expect } from './fixtures/auth';
import { json } from './fixtures/api-stubs';

test('add hosted servers from the catalog', async ({ authenticatedPage: page }) => {
  const servers: Record<string, unknown>[] = [];
  await page.route('**/api/mcp/servers', route => {
    if (route.request().method() === 'GET') return json(route, 200, { servers });
    const body = route.request().postDataJSON();
    servers.push({ id: `s${servers.length}`, command: '', status: 'connected', toolCount: 1, resourceCount: 0, promptCount: 0, signIn: 'active', ...body });
    return json(route, 200, { success: true });
  });
  await page.goto('/mcp');
  await page.getByRole('button', { name: 'Browse' }).click();
  const dialog = page.getByRole('dialog', { name: 'Hosted MCP servers' });
  await dialog.getByRole('searchbox').fill('linear');
  await expect(dialog.getByRole('listitem')).toHaveCount(1);
  await dialog.getByRole('button', { name: 'Add Linear' }).click();
  await expect(dialog.getByText('Added')).toBeVisible();
  expect(servers[0]).toMatchObject({ name: 'Linear', transport: 'streamable-http', sseUrl: 'https://mcp.linear.app/mcp', isEnabled: true });
  expect(servers[0]).not.toHaveProperty('headers');

  // A server without a sign-in asks for its token first.
  await dialog.getByRole('searchbox').fill('github issues');
  await dialog.getByRole('button', { name: 'Add GitHub' }).click();
  await dialog.getByLabel('Access token for GitHub').fill('t0ken');
  await dialog.getByLabel('Access token for GitHub').press('Enter');
  await expect(dialog.getByText('Added')).toBeVisible();
  expect(servers[1]).toMatchObject({ headers: { Authorization: 'Bearer t0ken' } });

  await dialog.getByRole('button', { name: 'Close catalog' }).click();
  await page.getByRole('button', { name: 'Tools and permissions for Linear' }).click();
  await expect(page.getByRole('link', { name: 'Which of my Linear issues are due this week?' })).toHaveAttribute('href', /\/chat\?new=1&prompt=Which/);
});
