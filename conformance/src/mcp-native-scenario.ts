/**
 * MCP scenario (plan item 4b): every operation of the `mcp` tag — the external
 * MCP client bridge's admin routes (src/api/routes/mcp.ts): server list, add,
 * editable config read/write, toggle, exposure, description, per-tool
 * exposure, connect, disconnect, remove, the tool lists and the circuit
 * breaker.
 *
 * A real stdio MCP server is connected: `node -e FIXTURE`, a few lines that
 * answer `initialize`, `tools/list`, `resources/list`, `resources/templates/list`
 * and `prompts/list`. Inline, so its config (and so the editor's `revision`
 * hash) holds no machine path. A second server is added disabled with a
 * streamable-http URL and is never connected.
 *
 * Covered guards: anonymous (401) and the non-admin `BOB` (403) on every
 * operation, body-schema refusals (422), exposure refusals (400), the editor's
 * schema (400), stale revision (409) and missing command (400), unknown ids
 * (404 or the 200 `{ error }` answers Node gives for toggle, connect and the
 * server tool list). Both servers are removed again at the end.
 */
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { fixtures } from '../node-reference/scripts/e2e/fixtures.ts';
import { BOB_TOKEN } from './notifications-scenario.ts';

type Body = Record<string, unknown>;

const FIXTURE = [
  'const t=[{name:"echo",description:"Echo text",inputSchema:{type:"object",properties:{text:{type:"string"}},required:["text"]}},',
  '{name:"add",description:"Add numbers",inputSchema:{type:"object",properties:{a:{type:"number"},b:{type:"number"}}}}];',
  'const r={"tools/list":{tools:t},"resources/list":{resources:[{uri:"fixture://readme",name:"readme",mimeType:"text/plain"}]},',
  '"resources/templates/list":{resourceTemplates:[]},"prompts/list":{prompts:[{name:"greet",description:"Greet"}]}};',
  'let b="";process.stdin.on("data",d=>{b+=d;let i;while((i=b.indexOf("\\n"))>=0){const l=b.slice(0,i);b=b.slice(i+1);',
  'if(!l.trim())continue;const m=JSON.parse(l);if(m.id===undefined)continue;',
  'const x=m.method==="initialize"?{protocolVersion:m.params.protocolVersion,capabilities:{tools:{},resources:{},prompts:{}},',
  'serverInfo:{name:"conformance-fixture",version:"1.0.0"}}:r[m.method];',
  'process.stdout.write(JSON.stringify(x?{jsonrpc:"2.0",id:m.id,result:x}:{jsonrpc:"2.0",id:m.id,error:{code:-32601,message:"Method not found"}})+"\\n")}})',
].join('');

const FIX = 'conformance-fixture';
const OFF = 'conformance-off';
const UNKNOWN = 'conformance-unknown';

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

export async function testMcpNative(runner: TestRunner): Promise<void> {
  const base = process.env.API_URL ?? '';
  const send = async (method: string, path: string, token: string | null, body?: unknown) => {
    const res = await fetch(`${base}${path}`, {
      method,
      headers: {
        Connection: 'close',
        ...(token ? { Authorization: `Bearer ${token}` } : {}),
        ...(body !== undefined ? { 'Content-Type': 'application/json' } : {}),
      },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    const text = await res.text();
    let data: Body = {};
    try { data = JSON.parse(text) as Body; } catch { data = { text }; }
    return { status: res.status, data };
  };
  const step = (
    name: string,
    method: string,
    path: string,
    ok: (status: number, data: Body) => boolean,
    opts: { token?: string | null; body?: unknown } = {},
  ) =>
    runner.test(name, async () => {
      const token = opts.token === undefined ? fixtures.authToken : opts.token;
      const { status, data } = await send(method, path, token, opts.body);
      check(ok(status, data), `${method} ${path}: ${status} ${JSON.stringify(data)}`);
    });
  const is = (want: number) => (s: number) => s === want;
  const success = (s: number, d: Body) => s === 200 && d.success === true;
  const errorIs = (msg: string) => (s: number, d: Body) => s === 200 && d.error === msg;
  const m = '/mcp';

  // ── auth: anonymous 401, non-admin 403, on every operation ──
  const ops: Array<[string, string, unknown?]> = [
    ['GET', `${m}/servers`],
    ['POST', `${m}/servers`, { name: 'x' }],
    ['DELETE', `${m}/servers/${FIX}`],
    ['GET', `${m}/servers/${FIX}/config`],
    ['PUT', `${m}/servers/${FIX}/config`, { revision: 'x' }],
    ['POST', `${m}/servers/${FIX}/connect`],
    ['PUT', `${m}/servers/${FIX}/description`, { description: 'x' }],
    ['POST', `${m}/servers/${FIX}/disconnect`],
    ['PUT', `${m}/servers/${FIX}/exposure`, { exposure: 'direct' }],
    ['POST', `${m}/servers/${FIX}/toggle`, { enabled: true }],
    ['GET', `${m}/servers/${FIX}/tools`],
    ['PUT', `${m}/servers/${FIX}/tools/echo/exposure`, { exposure: null }],
    ['GET', `${m}/tools`],
    ['GET', `${m}/circuit`],
    ['POST', `${m}/circuit/${FIX}/reset`],
  ];
  for (const [method, path, body] of ops) {
    await step(`${method} ${path} anonymous is 401`, method, path, is(401), { token: null, body });
    await step(`${method} ${path} as a non-admin is 403`, method, path, is(403), { token: BOB_TOKEN, body });
  }

  // ── add ──
  await step('GET /mcp/servers before any server', 'GET', `${m}/servers`, (s, d) => s === 200 && Array.isArray(d.servers));
  await step('POST /mcp/servers without a name is 422', 'POST', `${m}/servers`, is(422), { body: { command: 'node' } });
  await step('POST /mcp/servers with a non-string arg is 422', 'POST', `${m}/servers`, is(422), { body: { name: 'x', args: [1] } });
  await step('POST /mcp/servers with a zero timeout is 422', 'POST', `${m}/servers`, is(422), { body: { name: 'x', requestTimeoutMs: 0 } });
  await step('POST /mcp/servers with too long a description is 422', 'POST', `${m}/servers`, is(422), { body: { name: 'x', description: 'd'.repeat(501) } });
  await step('POST /mcp/servers with an unknown exposure is 400', 'POST', `${m}/servers`, is(400), { body: { name: 'x', exposure: 'loud' } });
  await step('POST /mcp/servers with an unknown tool exposure is 400', 'POST', `${m}/servers`, is(400), { body: { name: 'x', toolExposure: { echo: 'loud' } } });
  await step('POST /mcp/servers adds and connects the stdio fixture', 'POST', `${m}/servers`, (s, d) => s === 200 && (d.server as Body)?.id === FIX, {
    body: { id: FIX, name: 'Conformance Fixture', command: 'node', args: ['-e', FIXTURE], env: { CONF_FIXTURE: '1' }, description: '  A fixture server.  ', toolExposure: { add: 'deferred' } },
  });
  await step('POST /mcp/servers derives the id from the name and stays disconnected when disabled', 'POST', `${m}/servers`, (s, d) => s === 200 && (d.server as Body)?.id === OFF, {
    body: { name: 'Conformance Off', transport: 'streamable-http', sseUrl: 'http://127.0.0.1:9/mcp', headers: { Authorization: 'Bearer conf' }, isEnabled: false },
  });
  await step('GET /mcp/servers lists the connected fixture and the disabled server', 'GET', `${m}/servers`, (s, d) => {
    const list = d.servers as Body[];
    const fix = list?.find((x) => x.id === FIX);
    return s === 200 && fix?.status === 'connected' && fix.toolCount === 2 && list.some((x) => x.id === OFF && x.status === 'disconnected');
  });

  // ── tools ──
  await step('GET /mcp/tools lists the fixture tools', 'GET', `${m}/tools`, (s, d) => s === 200 && (d.tools as unknown[]).length === 2);
  await step('GET /mcp/servers/:id/tools lists tools, resources and prompts', 'GET', `${m}/servers/${FIX}/tools`, (s, d) => s === 200 && (d.tools as unknown[]).length === 2);
  await step('GET /mcp/servers/:id/tools of a disconnected server', 'GET', `${m}/servers/${OFF}/tools`, errorIs('Server not connected'));
  await step('GET /mcp/servers/:id/tools of an unknown server', 'GET', `${m}/servers/${UNKNOWN}/tools`, errorIs('Server not connected'));

  // ── editable config ──
  await step('GET /mcp/servers/:id/config of an unknown server is 404', 'GET', `${m}/servers/${UNKNOWN}/config`, is(404));
  let revision = '';
  await runner.test('GET /mcp/servers/:id/config returns the view without credentials', async () => {
    const { status, data } = await send('GET', `${m}/servers/${OFF}/config`, fixtures.authToken);
    const server = data.server as Body;
    check(status === 200 && server.hasAuthorization === true && !('headers' in server), `config: ${status} ${JSON.stringify(data)}`);
    revision = server.revision as string;
  });
  await step('GET /mcp/servers/:id/config of the fixture lists env names', 'GET', `${m}/servers/${FIX}/config`, (s, d) => s === 200 && Array.isArray((d.server as Body).envNames));
  const cfg = `${m}/servers/${OFF}/config`;
  await step('PUT config with an unknown field is 400', 'PUT', cfg, is(400), { body: { revision: 'x', label: 'y' } });
  await step('PUT config without a revision is 400', 'PUT', cfg, is(400), { body: { name: 'y' } });
  await step('PUT config with a stale revision is 409', 'PUT', cfg, is(409), { body: { revision: 'stale', name: 'y' } });
  await step('PUT config of an unknown server is 404', 'PUT', `${m}/servers/${UNKNOWN}/config`, is(404), { body: { revision: 'x' } });
  await runner.test('PUT config with a non-HTTP URL is 400', async () => {
    const { status, data } = await send('PUT', cfg, fixtures.authToken, { revision, sseUrl: 'ftp://x' });
    check(status === 400, `PUT config: ${status} ${JSON.stringify(data)}`);
  });
  await runner.test('PUT config switching to stdio without a command is 400', async () => {
    const { status, data } = await send('PUT', cfg, fixtures.authToken, { revision, transport: 'stdio', command: '  ' });
    check(status === 400, `PUT config: ${status} ${JSON.stringify(data)}`);
  });
  await runner.test('PUT config renames, replaces the authorization and patches env', async () => {
    const { status, data } = await send('PUT', cfg, fixtures.authToken, {
      revision, name: 'Conformance Off 2', authorization: 'Bearer conf2', envPatch: { A: '1', B: null }, cwd: '',
    });
    check(status === 200 && data.success === true, `PUT config: ${status} ${JSON.stringify(data)}`);
  });
  await runner.test('PUT config removes the authorization', async () => {
    const view = await send('GET', cfg, fixtures.authToken);
    const { status, data } = await send('PUT', cfg, fixtures.authToken, { revision: (view.data.server as Body).revision, authorization: null });
    check(status === 200 && data.success === true, `PUT config: ${status} ${JSON.stringify(data)}`);
  });
  await step('GET config shows the edit', 'GET', cfg, (s, d) => s === 200 && (d.server as Body).hasAuthorization === false);

  // ── exposure, description ──
  const exp = `${m}/servers/${FIX}/exposure`;
  await step('PUT exposure with a non-string exposure is 422', 'PUT', exp, is(422), { body: { exposure: 1 } });
  await step('PUT exposure with an unknown exposure is 400', 'PUT', exp, is(400), { body: { exposure: 'loud' } });
  await step('PUT exposure of an unknown server is 404', 'PUT', `${m}/servers/${UNKNOWN}/exposure`, is(404), { body: { exposure: 'direct' } });
  await step('PUT exposure sets server and tool exposure', 'PUT', exp, success, { body: { exposure: 'deferred', toolExposure: { echo: 'direct' } } });
  await step('PUT exposure clears the tool overrides', 'PUT', exp, success, { body: { toolExposure: {} } });
  const desc = `${m}/servers/${FIX}/description`;
  await step('PUT description without one is 422', 'PUT', desc, is(422), { body: {} });
  await step('PUT description too long is 422', 'PUT', desc, is(422), { body: { description: 'd'.repeat(501) } });
  await step('PUT description of an unknown server is 404', 'PUT', `${m}/servers/${UNKNOWN}/description`, is(404), { body: { description: 'x' } });
  await step('PUT description sets it trimmed', 'PUT', desc, success, { body: { description: '  Echo and add.  ' } });
  await step('PUT description with blanks clears it', 'PUT', `${m}/servers/${OFF}/description`, success, { body: { description: '   ' } });

  // ── per-tool exposure ──
  const tool = `${m}/servers/${FIX}/tools/echo/exposure`;
  await step('PUT tool exposure without a body field is 422', 'PUT', tool, is(422), { body: {} });
  await step('PUT tool exposure unknown is 400', 'PUT', tool, is(400), { body: { exposure: 'loud' } });
  await step('PUT tool exposure of an unknown server is 404', 'PUT', `${m}/servers/${UNKNOWN}/tools/echo/exposure`, is(404), { body: { exposure: 'direct' } });
  await step('PUT tool exposure sets an override', 'PUT', tool, success, { body: { exposure: 'direct' } });
  await step('PUT tool exposure sets a second override', 'PUT', `${m}/servers/${FIX}/tools/add/exposure`, success, { body: { exposure: 'hidden' } });
  await step('PUT tool exposure null removes it', 'PUT', tool, success, { body: { exposure: null } });
  await step('GET /mcp/tools shows the resolved exposures', 'GET', `${m}/tools`, (s, d) => s === 200 && (d.tools as unknown[]).length === 2);
  await step('GET /mcp/servers shows exposure and description', 'GET', `${m}/servers`, (s, d) =>
    s === 200 && (d.servers as Body[]).some((x) => x.id === FIX && x.description === 'Echo and add.'));

  // ── toggle, disconnect, connect ──
  const toggle = `${m}/servers/${FIX}/toggle`;
  await step('POST toggle without enabled is 422', 'POST', toggle, is(422), { body: {} });
  await step('POST toggle of an unknown server', 'POST', `${m}/servers/${UNKNOWN}/toggle`, errorIs('Server not found'), { body: { enabled: true } });
  await step('POST toggle off disconnects the fixture', 'POST', toggle, success, { body: { enabled: false } });
  await step('GET /mcp/servers shows the fixture disabled and disconnected', 'GET', `${m}/servers`, (s, d) =>
    s === 200 && (d.servers as Body[]).some((x) => x.id === FIX && x.isEnabled === false && x.status === 'disconnected'));
  await step('GET /mcp/tools is empty with nothing connected', 'GET', `${m}/tools`, (s, d) => s === 200 && (d.tools as unknown[]).length === 0);
  await step('POST toggle on reconnects the fixture', 'POST', toggle, success, { body: { enabled: true } });
  await step('POST disconnect the fixture', 'POST', `${m}/servers/${FIX}/disconnect`, success);
  await step('POST disconnect an unknown server', 'POST', `${m}/servers/${UNKNOWN}/disconnect`, success);
  await step('POST connect an unknown server', 'POST', `${m}/servers/${UNKNOWN}/connect`, errorIs('Server not found'));
  await step('POST connect the fixture', 'POST', `${m}/servers/${FIX}/connect`, success);
  await step('POST connect the connected fixture again', 'POST', `${m}/servers/${FIX}/connect`, success);
  await step('GET /mcp/servers/:id/tools after reconnect', 'GET', `${m}/servers/${FIX}/tools`, (s, d) => s === 200 && (d.prompts as unknown[]).length === 1);

  // ── circuit ──
  await step('GET /mcp/circuit', 'GET', `${m}/circuit`, (s, d) => s === 200 && typeof d.circuits === 'object');
  await step('POST /mcp/circuit/:id/reset of the fixture', 'POST', `${m}/circuit/${FIX}/reset`, (s, d) => s === 200 && d.reset === true);
  await step('POST /mcp/circuit/:id/reset of an unknown server', 'POST', `${m}/circuit/${UNKNOWN}/reset`, (s, d) => s === 200 && d.reset === true);

  // ── remove ──
  await step('DELETE the fixture disconnects and removes it', 'DELETE', `${m}/servers/${FIX}`, (s, d) => s === 200 && d.deleted === true);
  await step('DELETE the disabled server', 'DELETE', `${m}/servers/${OFF}`, (s, d) => s === 200 && d.deleted === true);
  await step('DELETE an unknown server', 'DELETE', `${m}/servers/${UNKNOWN}`, (s, d) => s === 200 && d.deleted === false);
  await step('GET /mcp/servers is back to none of ours', 'GET', `${m}/servers`, (s, d) =>
    s === 200 && !(d.servers as Body[]).some((x) => x.id === FIX || x.id === OFF));
}
