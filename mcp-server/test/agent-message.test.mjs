import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import test from 'node:test';
import { OctiClient } from '../dist/client.js';
import { registerAgentTools } from '../dist/tools/agents.js';

test('agent-message bridge preserves API failures and asynchronous acceptance', async t => {
  const previousKey = process.env.OCTIPUS_API_KEY;
  process.env.OCTIPUS_API_KEY = 'agent-message-test-token';
  t.after(() => {
    if (previousKey === undefined) delete process.env.OCTIPUS_API_KEY;
    else process.env.OCTIPUS_API_KEY = previousKey;
  });
  let reply = { status: 'processing' };
  let status = 200;
  const requests = [];
  const backend = createServer(async (req, res) => {
    let body = '';
    for await (const part of req) body += part;
    requests.push({ path: req.url, method: req.method, body: JSON.parse(body) });
    res.writeHead(status, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify(reply));
  });
  await new Promise(resolve => backend.listen(0, '127.0.0.1', resolve));
  t.after(() => new Promise(resolve => backend.close(resolve)));
  const client = new OctiClient(`http://127.0.0.1:${backend.address().port}`);
  const handlers = new Map();
  registerAgentTools({ tool(name, _description, _schema, handler) { handlers.set(name, handler); } }, client);
  const send = handlers.get('octipus_send_agent_message');

  await t.test('processing is an acceptance receipt, not a completed response', async () => {
    const result = await send({ agent_id: 'a1', message: 'continue the review' });
    assert.equal(result.isError, undefined);
    assert.equal(typeof result.content[0].text, 'string');
    assert.match(result.content[0].text, /accepted/i);
    assert.match(result.content[0].text, /processing/);
    assert.match(result.content[0].text, /octipus_get_agent_events/);
    assert.match(result.content[0].text, /a1/);
    assert.deepEqual(requests[0], { path: '/api/agents/a1/message', method: 'POST', body: { message: 'continue the review' } });
  });
  for (const error of ['Agent is busy', 'Agent not found', 'Not authenticated']) {
    await t.test(`HTTP 200 error remains a tool failure: ${error}`, async () => {
      reply = { error };
      const result = await send({ agent_id: 'a1', message: 'continue' });
      assert.equal(result.isError, true);
      assert.ok(result.content[0].text.includes(error));
    });
  }
  await t.test('legacy synchronous response is preserved', async () => {
    reply = { response: 'review completed' };
    const result = await send({ agent_id: 'a1', message: 'continue' });
    assert.equal(result.content[0].text, 'review completed');
    assert.equal(result.isError, undefined);
  });
  await t.test('unknown success body fails explicitly', async () => {
    reply = {};
    const result = await send({ agent_id: 'a1', message: 'continue' });
    assert.equal(result.isError, true);
    assert.match(result.content[0].text, /unexpected.*response/i);
  });
  await t.test('HTTP authorization failure remains a tool failure', async () => {
    status = 403;
    reply = { error: 'Not authorized' };
    const result = await send({ agent_id: 'a1', message: 'continue' });
    assert.equal(result.isError, true);
    assert.equal(typeof result.content[0].text, 'string');
  });
});
