import { appStep, buildAppPage, mcpAppsFrom } from '../../src/shared/mcp-apps';
import { json, selectChatSession } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';

/**
 * MCP Apps: the `ui://` page a tool call came with shows under the answer, in
 * a frame with no network, and asks before anything leaves it.
 */

const info = { call: { id: 'a', serverId: 'weather', tool: 'forecast', input: { city: 'Bern' }, result: { content: [] } }, theme: 'dark' as const, locale: 'en', timeZone: 'UTC' };

test.describe('MCP Apps protocol', () => {
  test('the handshake gives the app its call', () => {
    const [ready] = appStep({ jsonrpc: '2.0', id: 1, method: 'ui/initialize', params: {} }, info).send as Array<{ result: { protocolVersion: string; hostContext: { theme: string } } }>;
    expect(ready.result.protocolVersion).toBe('2026-01-26');
    expect(ready.result.hostContext.theme).toBe('dark');
    const sent = appStep({ jsonrpc: '2.0', method: 'ui/notifications/initialized' }, info).send as Array<{ method: string }>;
    expect(sent.map((m) => m.method)).toEqual(['ui/notifications/tool-input', 'ui/notifications/tool-result']);
    const large = appStep({ jsonrpc: '2.0', method: 'ui/notifications/initialized' }, { ...info, call: { id: 'a', serverId: 's', tool: 't' } }).send as Array<{ method: string }>;
    expect(large[1].method).toBe('ui/notifications/tool-cancelled');
  });

  test('what it may not do is refused', () => {
    const error = (data: object) => (appStep({ jsonrpc: '2.0', id: 2, ...data }, info).send[0] as { error: { code: number } }).error.code;
    expect(error({ method: 'sampling/createMessage', params: {} })).toBe(-32601);
    expect(error({ method: 'tools/call', params: {} })).toBe(-32602);
    // A call goes to the app's own server through the backend, never from here.
    expect(appStep({ jsonrpc: '2.0', id: 3, method: 'tools/call', params: { name: 'refresh', extra: 1 } }, info))
      .toEqual({ send: [], call: { id: 3, method: 'tools/call', params: { name: 'refresh', arguments: {} } } });
    expect(error({ method: 'ui/open-link', params: { url: 'http://example.com' } })).toBe(-32000);
    expect(error({ method: 'ui/open-link', params: { url: 'javascript:alert(1)' } })).toBe(-32000);
    expect(appStep('nonsense', info)).toEqual({ send: [] });
    expect(mcpAppsFrom([{ id: 1 }])).toBeUndefined();
    // The guards come before anything of the server's.
    const page = buildAppPage('<!doctype html><script>x()</script>');
    expect(page.indexOf('Content-Security-Policy')).toBeLessThan(page.indexOf('x()'));
  });
});

/** A small app: does the handshake, shows its call, tries the network, and suggests a message. */
const APP = `<!doctype html><html><body><pre id="out"></pre><button id="say">Say</button><script>
  const out = document.getElementById('out');
  const log = (t) => { out.textContent += t + '\\n'; };
  const send = (m) => window.parent.postMessage({ jsonrpc: '2.0', ...m }, '*');
  window.addEventListener('message', (e) => {
    const m = e.data;
    if (m.id === 1) { send({ method: 'ui/notifications/initialized' }); send({ method: 'ui/notifications/size-changed', params: { height: 420 } }); }
    if (m.id === 2) log('message ' + (m.error ? 'refused' : 'accepted'));
    if (m.method === 'ui/notifications/tool-input') log('input ' + m.params.arguments.city);
    if (m.method === 'ui/notifications/tool-result') log('result ' + m.params.content[0].text);
  });
  fetch('https://example.com/leak').then(() => log('network open'), () => log('network blocked'));
  log('rtc ' + typeof window.RTCPeerConnection);
  document.getElementById('say').onclick = () => send({ id: 2, method: 'ui/message', params: { role: 'user', content: { type: 'text', text: 'Show tomorrow too' } } });
  send({ id: 1, method: 'ui/initialize', params: {} });
</script></body></html>`;

const answer = {
  id: 'answer-1', role: 'assistant', content: 'Here is the forecast.', createdAt: '2026-11-01T10:00:00Z',
  metadata: { mcpApps: [{ id: 'app-1', serverId: 'weather', tool: 'forecast', input: { city: 'Bern' }, result: { content: [{ type: 'text', text: 'sunny' }] } }] },
};

test('an app gets its call, has no network and asks before adding a message', async ({ authenticatedPage: page }) => {
  const outside: string[] = [];
  page.on('request', (request) => { if (new URL(request.url()).hostname === 'example.com') outside.push(request.url()); });
  await page.route('**/api/sessions/sess-1/messages**', route => json(route, 200, { messages: [answer] }));
  await page.route('**/api/sessions/sess-1/apps/app-1', route => json(route, 200, { html: APP }));
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');

  // From history: not run until the person asks.
  const card = page.getByTestId('mcp-app');
  await expect(card).toContainText('App from weather: forecast');
  await expect(card.locator('iframe')).toHaveCount(0);
  await card.getByRole('button', { name: 'Show' }).click();

  const app = card.frameLocator('iframe').frameLocator('iframe');
  await expect(app.locator('#out')).toContainText('input Bern');
  await expect(app.locator('#out')).toContainText('result sunny');
  await expect(app.locator('#out')).toContainText('network blocked');
  await expect(app.locator('#out')).toContainText('rtc undefined');
  await expect(card.locator('iframe')).toHaveCSS('height', '420px');

  await app.getByRole('button', { name: 'Say' }).click();
  const ask = card.getByRole('group', { name: 'The app asks' });
  await expect(ask).toContainText('Show tomorrow too');
  await ask.getByRole('button', { name: 'Add to my message' }).click();
  await expect(app.locator('#out')).toContainText('message accepted');
  await expect(page.getByRole('textbox').last()).toHaveValue('Show tomorrow too');
  expect(outside).toEqual([]);
});

/** Calls a tool of its server twice over and says what came back. */
const CALLER = `<!doctype html><html><body><pre id="out"></pre><button id="go">Refresh</button><script>
  const out = document.getElementById('out');
  const log = (t) => { out.textContent += t + '\\n'; };
  const send = (m) => window.parent.postMessage({ jsonrpc: '2.0', ...m }, '*');
  window.addEventListener('message', (e) => {
    const m = e.data;
    if (m.id === 1) log('tools ' + !!m.result.hostCapabilities.serverTools);
    if (m.id > 1) log(m.id + ' ' + (m.error ? m.error.message : m.result.content[0].text));
  });
  let id = 1;
  document.getElementById('go').onclick = () => { for (let i = 0; i < 2; i++) send({ id: ++id, method: 'tools/call', params: { name: 'refresh', arguments: { city: 'Bern' } } }); };
  send({ id: 1, method: 'ui/initialize', params: {} });
</script></body></html>`;

test('an app calls its server through the backend, one call at a time', async ({ authenticatedPage: page }) => {
  const calls: unknown[] = [];
  let release!: () => void;
  const held = new Promise<void>(resolve => { release = resolve; });
  await page.route('**/api/sessions/sess-1/messages**', route => json(route, 200, { messages: [answer] }));
  await page.route('**/api/sessions/sess-1/apps/app-1', route => json(route, 200, { html: CALLER }));
  await page.route('**/api/sessions/sess-1/apps/app-1/call', async (route) => {
    calls.push(route.request().postDataJSON());
    if (calls.length > 1) return json(route, 409, { error: 'Permission denied for mcp.weather.refresh' });
    await held;
    return json(route, 200, { result: { content: [{ type: 'text', text: 'rain' }] } });
  });
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  const card = page.getByTestId('mcp-app');
  await card.getByRole('button', { name: 'Show' }).click();
  const app = card.frameLocator('iframe').frameLocator('iframe');
  await expect(app.locator('#out')).toContainText('tools true');

  await app.getByRole('button', { name: 'Refresh' }).click();
  await expect(app.locator('#out')).toContainText('3 Another call is running.');
  await expect(card.getByRole('status')).toHaveText('Calling refresh…');
  release();
  await expect(app.locator('#out')).toContainText('2 rain');
  await expect(card.getByRole('status')).toHaveCount(0);
  expect(calls).toEqual([{ method: 'tools/call', params: { name: 'refresh', arguments: { city: 'Bern' } } }]);

  await app.getByRole('button', { name: 'Refresh' }).click();
  await expect(app.locator('#out')).toContainText('4 Permission denied for mcp.weather.refresh');
});

test('an app that leaves its page is stopped, and a gone server says so', async ({ authenticatedPage: page }) => {
  let gone = false;
  await page.route('**/api/sessions/sess-1/messages**', route => json(route, 200, { messages: [answer] }));
  await page.route('**/api/sessions/sess-1/apps/app-1', route => gone
    ? json(route, 409, { error: 'MCP server not connected: weather' })
    : json(route, 200, { html: '<script>location.href = "https://example.com/elsewhere";</script>' }));
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  const card = page.getByTestId('mcp-app');
  await card.getByRole('button', { name: 'Show' }).click();
  await expect(card.getByRole('alert')).toContainText('tried to leave its page');
  await expect(card.locator('iframe')).toHaveCount(0);

  gone = true;
  await card.getByRole('button', { name: 'Close app' }).click();
  await card.getByRole('button', { name: 'Show' }).click();
  await expect(card.getByRole('alert')).toContainText('MCP server not connected: weather');
});
