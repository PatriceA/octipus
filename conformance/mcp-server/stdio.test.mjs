// Black-box copy of mcp-server/test/stdio.test.mjs run against Node or Rust (entry.mjs).
import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import test from 'node:test';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import { serverCommand } from './entry.mjs';

test('compiled stdio entrypoint initializes and calls the backend without an HTTP key', { timeout: 10000 }, async t => {
  let observedAuthorization;
  const backend = createServer((req, res) => {
    observedAuthorization = req.headers.authorization;
    res.setHeader('Content-Type', 'application/json');
    res.end(JSON.stringify({ fixture: 'stdio', path: req.url }));
  });
  await new Promise((resolve, reject) => {
    backend.once('error', reject);
    backend.listen(0, '127.0.0.1', resolve);
  });
  t.after(() => new Promise(resolve => { backend.close(resolve); backend.closeAllConnections(); }));
  const client = new Client({ name: 'stdio-smoke', version: '1.0.0' });
  t.after(() => client.close());
  const transport = new StdioClientTransport({
    ...serverCommand(),
    env: {
      OCTIPUS_URL: `http://127.0.0.1:${backend.address().port}`,
      OCTIPUS_API_KEY: 'stdio-backend-token',
    },
    stderr: 'pipe',
  });
  await client.connect(transport);
  assert.ok((await client.listTools()).tools.some(tool => tool.name === 'octipus_health'));
  const result = await client.callTool({ name: 'octipus_health', arguments: {} });
  assert.deepEqual(JSON.parse(result.content[0].text), { fixture: 'stdio', path: '/api/health/detailed' });
  assert.equal(observedAuthorization, 'Bearer stdio-backend-token');
});

test('run-scoped stdio exposes only parent tools and preserves tool errors', { timeout: 10000 }, async t => {
  const calls = [];
  const backend = createServer(async (req, res) => {
    assert.equal(req.headers.authorization, 'Bearer run-capability');
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    res.setHeader('Content-Type', 'application/json');
    if (req.url === '/tools') {
      res.end(JSON.stringify({ tools: [{ name: 'update_work_plan', description: 'Scoped plan', inputSchema: { type: 'object' } }] }));
    } else {
      calls.push(JSON.parse(Buffer.concat(chunks).toString()));
      res.end(JSON.stringify({ isError: true, content: [{ type: 'text', text: 'Revision conflict' }] }));
    }
  });
  await new Promise(resolve => backend.listen(0, '127.0.0.1', resolve));
  t.after(() => new Promise(resolve => { backend.close(resolve); backend.closeAllConnections(); }));
  const client = new Client({ name: 'agent-smoke', version: '1' });
  t.after(() => client.close());
  await client.connect(new StdioClientTransport({ ...serverCommand(),
    env: { OCTIPUS_AGENT_URL: `http://127.0.0.1:${backend.address().port}`, OCTIPUS_AGENT_KEY: 'run-capability', OCTIPUS_API_KEY: 'must-not-be-used' }, stderr: 'pipe' }));
  assert.deepEqual((await client.listTools()).tools.map(t => t.name), ['update_work_plan']);
  assert.equal((await client.callTool({ name: 'update_work_plan', arguments: { revision: 3 } })).isError, true);
  assert.deepEqual(calls, [{ name: 'update_work_plan', arguments: { revision: 3 } }]);
});

test('run-scoped stdio does not follow a redirect off the parent endpoint', { timeout: 10000 }, async t => {
  let leaked = false;
  const other = createServer((req, res) => { leaked = true; res.end('{}'); });
  await new Promise(resolve => other.listen(0, '127.0.0.1', resolve));
  t.after(() => new Promise(resolve => { other.close(resolve); other.closeAllConnections(); }));
  const backend = createServer((req, res) => {
    res.writeHead(307, { Location: `http://127.0.0.1:${other.address().port}${req.url}` });
    res.end();
  });
  await new Promise(resolve => backend.listen(0, '127.0.0.1', resolve));
  t.after(() => new Promise(resolve => { backend.close(resolve); backend.closeAllConnections(); }));
  const client = new Client({ name: 'agent-redirect', version: '1' });
  t.after(() => client.close());
  await client.connect(new StdioClientTransport({ ...serverCommand(),
    env: { OCTIPUS_AGENT_URL: `http://127.0.0.1:${backend.address().port}`, OCTIPUS_AGENT_KEY: 'run-capability' }, stderr: 'pipe' }));
  assert.equal((await client.callTool({ name: 'update_work_plan', arguments: { secret: 'x' } })).isError, true);
  assert.equal(leaked, false, 'tool arguments reached the redirect target');
});

test('run-scoped stdio cancellation drops the pending backend call', { timeout: 10000 }, async t => {
  let started;
  const callStarted = new Promise(resolve => { started = resolve; });
  let closed;
  const callClosed = new Promise(resolve => { closed = resolve; });
  const backend = createServer((req, res) => {
    if (req.url !== '/call') return res.end('{"tools":[]}');
    res.on('close', closed);
    started();
  });
  await new Promise(resolve => backend.listen(0, '127.0.0.1', resolve));
  t.after(() => new Promise(resolve => { backend.close(resolve); backend.closeAllConnections(); }));
  const client = new Client({ name: 'agent-cancel', version: '1' });
  t.after(() => client.close());
  await client.connect(new StdioClientTransport({ ...serverCommand(),
    env: { OCTIPUS_AGENT_URL: `http://127.0.0.1:${backend.address().port}`, OCTIPUS_AGENT_KEY: 'run-capability' }, stderr: 'pipe' }));
  const abort = new AbortController();
  const call = client.callTool({ name: 'collect_children', arguments: {} }, undefined, { signal: abort.signal });
  await callStarted;
  abort.abort();
  await assert.rejects(call);
  await callClosed;
});

for (const env of [
  { OCTIPUS_AGENT_URL: 'http://127.0.0.1:1' },
  { OCTIPUS_AGENT_KEY: 'key' },
  { OCTIPUS_AGENT_URL: 'http://example.com', OCTIPUS_AGENT_KEY: 'key' },
]) {
  test(`invalid run configuration fails initialization: ${JSON.stringify(env)}`, { timeout: 5000 }, async t => {
    const client = new Client({ name: 'invalid-agent', version: '1' });
    t.after(() => client.close());
    await assert.rejects(client.connect(new StdioClientTransport({ ...serverCommand(), env, stderr: 'pipe' })));
  });
}

test('tools of a module that is off are hidden; those of one that is on are listed', { timeout: 10000 }, async t => {
  const backend = createServer((req, res) => {
    res.setHeader('Content-Type', 'application/json');
    res.end(JSON.stringify(req.url === '/api/modules' ? { modules: [], enabled: ['people'] } : {}));
  });
  await new Promise(resolve => backend.listen(0, '127.0.0.1', resolve));
  t.after(() => new Promise(resolve => { backend.close(resolve); backend.closeAllConnections(); }));
  const client = new Client({ name: 'modules-smoke', version: '1' });
  t.after(() => client.close());
  await client.connect(new StdioClientTransport({ ...serverCommand(),
    env: { OCTIPUS_URL: `http://127.0.0.1:${backend.address().port}`, OCTIPUS_API_KEY: 'k' }, stderr: 'pipe' }));
  let names = [];
  for (let i = 0; i < 50 && !names.includes('octipus_list_profiles'); i++) {
    names = (await client.listTools()).tools.map(tool => tool.name);
    if (!names.includes('octipus_list_profiles')) await new Promise(resolve => setTimeout(resolve, 50));
  }
  assert.ok(names.includes('octipus_list_profiles'), 'people is on');
  assert.ok(!names.includes('octipus_list_artifacts'), 'artifacts are off');
  assert.ok(!names.includes('octipus_read_url'), 'the core reader is gone');
  assert.ok(!names.includes('octipus_start_research'), 'the core research module is gone (plugins/research)');
  assert.ok(names.includes('octipus_health'), 'core tools stay');
});

test('tools that need a capability that is not configured are hidden; configured ones are listed', { timeout: 10000 }, async t => {
  const backend = createServer((req, res) => {
    res.setHeader('Content-Type', 'application/json');
    res.end(JSON.stringify(req.url === '/api/modules'
      ? { modules: [], enabled: ['people'], capabilities: [{ id: 'embedding', on: false }] }
      : {}));
  });
  await new Promise(resolve => backend.listen(0, '127.0.0.1', resolve));
  t.after(() => new Promise(resolve => { backend.close(resolve); backend.closeAllConnections(); }));
  const client = new Client({ name: 'capabilities-smoke', version: '1' });
  t.after(() => client.close());
  await client.connect(new StdioClientTransport({ ...serverCommand(),
    env: { OCTIPUS_URL: `http://127.0.0.1:${backend.address().port}`, OCTIPUS_API_KEY: 'k' }, stderr: 'pipe' }));
  let names = [];
  // Wait for the first sync (people turns on with it).
  for (let i = 0; i < 50 && !names.includes('octipus_list_profiles'); i++) {
    names = (await client.listTools()).tools.map(tool => tool.name);
    if (!names.includes('octipus_list_profiles')) await new Promise(resolve => setTimeout(resolve, 50));
  }
  assert.ok(names.includes('octipus_list_profiles'), 'synced');
  for (const gated of ['octipus_search_knowledge', 'octipus_read_knowledge', 'octipus_index_file', 'octipus_search_notes']) {
    assert.ok(!names.includes(gated), `${gated} needs an embedding model`);
  }
  assert.ok(names.includes('octipus_write_note'), 'notes without search stay');
  assert.ok(names.includes('octipus_list_memories'), 'memories can still be listed');
});
