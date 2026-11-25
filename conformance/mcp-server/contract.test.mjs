// tools/list of the server under test equals contract/mcp-tools.json, for
// the full toolset (every module and capability on) and the compact one.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import { listen, serverCommand } from './entry.mjs';

const contract = JSON.parse(readFileSync(new URL('../../contract/mcp-tools.json', import.meta.url), 'utf8'));
const gating = contract.tools.map(tool => tool.gating).filter(Boolean);
const modules = [...new Set(gating.flatMap(g => g.modules))];
const capabilities = [...new Set(gating.flatMap(g => g.capabilities))].map(id => ({ id, on: true }));
// The fields the contract records; `execution` (Node SDK: always taskSupport "forbidden") is not part of it.
const shape = ({ name, description, inputSchema }) => ({ name, description, inputSchema });
const byName = (a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0);

async function connect(t, args) {
  const url = await listen(t, (req, res) => {
    res.setHeader('Content-Type', 'application/json');
    res.end(JSON.stringify(req.url === '/api/modules' ? { enabled: modules, capabilities } : {}));
  });
  const client = new Client({ name: 'contract', version: '1' });
  t.after(() => client.close());
  await client.connect(new StdioClientTransport({ ...serverCommand(args), env: { OCTIPUS_URL: url, OCTIPUS_API_KEY: 'k' }, stderr: 'pipe' }));
  return client;
}

test('full toolset tools/list equals the contract', { timeout: 15000 }, async t => {
  const client = await connect(t, []);
  let tools = [];
  for (let i = 0; i < 50 && tools.length < contract.counts.tools; i++) {
    tools = (await client.listTools()).tools;
    if (tools.length < contract.counts.tools) await new Promise(resolve => setTimeout(resolve, 50));
  }
  assert.deepEqual(tools.map(shape).sort(byName), contract.tools.map(shape));
  for (const tool of tools) {
    const extra = Object.keys(tool).filter(key => !['name', 'description', 'inputSchema', 'execution'].includes(key));
    assert.deepEqual(extra, [], `${tool.name} has fields the contract does not know`);
  }
});

test('compact toolset tools/list equals the contract', { timeout: 15000 }, async t => {
  const client = await connect(t, ['--toolset', 'compact']);
  const tools = (await client.listTools()).tools;
  assert.deepEqual(tools.map(shape).sort(byName), contract.toolsets.compact.map(shape));
});
