// Black-box copy of mcp-server/test/compact.test.mjs run against Node or Rust
// (entry.mjs). parseToolset and rankTools are internals of the Node build:
// their cases run here through the process (unknown toolset, search order).
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import test from 'node:test';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import { listen, serverCommand } from './entry.mjs';

async function backend(t) {
  return listen(t, (req, res) => {
    res.setHeader('Content-Type', 'application/json');
    // No modules or capabilities on: their tools stay hidden.
    if (req.url === '/api/modules') return res.end(JSON.stringify({ enabled: [], capabilities: [{ id: 'embedding', on: false }] }));
    res.end(JSON.stringify({ fixture: 'compact', path: req.url }));
  });
}

async function connect(t, url, extra = {}) {
  const client = new Client({ name: 'compact-test', version: '1' });
  t.after(() => client.close());
  await client.connect(new StdioClientTransport({
    ...serverCommand(extra.args ?? []),
    env: { OCTIPUS_URL: url, OCTIPUS_API_KEY: 'token', ...(extra.env ?? {}) },
    stderr: 'pipe',
  }));
  return client;
}

const json = result => JSON.parse(result.content[0].text);

test('compact toolset lists three tools that search, describe and call the full set', { timeout: 15000 }, async t => {
  const client = await connect(t, await backend(t), { args: ['--toolset', 'compact'] });
  assert.deepEqual((await client.listTools()).tools.map(tool => tool.name).sort(),
    ['octipus_call_tool', 'octipus_describe_tool', 'octipus_search_tools']);

  const found = json(await client.callTool({ name: 'octipus_search_tools', arguments: { query: 'health status' } }));
  assert.ok(found.tools.some(tool => tool.name === 'octipus_health'));
  assert.ok(found.available > 50);

  const described = json(await client.callTool({ name: 'octipus_describe_tool', arguments: { name: 'octipus_health' } }));
  assert.equal(described.name, 'octipus_health');
  assert.equal(described.inputSchema.type, 'object');

  const called = await client.callTool({ name: 'octipus_call_tool', arguments: { name: 'octipus_health', arguments: {} } });
  assert.notEqual(called.isError, true);
  assert.deepEqual(json(called), { fixture: 'compact', path: '/api/health/detailed' });
});

test('compact toolset refuses unknown, module-gated and recursive calls as tool errors', { timeout: 15000 }, async t => {
  const client = await connect(t, await backend(t), { env: { OCTIPUS_MCP_TOOLSET: 'compact' } });
  const unknown = await client.callTool({ name: 'octipus_call_tool', arguments: { name: 'nope' } });
  assert.equal(unknown.isError, true);
  assert.equal(unknown.content[0].text, 'MCP error -32602: Tool nope not found');
  // The knowledge tools need an embedding model, which this backend does not report.
  const gated = await client.callTool({ name: 'octipus_describe_tool', arguments: { name: 'octipus_search_knowledge' } });
  assert.equal(gated.isError, true);
  const recursive = await client.callTool({ name: 'octipus_call_tool', arguments: { name: 'octipus_call_tool', arguments: {} } });
  assert.equal(recursive.isError, true);
});

test('the full toolset stays the default', { timeout: 15000 }, async t => {
  const client = await connect(t, await backend(t));
  const names = (await client.listTools()).tools.map(tool => tool.name);
  assert.ok(names.includes('octipus_health'));
  assert.ok(!names.includes('octipus_call_tool'));
});

test('an unknown toolset is an error, not a silent full set', { timeout: 15000 }, async () => {
  const { command, args } = serverCommand(['--toolset', 'tiny']);
  const child = spawn(command, args, { env: { PATH: process.env.PATH, OCTIPUS_URL: 'http://127.0.0.1:9' }, stdio: ['pipe', 'ignore', 'pipe'] });
  let stderr = '';
  child.stderr.on('data', chunk => { stderr += chunk; });
  const code = await new Promise(resolve => child.once('exit', resolve));
  assert.equal(code, 1);
  assert.match(stderr, /Unknown toolset "tiny"/);
});

test('search orders by matched words, then name', { timeout: 15000 }, async t => {
  const client = await connect(t, await backend(t), { args: ['--toolset', 'compact'] });
  const found = json(await client.callTool({ name: 'octipus_search_tools', arguments: { query: 'spawn agent', limit: 3 } }));
  // Two words each; ties in name order (a create_recurring_task description mentions spawning agents).
  assert.deepEqual(found.tools.map(tool => tool.name), ['octipus_create_recurring_task', 'octipus_spawn_agent', 'octipus_get_agent_activity']);
  const none = json(await client.callTool({ name: 'octipus_search_tools', arguments: { query: 'zzz' } }));
  assert.deepEqual(none.tools, []);
  assert.match(none.hint, /No tool matched/);
});
