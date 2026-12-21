// Black-box test of the agent bridge's shell fallback (mcp-server/src/agent-bridge-client.ts;
// Rust: `octipus-mcp agent-bridge-client`): output line, exit code and stderr per case.
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import test from 'node:test';
import { bridgeClientCommand, listen } from './entry.mjs';

function run(args, env) {
  const { command, args: argv } = bridgeClientCommand(args);
  return new Promise(resolve => {
    execFile(command, argv, { env: { PATH: process.env.PATH, ...env } }, (err, stdout, stderr) => {
      resolve({ code: err ? err.code : 0, stdout, stderr });
    });
  });
}

test('tools and call forward to the parent capability; isError and failures exit 1', { timeout: 15000 }, async t => {
  const seen = [];
  const url = await listen(t, async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    seen.push({ method: req.method, path: req.url, auth: req.headers.authorization, body: Buffer.concat(chunks).toString() });
    res.setHeader('Content-Type', 'application/json');
    if (req.url === '/tools') res.end(JSON.stringify({ tools: [{ name: 'update_work_plan', inputSchema: { type: 'object' } }] }));
    else if (JSON.parse(Buffer.concat(chunks).toString()).name === 'denied') { res.statusCode = 403; res.end(JSON.stringify({ error: 'not issued' })); }
    else if (JSON.parse(Buffer.concat(chunks).toString()).name === 'broken') res.end('{oops');
    else res.end(JSON.stringify({ isError: req.url === '/call' && seen.length > 2, content: [{ type: 'text', text: 'ok' }] }));
  });
  const env = { OCTIPUS_AGENT_URL: url, OCTIPUS_AGENT_KEY: 'cap' };
  assert.deepEqual(await run(['tools'], env), { code: 0, stdout: '{"tools":[{"name":"update_work_plan","inputSchema":{"type":"object"}}]}\n', stderr: '' });
  assert.deepEqual(await run(['call', 'update_work_plan', '{"revision":3}'], env), { code: 0, stdout: '{"isError":false,"content":[{"type":"text","text":"ok"}]}\n', stderr: '' });
  assert.deepEqual(await run(['call', 'update_work_plan'], env), { code: 1, stdout: '{"isError":true,"content":[{"type":"text","text":"ok"}]}\n', stderr: '' });
  assert.deepEqual(await run(['call', 'denied', '{}'], env), { code: 1, stdout: '', stderr: 'Agent bridge rejected request (403): {"error":"not issued"}\n' });
  assert.deepEqual(await run(['call', 'broken', '{}'], env), { code: 1, stdout: '', stderr: 'Expected property name or \'}\' in JSON at position 1 (line 1 column 2)\n' });
  assert.deepEqual(seen.map(s => [s.method, s.path, s.auth, s.body]), [
    ['GET', '/tools', 'Bearer cap', ''],
    ['POST', '/call', 'Bearer cap', '{"name":"update_work_plan","arguments":{"revision":3}}'],
    ['POST', '/call', 'Bearer cap', '{"name":"update_work_plan","arguments":{}}'],
    ['POST', '/call', 'Bearer cap', '{"name":"denied","arguments":{}}'],
    ['POST', '/call', 'Bearer cap', '{"name":"broken","arguments":{}}'],
  ]);
});

test('usage, bad arguments and a non-loopback endpoint fail before any request', { timeout: 15000 }, async () => {
  const env = { OCTIPUS_AGENT_URL: 'http://127.0.0.1:9/', OCTIPUS_AGENT_KEY: 'cap' };
  assert.deepEqual(await run([], env), { code: 1, stdout: '', stderr: 'Usage: tools | call <tool-name> <JSON arguments>\n' });
  assert.deepEqual(await run(['call', 'x', '{bad'], env), { code: 1, stdout: '', stderr: 'Expected property name or \'}\' in JSON at position 1 (line 1 column 2)\n' });
  assert.deepEqual(await run(['tools'], { ...env, OCTIPUS_AGENT_URL: 'http://example.com/' }), { code: 1, stdout: '', stderr: 'Agent bridge must be an HTTP loopback endpoint\n' });
  assert.deepEqual(await run(['tools'], { OCTIPUS_AGENT_URL: 'http://127.0.0.1:9/' }), { code: 1, stdout: '', stderr: 'Missing agent bridge capability\n' });
});

test('shell fallback does not follow redirects or leak capability to another endpoint', { timeout: 15000 }, async t => {
  const leaked = [];
  const destination = await listen(t, (req, res) => {
    leaked.push(req.headers.authorization);
    res.end('{}');
  });
  const origin = await listen(t, (_req, res) => {
    res.writeHead(302, { Location: `${destination}/stolen`, 'Content-Type': 'application/json' });
    res.end('{"error":"redirect denied"}');
  });
  assert.deepEqual(await run(['call', 'x', '{}'], { OCTIPUS_AGENT_URL: origin, OCTIPUS_AGENT_KEY: 'fixture-capability' }), {
    code: 1, stdout: '', stderr: 'Agent bridge rejected request (302): {"error":"redirect denied"}\n',
  });
  assert.deepEqual(leaked, []);
});

test('shell fallback preserves JSON argument values and JavaScript isError truthiness', { timeout: 15000 }, async t => {
  let received;
  let isError;
  const url = await listen(t, async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    received = JSON.parse(Buffer.concat(chunks).toString());
    res.setHeader('Content-Type', 'application/json');
    res.end(JSON.stringify({ isError, content: [] }));
  });
  const env = { OCTIPUS_AGENT_URL: url, OCTIPUS_AGENT_KEY: 'fixture-capability' };
  for (const value of [null, false, 0, '', [], { nested: ['ü😀', null, false] }]) {
    isError = value;
    const result = await run(['call', 'edge', JSON.stringify(value)], env);
    assert.deepEqual(received, { name: 'edge', arguments: value });
    assert.deepEqual(result, { code: value ? 1 : 0, stdout: `${JSON.stringify({ isError: value, content: [] })}\n`, stderr: '' });
  }
});
