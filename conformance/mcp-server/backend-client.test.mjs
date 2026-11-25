// Black-box cases of mcp-server/test/auth.test.mjs and retry-key.test.mjs
// (those import Node internals; their unit cases are mirrored as Rust tests
// in rust/crates/octipus-mcp). Run against Node or Rust (entry.mjs).
import assert from 'node:assert/strict';
import test from 'node:test';
import { performance } from 'node:perf_hooks';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import { listen, serverCommand } from './entry.mjs';

async function connect(t, url, env) {
  const client = new Client({ name: 'backend-client', version: '1' });
  t.after(() => client.close());
  await client.connect(new StdioClientTransport({ ...serverCommand(), env: { OCTIPUS_URL: url, ...env }, stderr: 'pipe' }));
  return client;
}

test('credential login uses login-mobile and retries one 401 with a fresh session', { timeout: 15000 }, async t => {
  const calls = [];
  let logins = 0;
  let healthCalls = 0;
  const url = await listen(t, async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    calls.push({ path: req.url, authorization: req.headers.authorization, body: chunks.length ? JSON.parse(Buffer.concat(chunks).toString()) : undefined });
    res.setHeader('Content-Type', 'application/json');
    if (req.url === '/api/auth/login-mobile') {
      return res.end(JSON.stringify({ token: `session-${++logins}`, expiresAt: new Date(Date.now() + 120_000).toISOString() }));
    }
    if (req.url === '/api/health/detailed' && ++healthCalls === 1) {
      res.statusCode = 401;
      return res.end('expired');
    }
    res.end(JSON.stringify({ path: req.url }));
  });
  const client = await connect(t, url, { OCTIPUS_USER: 'alice', OCTIPUS_PASSWORD: 'secret' });
  const result = await client.callTool({ name: 'octipus_health', arguments: {} });
  assert.deepEqual(JSON.parse(result.content[0].text), { path: '/api/health/detailed' });
  const login = calls.find(call => call.path === '/api/auth/login-mobile');
  assert.deepEqual(login.body, { username: 'alice', password: 'secret', deviceName: 'Octipus MCP server' });
  assert.deepEqual(calls.filter(call => call.path === '/api/health/detailed').map(call => call.authorization),
    ['Bearer session-1', 'Bearer session-2']);
});

test('a failed login names the status, never the submitted credentials', { timeout: 15000 }, async t => {
  const url = await listen(t, (_req, res) => {
    res.statusCode = 401;
    res.setHeader('Content-Type', 'application/json');
    res.end(JSON.stringify({ error: 'bad password secret-value' }));
  });
  const client = await connect(t, url, { OCTIPUS_USER: 'alice', OCTIPUS_PASSWORD: 'secret-value' });
  const result = await client.callTool({ name: 'octipus_health', arguments: {} });
  assert.equal(result.isError, true);
  assert.equal(result.content[0].text, 'Failed to get health: Login failed: 401');
});

test('creating tools send Idempotency-Key and name the key while the server is still working', { timeout: 15000 }, async t => {
  const calls = [];
  const url = await listen(t, (req, res) => {
    calls.push({ path: req.url, key: req.headers['idempotency-key'] });
    res.setHeader('Content-Type', 'application/json');
    if (req.url === '/api/chat') {
      res.statusCode = 409;
      return res.end(JSON.stringify({ code: 'idempotency_in_progress', sessionId: 's9' }));
    }
    res.end(JSON.stringify(req.url === '/api/sessions' ? { id: 'sess' } : { id: 'agent', sessionId: 'sess', status: 'running' }));
  });
  const client = await connect(t, url, { OCTIPUS_API_KEY: 'k' });
  const spawned = await client.callTool({ name: 'octipus_spawn_agent', arguments: { message: 'go', clientRequestId: 'k1' } });
  assert.deepEqual(JSON.parse(spawned.content[0].text), {
    agentId: 'agent', sessionId: 'sess', status: 'running',
    message: 'Agent spawned. Use octipus_get_agent_events with agentId "agent" to monitor progress.',
  });
  const busy = await client.callTool({ name: 'octipus_chat', arguments: { message: 'hi', clientRequestId: 'k2' } });
  assert.notEqual(busy.isError, true);
  assert.match(busy.content[0].text, /still working on this request in session s9/);
  assert.match(busy.content[0].text, /clientRequestId "k2"/);
  assert.deepEqual(calls.filter(call => call.path !== '/api/modules'), [
    { path: '/api/sessions', key: 'k1:session' },
    { path: '/api/agents', key: 'k1' },
    { path: '/api/chat', key: 'k2' },
  ]);
});

test('malformed login responses fail without dispatching backend tools', { timeout: 15000 }, async t => {
  const cases = [
    // Both servers surface V8's JSON.parse SyntaxError text.
    ['not-json', `Unexpected token 'o', "not-json" is not valid JSON`],
    ['{"token":', 'Unexpected end of JSON input'],
    ['{"token":"x" "expiresAt":1}', "Expected ',' or '}' after property value in JSON at position 13 (line 1 column 14)"],
    ['null', 'Login response is not an object'],
    ['{}', 'Login response missing token'],
    [JSON.stringify({ token: 'fixture-session' }), 'Login response missing expiresAt'],
    ...[
      '2000-01-01T00:00:00Z',
      '2099-01-01T00:00:00é0000',
      '2099-01-01T00:00:00+24:00',
      '2099-01-01T00:00:00+00:60',
      '2099-01-01T-1:00:00Z',
    ].map(expiresAt => [JSON.stringify({ token: 'fixture-session', expiresAt }), 'Login response has invalid or expired expiresAt']),
  ];
  for (const [body, expected] of cases) {
    await t.test(expected + ': ' + body, async t => {
      const paths = [];
      const url = await listen(t, (req, res) => {
        paths.push(req.url);
        res.setHeader('Content-Type', 'application/json');
        res.end(body);
      });
      const client = await connect(t, url, { OCTIPUS_USER: 'alice', OCTIPUS_PASSWORD: 'secret' });
      const result = await client.callTool({ name: 'octipus_health', arguments: {} });
      assert.equal(result.isError, true);
      assert.equal(result.content[0].text, `Failed to get health: ${expected}`);
      assert.ok(paths.length > 0);
      assert.ok(paths.every(path => path === '/api/auth/login-mobile'));
      assert.ok((await client.listTools()).tools.some(tool => tool.name === 'octipus_health'), 'invalid login must not terminate MCP server');
    });
  }
});

test('login JSON errors match the running Node oracle and allow a later valid login', { timeout: 15000 }, async t => {
  // Fresh listener/client per test; deterministic corpus exercises transport,
  // parsing, UTF-16 diagnostics, and recovery without touching a real backend.
  const cases = [
    ['', ''], ['whitespace', ' \t\r\n'], ['special', 'undefined'],
    ['number exponent', '1e+'], ['unicode escape', '"\\u00xz"'],
    ['control character', '"a\nb"'], ['CRLF position', '[\r\n1 2]'],
    ['UTF-16 position', '["😀" 2]'],
    ['context length 20', 'A'.repeat(20)], ['context length 21', 'A'.repeat(21)],
    ['astral unexpected token', '😀'],
    ['astral at context cut', 'A'.repeat(9) + '😀' + 'A'.repeat(12)],
    // Real private-use/noncharacter code points must not read as lone surrogates.
    ['private-use astral token', '\u{10F800}'],
    ['private-use at context cut', 'A'.repeat(9) + '\u{10F800}' + 'A'.repeat(12)],
    ['noncharacter token', '\uFDD0x'],
    ['marker-shaped token', '\uFDD0' + '0123456789abcdefd800'],
    ['other noncharacters', '\uFDD1\uFFFE\uFFFF\u{1FFFE}\u{10FFFE}'],
    ['paired and escaped lone surrogates', '["😀\\ud800\\udfff" \uFDD0]'],
    ['low surrogate at context start', '["' + 'a'.repeat(6) + '😀aaaaaaa",\uFDD0' + 'z'.repeat(20)],
  ];
  let body;
  let logins = 0;
  const dispatched = [];
  const url = await listen(t, (req, res) => {
    res.setHeader('Content-Type', 'application/json');
    if (req.url === '/api/auth/login-mobile') {
      logins++;
      return res.end(body);
    }
    dispatched.push(req.url);
    res.end(JSON.stringify({ path: req.url, authorization: req.headers.authorization }));
  });
  const client = await connect(t, url, { OCTIPUS_USER: 'alice', OCTIPUS_PASSWORD: 'secret' });
  for (const [name, input] of cases) {
    await t.test(name || 'empty body', async () => {
      let expected;
      try { JSON.parse(input); } catch (error) { expected = error.message; }
      assert.equal(typeof expected, 'string', 'oracle input must be invalid JSON');
      body = input;
      const before = logins;
      const result = await client.callTool({ name: 'octipus_health', arguments: {} });
      assert.equal(result.isError, true);
      // Startup capability discovery can attempt login concurrently with the
      // first call; require a fresh attempt without constraining that race.
      assert.ok(logins > before, 'failed login must not be cached');
      assert.deepEqual(dispatched, [], 'invalid login must prevent backend dispatch');
      assert.ok((await client.listTools()).tools.some(tool => tool.name === 'octipus_health'));
      assert.equal(result.content[0].text, `Failed to get health: ${expected}`);
    });
  }
  body = JSON.stringify({ token: 'recovered-session', expiresAt: '2099-01-01T00:00:00Z' });
  const before = logins;
  const result = await client.callTool({ name: 'octipus_health', arguments: {} });
  assert.notEqual(result.isError, true);
  assert.equal(logins, before + 1);
  assert.deepEqual(JSON.parse(result.content[0].text), {
    path: '/api/health/detailed', authorization: 'Bearer recovered-session',
  });
  assert.ok(dispatched.includes('/api/health/detailed'));
});

test('tool output keeps private-use and noncharacter code points verbatim', { timeout: 15000 }, async t => {
  const text = '\u{10F800}\u{10FFFF}\uFDD0 \uFDD00123';
  const url = await listen(t, (_req, res) => {
    res.setHeader('Content-Type', 'application/json');
    res.end(JSON.stringify({ text }));
  });
  const client = await connect(t, url, { OCTIPUS_API_KEY: 'backend-test-token' });
  const result = await client.callTool({ name: 'octipus_health', arguments: {} });
  assert.notEqual(result.isError, true);
  assert.deepEqual(JSON.parse(result.content[0].text), { text });
});

test('health dispatch benchmark preserves responses and cached authentication', { timeout: 15000 }, async t => {
  let logins = 0;
  let calls = 0;
  const url = await listen(t, (req, res) => {
    res.setHeader('Content-Type', 'application/json');
    if (req.url === '/api/auth/login-mobile') {
      logins++;
      return res.end(JSON.stringify({ token: 'fixture-session', expiresAt: '2099-01-01T00:00:00Z' }));
    }
    if (req.url === '/api/health/detailed') calls++;
    res.end(JSON.stringify({ path: req.url, authorization: req.headers.authorization }));
  });
  const client = await connect(t, url, { OCTIPUS_USER: 'alice', OCTIPUS_PASSWORD: 'secret' });
  const start = performance.now();
  for (let i = 0; i < 32; i++) {
    const result = await client.callTool({ name: 'octipus_health', arguments: {} });
    assert.notEqual(result.isError, true);
    assert.deepEqual(JSON.parse(result.content[0].text), { path: '/api/health/detailed', authorization: 'Bearer fixture-session' });
  }
  t.diagnostic(`32 sequential health calls: ${(performance.now() - start).toFixed(2)}ms (diagnostic only; no timing threshold)`);
  assert.equal(calls, 32);
  assert.equal(logins, 1);
});
