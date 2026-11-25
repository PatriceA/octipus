// Black-box copy of mcp-server/test/http.test.mjs run against Node or Rust
// (entry.mjs). The original drives createHttpBridge in-process; here the
// server runs as `--transport http`, and session teardown is observed from
// outside (the closed session's endpoint answers 400) instead of through
// `activeSessionCount`.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createServer } from 'node:net';
import { setTimeout } from 'node:timers/promises';
import test from 'node:test';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { SSEClientTransport } from '@modelcontextprotocol/sdk/client/sse.js';
import { listen, serverCommand } from './entry.mjs';

async function freePort() {
  const probe = createServer();
  await new Promise(resolve => probe.listen(0, '127.0.0.1', resolve));
  const { port } = probe.address();
  await new Promise(resolve => probe.close(resolve));
  return port;
}

/** Start `--transport http`; resolves once it listens. */
async function startBridge(t, env) {
  const port = await freePort();
  const { command, args } = serverCommand(['--transport', 'http', '--port', String(port)]);
  const child = spawn(command, args, { env: { PATH: process.env.PATH, ...env }, stdio: ['ignore', 'ignore', 'pipe'] });
  const exited = new Promise(resolve => child.once('exit', code => resolve(code)));
  let stderr = '';
  await new Promise((resolve, reject) => {
    child.stderr.on('data', chunk => {
      stderr += chunk;
      if (stderr.includes('listening on')) resolve();
    });
    exited.then(code => reject(new Error(`exited ${code}: ${stderr}`)));
  });
  t.after(() => { child.kill('SIGKILL'); });
  return { baseUrl: `http://127.0.0.1:${port}`, stop: async () => { child.kill('SIGTERM'); return exited; } };
}

async function eventually(check) {
  for (let i = 0; i < 100; i++) {
    if (await check()) return;
    await setTimeout(20);
  }
  assert.ok(await check(), 'condition did not settle');
}

test('SSE login diagnostics match Node across Unicode boundaries and recover', { timeout: 15000 }, async t => {
  let body;
  let logins = 0;
  const dispatched = [];
  const backendUrl = await listen(t, (req, res) => {
    res.setHeader('Content-Type', 'application/json');
    if (req.url === '/api/auth/login-mobile') {
      logins++;
      return res.end(body);
    }
    dispatched.push(req.url);
    res.end(JSON.stringify({ path: req.url }));
  });
  const bridge = await startBridge(t, {
    OCTIPUS_URL: backendUrl, OCTIPUS_USER: 'alice', OCTIPUS_PASSWORD: 'secret',
    MCP_API_KEY: 'transport-test-token',
  });
  const client = new Client({ name: 'unicode-login', version: '1' });
  t.after(() => client.close());
  await client.connect(new SSEClientTransport(new URL(`${bridge.baseUrl}/sse`), {
    fetch: (url, options) => {
      const headers = new Headers(options?.headers);
      headers.set('Authorization', 'Bearer transport-test-token');
      return fetch(url, { ...options, headers });
    },
  }));
  for (const input of [
    'not-json', '😀', 'A'.repeat(9) + '😀' + 'A'.repeat(12),
    '\uFDD0' + '0123456789abcdefd800',
    '\uFDD1\uFFFE\uFFFF\u{1FFFE}\u{10FFFE}',
    '["😀\\ud800\\udfff" \uFDD0]',
    '["' + 'a'.repeat(6) + '😀aaaaaaa",\uFDD0' + 'z'.repeat(20),
  ]) {
    let expected;
    try { JSON.parse(input); } catch (error) { expected = error.message; }
    assert.equal(typeof expected, 'string', 'oracle input must be invalid JSON');
    body = input;
    const before = logins;
    const result = await client.callTool({ name: 'octipus_health', arguments: {} });
    assert.equal(result.isError, true);
    assert.equal(result.content[0].text, `Failed to get health: ${expected}`);
    assert.ok(logins > before, 'failed authentication must not be cached');
    assert.deepEqual(dispatched, [], 'invalid login must prevent backend dispatch');
    assert.ok((await client.listTools()).tools.some(tool => tool.name === 'octipus_health'));
  }
  body = JSON.stringify({ token: 'recovered-session', expiresAt: '2099-01-01T00:00:00Z' });
  const before = logins;
  const result = await client.callTool({ name: 'octipus_health', arguments: {} });
  assert.notEqual(result.isError, true);
  assert.equal(logins, before + 1);
  assert.deepEqual(JSON.parse(result.content[0].text), { path: '/api/health/detailed' });
  assert.ok(dispatched.includes('/api/health/detailed'));
});

test('HTTP transport requires an explicit key', { timeout: 15000 }, async () => {
  const { command, args } = serverCommand(['--transport', 'http', '--port', String(await freePort())]);
  const child = spawn(command, args, { env: { PATH: process.env.PATH, MCP_API_KEY: ' ' }, stdio: ['ignore', 'ignore', 'pipe'] });
  let stderr = '';
  child.stderr.on('data', chunk => { stderr += chunk; });
  assert.equal(await new Promise(resolve => child.once('exit', resolve)), 1);
  assert.match(stderr, /MCP_API_KEY/);
});

test('real SDK sessions dispatch tools independently and enforce HTTP boundaries', { timeout: 30000 }, async t => {
  const calls = [];
  const backendUrl = await listen(t, (req, res) => {
    calls.push({ path: req.url, authorization: req.headers.authorization });
    res.setHeader('Content-Type', 'application/json');
    // Distinct payloads and completion order expose response cross-routing.
    // Private-use/noncharacter text checks the SSE writer passes real code points through.
    const reply = () => res.end(JSON.stringify({ path: req.url, text: '\u{10F800}\uFDD0' }));
    if (req.url === '/api/health/detailed') setTimeout(25).then(reply);
    else reply();
  });
  const bridge = await startBridge(t, {
    OCTIPUS_URL: backendUrl, OCTIPUS_API_KEY: 'backend-test-token',
    MCP_API_KEY: 'transport-test-token', CORS_ORIGINS: 'http://localhost:3007',
  });
  const { baseUrl } = bridge;
  const headers = { Authorization: 'Bearer transport-test-token', 'Content-Type': 'application/json' };
  const clients = [];
  t.after(async () => { await Promise.all(clients.map(client => client.close())); });

  async function connect() {
    let endpoint;
    const transport = new SSEClientTransport(new URL(`${baseUrl}/sse`), {
      fetch: (url, options) => {
        if (String(url).includes('/messages?')) endpoint = String(url);
        const authenticated = new Headers(options?.headers);
        authenticated.set('Authorization', headers.Authorization);
        return fetch(url, { ...options, headers: authenticated });
      },
    });
    const client = new Client({ name: 'test', version: '1.0.0' });
    clients.push(client);
    await client.connect(transport);
    return { client, endpoint: () => endpoint };
  }
  const [first, second] = await Promise.all([connect(), connect()]);
  const [list1, list2] = await Promise.all([first.client.listTools(), second.client.listTools()]);
  assert.ok(list1.tools.some(tool => tool.name === 'octipus_health'));
  assert.deepEqual(list1.tools.map(tool => tool.name), list2.tools.map(tool => tool.name));
  const [health, time] = await Promise.all([
    first.client.callTool({ name: 'octipus_health', arguments: {} }),
    second.client.callTool({ name: 'octipus_server_time', arguments: {} }),
  ]);
  assert.deepEqual(JSON.parse(health.content[0].text), { path: '/api/health/detailed', text: '\u{10F800}\uFDD0' });
  assert.deepEqual(JSON.parse(time.content[0].text), { path: '/api/health/time', text: '\u{10F800}\uFDD0' });
  // Each session also reads which modules are on (docs/MODULES.md).
  const toolCalls = calls.filter(call => call.path !== '/api/modules');
  assert.equal(toolCalls.length, 2);
  assert.ok(calls.every(call => call.authorization === 'Bearer backend-test-token'));
  assert.notEqual(first.endpoint(), second.endpoint());

  for (const path of ['/sse', '/messages']) {
    const method = path === '/sse' ? 'GET' : 'POST';
    for (const authorization of ['', 'Bearer wrong-key']) {
      const response = await fetch(`${baseUrl}${path}`, { method, headers: { Authorization: authorization } });
      assert.equal(response.status, 401);
      await response.text();
    }
    const denied = await fetch(`${baseUrl}${path}`, { method, headers: { ...headers, Origin: 'https://untrusted.example' } });
    assert.equal(denied.status, 403);
    await denied.text();
  }
  const preflight = await fetch(`${baseUrl}/sse`, { method: 'OPTIONS', headers: { Origin: 'http://localhost:3007' } });
  assert.equal(preflight.status, 204);
  assert.equal(preflight.headers.get('access-control-allow-origin'), 'http://localhost:3007');
  const wrongMethod = await fetch(`${baseUrl}/sse`, { method: 'POST', headers });
  assert.equal(wrongMethod.status, 405);
  assert.equal(wrongMethod.headers.get('allow'), 'GET, OPTIONS');
  await wrongMethod.text();
  const health2 = await fetch(`${baseUrl}/health`);
  assert.deepEqual(await health2.json(), { status: 'ok', transport: 'http' });
  for (const path of ['/messages', '/messages?sessionId=missing']) {
    const response = await fetch(`${baseUrl}${path}`, { method: 'POST', headers, body: '{}' });
    assert.equal(response.status, 400);
    await response.text();
  }
  for (const body of ['not json', '{}', JSON.stringify({ padding: 'x'.repeat(4 * 1024 * 1024 + 1) })]) {
    const response = await fetch(first.endpoint(), { method: 'POST', headers, body });
    assert.equal(response.status, 400);
    await response.text();
  }
  assert.equal(calls.filter(call => call.path !== '/api/modules').length, 2, 'rejected requests must not call the backend');
  assert.ok((await first.client.listTools()).tools.length > 0, 'bad requests must not kill the session');
  const expiredEndpoint = first.endpoint();
  await first.client.close();
  // A valid message is accepted (202) while the session lives, refused (400) once it is gone.
  await eventually(async () => {
    const ping = await fetch(expiredEndpoint, { method: 'POST', headers, body: '{"jsonrpc":"2.0","method":"ping","id":1}' });
    await ping.text();
    return ping.status === 400;
  });
  assert.ok((await second.client.listTools()).tools.length > 0);
  assert.equal(await bridge.stop(), 0);
});
