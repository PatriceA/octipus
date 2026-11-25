// Boundary checks shared by the Node oracle and Rust implementation.
import assert from 'node:assert/strict';
import test from 'node:test';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import { listen, serverCommand } from './entry.mjs';

async function fixture(t, respond = request => request) {
  const requests = [];
  const url = await listen(t, async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const raw = Buffer.concat(chunks).toString();
    res.setHeader('Content-Type', 'application/json');
    if (req.url === '/api/modules') {
      res.end(JSON.stringify({ enabled: ['artifacts'], capabilities: [] }));
      return;
    }
    const request = { method: req.method, path: req.url, body: raw ? JSON.parse(raw) : null };
    requests.push(request);
    res.end(JSON.stringify(respond(request)));
  });
  const client = new Client({ name: 'handler-edges', version: '1' });
  t.after(() => client.close());
  await client.connect(new StdioClientTransport({
    ...serverCommand([]), env: { OCTIPUS_URL: url, OCTIPUS_API_KEY: 'fixture-key' }, stderr: 'pipe',
  }));
  // Initial module sync may complete after the protocol handshake.
  for (let i = 0; i < 100; i++) {
    if ((await client.listTools()).tools.some(tool => tool.name === 'octipus_get_artifact_spec')) return { client, requests };
    await new Promise(resolve => setTimeout(resolve, 10));
  }
  assert.fail('artifact module never became visible');
}

test('invalid schema inputs never dispatch REST calls; next valid call still works', async t => {
  const { client, requests } = await fixture(t);
  const invalid = [
    ['octipus_update_setting', { key: 'theme', value: null }],
    ['octipus_get_artifact_spec', {}],
    ['octipus_fetch_page', { url: 'no scheme' }],
    ['octipus_list_notes', { limit: '5' }],
  ];
  for (const [name, args] of invalid) {
    const result = await client.callTool({ name, arguments: args });
    assert.equal(result.isError, true, name);
    assert.equal(requests.length, 0, `${name} reached REST despite validation failure`);
  }
  const result = await client.callTool({ name: 'octipus_get_setting', arguments: { key: 'theme' } });
  assert.notEqual(result.isError, true);
  assert.deepEqual(requests, [{ method: 'GET', path: '/api/settings/theme', body: null }]);
});

test('artifact slug encoding preserves Unicode and escapes path, query and fragment delimiters', async t => {
  const { client, requests } = await fixture(t);
  const slug = "a /?&#%+ü😀!'()*~";
  const result = await client.callTool({ name: 'octipus_get_artifact_spec', arguments: { slugOrId: slug } });
  assert.notEqual(result.isError, true);
  assert.deepEqual(requests, [{ method: 'GET', path: `/api/artifacts/spec/${encodeURIComponent(slug)}`, body: null }]);
});

test('setting parser forwards JSON scalars and containers, retaining non-JSON strings', async t => {
  const { client, requests } = await fixture(t);
  const cases = [
    ['null', null], ['false', false], ['0', 0], ['""', ''], ['[]', []], ['{}', {}],
    ['{"__proto__":{"safe":true},"items":[0,false,null]}', JSON.parse('{"__proto__":{"safe":true},"items":[0,false,null]}')],
    ['', ''], ['  not JSON  ', '  not JSON  '],
  ];
  for (const [value, expected] of cases) {
    const result = await client.callTool({ name: 'octipus_update_setting', arguments: { key: 'edge', value } });
    assert.notEqual(result.isError, true, value);
    assert.deepEqual(requests.at(-1), { method: 'PUT', path: '/api/settings/edge', body: { value: expected } });
  }
  assert.equal(requests.length, cases.length);
});

test('invalid recurring-task JSON does not dispatch a partial update', async t => {
  const { client, requests } = await fixture(t);
  const result = await client.callTool({ name: 'octipus_update_recurring_task', arguments: {
    hook_id: 'h1', name: 'must not save', trigger_config: '{}', action_config: '{broken',
  } });
  assert.equal(result.isError, true);
  assert.match(result.content[0].text, /Failed:/);
  assert.deepEqual(requests, []);
});

test('text equal to the old undefined-text sentinel is returned; missing text stays a protocol error', async t => {
  const sentinel = '\uFDD1octipus:undefined-text';
  let reply = { response: sentinel };
  const { client } = await fixture(t, () => reply);
  const args = { name: 'octipus_send_agent_message', arguments: { agent_id: 'a1', message: 'status?' } };
  const result = await client.callTool(args);
  assert.notEqual(result.isError, true);
  assert.deepEqual(result.content, [{ type: 'text', text: sentinel }]);
  reply = {};
  await assert.rejects(client.callTool(args), err => err.code === -32602 && /Invalid tools\/call result/.test(err.message));
});
