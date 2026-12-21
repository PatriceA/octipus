/**
 * MCP scenario: the standalone MCP server driving the backend under test.
 *
 * The server runs as its own process over stdio, exactly as CLI models start
 * it: the Node build `mcp-server/dist/index.js`, or with `MCP_SERVER_BIN` that
 * binary (the Rust `octipus-mcp`). Its `OCTIPUS_URL` is a loopback proxy in this
 * process that forwards to the backend through the recording `fetch`, so every
 * backend request the server makes is recorded and compared like any other
 * scenario traffic. Each tool's answer is recorded too (`mcp` in the recording),
 * so a Node-MCP baseline and a Rust-MCP run are compared request for request and
 * result for result.
 *
 * Called: every tool of contract/mcp-tools.json, once, in an order that creates
 * what later calls read (skill, artifact, hook, task, note, profile) and deletes
 * what it can again. Calls whose real work would leave the machine (web pages,
 * mail, channels) or depend on files get arguments the backend refuses
 * deterministically. Each call is one test named `mcp:<tool>`, which
 * `npm run coverage` counts as coverage of that tool; a test fails only when the
 * call itself fails (transport), not when the tool answers with an error.
 */
import { existsSync, readFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { resolve } from 'node:path';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { recordMcp, unrecordedFetch } from './recorder.ts';
import { NODE_REF } from './node-reference.ts';

const REPO = resolve(import.meta.dirname, '../..');
const NODE_ENTRY = resolve(NODE_REF, 'mcp-server/dist/index.js');
const CONTRACT = resolve(REPO, 'contract/mcp-tools.json');
const NO_SUCH_ID = '00000000-0000-4000-8000-000000000000';
const UUID = /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/i;

interface ToolInfo { name: string; inputSchema?: { required?: string[] } }

/** Read-only tools a scenario can call without inventing arguments. */
export const isArgumentFreeRead = (t: ToolInfo): boolean => /^octipus_(list|get)_/.test(t.name) && !(t.inputSchema?.required?.length);

/** `{ command, args }` of the MCP server under test. */
export function mcpServerCommand(): { command: string; args: string[] } {
  const bin = process.env.MCP_SERVER_BIN;
  if (bin) return { command: resolve(bin), args: [] };
  if (!existsSync(NODE_ENTRY)) throw new Error(`${NODE_ENTRY} is missing; run \`npm run build\` in mcp-server/ first`);
  return { command: process.execPath, args: [NODE_ENTRY] };
}

/** A text item as JSON when it is JSON (so key-based normalisation applies), else as text. */
const parsed = (c: { type: string; text?: string }) => {
  if (c.type !== 'text' || typeof c.text !== 'string') return c;
  try {
    return { type: 'text', json: JSON.parse(c.text) as unknown };
  } catch {
    return c;
  }
};

/** The id a creating call answered: `id` of the JSON (or of its `<kind>` member), else the `ID: <uuid>` line. */
function createdId(text: string, kind: string | undefined): string | undefined {
  try {
    const v = JSON.parse(text) as Record<string, { id?: unknown } | unknown>;
    const nested = kind ? (v[kind] as { id?: unknown } | undefined)?.id : undefined;
    const id = typeof v.id === 'string' ? v.id : nested;
    if (typeof id === 'string') return id;
  } catch { /* a text answer */ }
  return text.match(new RegExp(`ID: (${UUID.source})`, 'i'))?.[1] ?? text.match(UUID)?.[0];
}

/** The calls in order. `ids` holds what earlier answers created; a step may read it. */
type Step = [tool: string, args: (ids: Record<string, string>) => Record<string, unknown>, keep?: string];

function steps(sessionId: string): Step[] {
  return [
    // Reads of the backend's state.
    ['octipus_health', () => ({})],
    ['octipus_health_models', () => ({})],
    ['octipus_health_channels', () => ({})],
    ['octipus_server_time', () => ({})],
    ['octipus_model_health', () => ({})],
    ['octipus_gateway_status', () => ({})],
    ['octipus_gateway_connections', () => ({})],
    ['octipus_gateway_adapters', () => ({})],
    ['octipus_list_agents', () => ({})],
    ['octipus_list_audit_log', () => ({})],
    ['octipus_list_documents', () => ({})],
    ['octipus_list_memories', () => ({})],
    ['octipus_list_models', () => ({})],
    ['octipus_list_notes', () => ({})],
    ['octipus_list_pipeline_templates', () => ({})],
    ['octipus_list_pipelines', () => ({})],
    ['octipus_list_plugins', () => ({})],
    ['octipus_list_recurring_tasks', () => ({})],
    ['octipus_list_sessions', () => ({})],
    ['octipus_list_settings', () => ({})],
    ['octipus_list_skills', () => ({})],
    ['list_skills', () => ({})],
    ['octipus_list_tasks', () => ({})],
    ['octipus_list_tools', () => ({})],
    ['octipus_list_channels', () => ({})],
    ['octipus_list_profiles', () => ({})],
    ['octipus_list_artifacts', () => ({})],
    // Settings: change one and put it back.
    ['octipus_get_setting', () => ({ key: 'logging.level' })],
    ['octipus_update_setting', () => ({ key: 'logging.level', value: '"error"' })],
    ['octipus_reset_setting', () => ({ key: 'logging.level' })],
    // Skills: create, read under both names, update under both names, delete.
    ['octipus_create_skill', () => ({ name: 'conformance-mcp-skill', description: 'Created by the MCP scenario', principles: ['Keep it small'] }), 'skill'],
    ['octipus_get_skill', (ids) => ({ skill_id: ids.skill })],
    ['get_skill', (ids) => ({ skill_id: ids.skill })],
    ['octipus_update_skill', (ids) => ({ skill_id: ids.skill, description: 'Updated by the MCP scenario' })],
    ['update_skill', (ids) => ({ skill_id: ids.skill, bestPractices: ['Test it'] })],
    ['octipus_delete_skill', (ids) => ({ skill_id: ids.skill })],
    // Artifacts.
    ['octipus_create_artifact', () => ({ slug: 'conformance-mcp-board', title: 'MCP board', type: 'html', htmlTemplate: '<p>v1</p>', css: 'p{}' }), 'artifact'],
    ['octipus_get_artifact', (ids) => ({ id: ids.artifact })],
    ['octipus_get_artifact_spec', () => ({ slugOrId: 'conformance-mcp-board' })],
    ['octipus_update_artifact', (ids) => ({ id: ids.artifact, htmlTemplate: '<p>v2</p>', changeSummary: 'second version' })],
    ['octipus_list_artifact_versions', (ids) => ({ id: ids.artifact })],
    ['octipus_refresh_artifact', (ids) => ({ id: ids.artifact })],
    ['octipus_mint_artifact_share_link', (ids) => ({ id: ids.artifact, ttlSeconds: 600 })],
    ['octipus_list_artifact_share_links', (ids) => ({ id: ids.artifact })],
    ['octipus_delete_artifact', (ids) => ({ id: ids.artifact })],
    // Hooks (recurring tasks).
    ['octipus_create_recurring_task', () => ({ name: 'Conformance hook', trigger: 'webhook', trigger_config: '{}', action: 'notify', action_config: '{"notifyMessage":"hi"}', is_enabled: false, clientRequestId: 'conformance-mcp-hook' }), 'hook'],
    ['octipus_update_recurring_task', (ids) => ({ hook_id: ids.hook, description: 'Updated', action_config: '{"notifyMessage":"hello"}' })],
    ['octipus_toggle_hook', (ids) => ({ hook_id: ids.hook, enabled: false })],
    ['octipus_delete_recurring_task', (ids) => ({ hook_id: ids.hook })],
    // Tasks.
    ['octipus_create_task', () => ({ title: 'Conformance MCP task', priority: 2, category: 'Conformance', clientRequestId: 'conformance-mcp-task' }), 'task'],
    ['octipus_update_task', (ids) => ({ id: ids.task, notes: 'Updated over MCP' })],
    ['octipus_complete_task', (ids) => ({ id: ids.task })],
    ['octipus_execute_tool', () => ({ tool_id: 'tasks', tool_name: 'list_tasks', args: { status: 'done' } })],
    // Notes.
    ['octipus_write_note', () => ({ title: 'Conformance MCP note', body: 'Links to [[Home]] and #conformance' }), 'note'],
    ['octipus_read_note', (ids) => ({ id: ids.note })],
    ['octipus_search_notes', () => ({ query: 'conformance', limit: 3 })],
    ['octipus_capture_note', () => ({ text: 'captured over MCP', date: '2026-01-02' })],
    // Profiles.
    ['octipus_create_profile', () => ({ name: 'Ada Conformance', relationship: 'colleague' }), 'profile'],
    ['octipus_add_profile_fact', (ids) => ({ id: ids.profile, key: 'city', value: 'Frankfurt' })],
    ['octipus_get_profile', (ids) => ({ id: ids.profile })],
    ['octipus_search_profiles', () => ({ query: 'Frankfurt' })],
    // Knowledge, memory and documents: lookups of ids and paths that do not exist.
    ['octipus_search_knowledge', () => ({ query: 'octipus conformance', limit: 3 })],
    ['octipus_read_knowledge', () => ({ id: NO_SUCH_ID })],
    ['octipus_index_file', () => ({ path: '/nonexistent/conformance.md' })],
    ['octipus_forget_memory', () => ({ id: NO_SUCH_ID })],
    ['octipus_upload_document', () => ({ path: '/nonexistent/conformance.pdf' })],
    ['octipus_get_document', () => ({ document_id: NO_SUCH_ID })],
    ['octipus_delete_document', () => ({ document_id: NO_SUCH_ID })],
    // Calls whose real work would leave the machine get refused arguments or unconfigured providers.
    ['octipus_send_channel_message', () => ({ channel: 'webchat', target: 'conformance-nobody', message: 'hello' })],
    ['octipus_process_emails', () => ({ provider: 'gmail', batchSize: 1 })],
    ['octipus_get_email_summary', () => ({ provider: 'gmail', id: 'conformance-none' })],
    ['octipus_search', () => ({ query: 'octipus conformance', max_results: 2 })],
    ['octipus_fetch_page', () => ({ url: 'http://127.0.0.1:9/conformance' })],
    ['octipus_reload_plugin', () => ({ name: 'conformance-missing-plugin' })],
    ['octipus_create_pipeline', () => ({ templateName: 'conformance-missing-template', description: 'refused', clientRequestId: 'conformance-mcp-pipeline' })],
    ['octipus_get_pipeline', () => ({ pipeline_id: NO_SUCH_ID })],
    ['octipus_stop_pipeline', () => ({ pipeline_id: NO_SUCH_ID })],
    // Media lanes are not configured: the tools are hidden, and the call says so.
    ['octipus_generate_image', () => ({ prompt: 'a test pattern' })],
    ['octipus_describe_image', () => ({ image: 'iVBORw0KGgo=' })],
    ['octipus_transcribe_audio', () => ({ audio: 'UklGRg==' })],
    ['octipus_speak', () => ({ text: 'hello' })],
    // Sessions and agents of the chat scenario; agent ids that do not exist.
    ['octipus_get_messages', () => ({ session_id: sessionId, limit: 5 })],
    ['octipus_get_agent_activity', () => ({ session_id: sessionId, limit: 5 })],
    ['octipus_get_agent_events', () => ({ agent_id: NO_SUCH_ID })],
    ['octipus_send_agent_message', () => ({ agent_id: NO_SUCH_ID, message: 'status?' })],
    ['octipus_stop_agent', () => ({ agent_id: NO_SUCH_ID })],
    // Last: calls that start model work (the fake provider answers).
    ['octipus_chat', () => ({ message: 'Hello from the MCP scenario', session_id: sessionId, clientRequestId: 'conformance-mcp-chat' })],
    ['octipus_spawn_agent', () => ({ message: 'Say hello', topic: 'general', clientRequestId: 'conformance-mcp-spawn' })],
  ];
}

/** Modules whose tools the scenario turns on while it runs (needing nothing outside the machine), off again after. */
const MODULES = ['artifacts', 'people', 'inbox', 'channels'];

async function enabledModules(client: APIClient): Promise<string[]> {
  const { status, data } = await client.request('GET', '/modules');
  if (status !== 200) throw new Error(`GET /modules: ${status}`);
  return (data as { enabled: string[] }).enabled;
}

export async function testMcpTools(runner: TestRunner, client: APIClient): Promise<void> {
  const before = await enabledModules(client);
  await runner.test('POST /modules/enable turns on the modules of the MCP tools', async () => {
    const { status } = await client.request('POST', '/modules/enable', { ids: MODULES });
    if (status !== 200) throw new Error(`POST /modules/enable: ${status}`);
  });
  try {
    await callEveryTool(runner);
  } finally {
    // Back to the modules of before, so later scenarios see the state they were recorded with. Dependents first:
    // turning one off is refused while a module that depends on it is on, so repeat until nothing changes.
    let extra = (await enabledModules(client)).filter((m) => !before.includes(m));
    for (let pass = 0; extra.length && pass < extra.length + 1; pass++) {
      for (const id of [...extra].sort()) await client.request('PUT', `/modules/${id}`, { on: false });
      extra = (await enabledModules(client)).filter((m) => !before.includes(m));
    }
    await runner.test('modules are back as before the MCP tools', async () => {
      if (extra.length) throw new Error(`still on: ${extra.join(', ')}`);
    });
  }
}

async function callEveryTool(runner: TestRunner): Promise<void> {
  const { fixtures, BASE_URL } = await import('../node-reference/scripts/e2e/fixtures.ts');
  if (!fixtures.authToken) throw new Error('mcp-tools needs the session token of the auth scenario');
  if (!fixtures.chatSessionId) throw new Error('mcp-tools needs the session of the chat scenario');
  const backendOrigin = new URL(BASE_URL).origin;
  const plan = steps(fixtures.chatSessionId);
  const contract = JSON.parse(readFileSync(CONTRACT, 'utf8')) as { tools: ToolInfo[] };
  const missing = contract.tools.map((t) => t.name).filter((n) => !plan.some(([tool]) => tool === n));
  if (missing.length) throw new Error(`mcp-tools does not call ${missing.join(', ')}`);

  // Loopback proxy → backend through the recording fetch. Only the first module read is recorded: the server
  // re-reads /api/modules every 60 s, and how many reads fall into the scenario is timing.
  let moduleReads = 0;
  const proxy = createServer((req, res) => {
    void (async () => {
      const chunks: Buffer[] = [];
      for await (const chunk of req) chunks.push(chunk as Buffer);
      const headers: Record<string, string> = {};
      for (const h of ['authorization', 'content-type', 'idempotency-key']) {
        const v = req.headers[h];
        if (typeof v === 'string') headers[h] = v;
      }
      const init: RequestInit = { method: req.method, headers, body: chunks.length ? Buffer.concat(chunks).toString() : undefined };
      const send = req.url === '/api/modules' && moduleReads++ > 0 ? unrecordedFetch : fetch;
      const r = await send(`${backendOrigin}${req.url}`, init);
      const body = Buffer.from(await r.arrayBuffer());
      res.writeHead(r.status, { 'content-type': r.headers.get('content-type') ?? 'application/octet-stream' });
      res.end(body);
    })().catch((err: Error) => {
      if (!res.headersSent) res.writeHead(502, { 'content-type': 'text/plain; charset=utf-8' });
      res.end(String(err.message));
    });
  });
  await new Promise<void>((r) => proxy.listen(0, '127.0.0.1', r));
  const { port } = proxy.address() as { port: number };

  const server = mcpServerCommand();
  process.stdout.write(`  MCP server under test: ${[server.command, ...server.args].join(' ')}\n`);
  const mcp = new Client({ name: 'octipus-conformance', version: '1' });
  try {
    await mcp.connect(new StdioClientTransport({
      ...server,
      // The e2e user's session token is a valid bearer for the backend.
      env: { PATH: process.env.PATH ?? '', OCTIPUS_URL: `http://127.0.0.1:${port}`, OCTIPUS_API_KEY: fixtures.authToken },
      stderr: 'pipe',
    }));
    // The tools a module gate hides appear once the first /api/modules read is answered.
    for (let i = 0; i < 100 && moduleReads === 0; i++) await new Promise((r) => setTimeout(r, 50));
    let count = -1;
    for (let i = 0; i < 40; i++) {
      const n = (await mcp.listTools()).tools.length;
      if (n === count) break;
      count = n;
      await new Promise((r) => setTimeout(r, 100));
    }
    await runner.test('mcp tools/list answers', async () => {
      if (count <= 0) throw new Error('no tools listed');
    });
    // An id a refused create did not yield reads as one that does not exist, so the call still reaches the backend.
    const ids = new Proxy({} as Record<string, string>, { get: (o, k: string) => o[k] ?? NO_SUCH_ID });
    for (const [tool, makeArgs, keep] of plan) {
      await runner.test(`mcp:${tool}`, async () => {
        const args = makeArgs(ids);
        try {
          const r = await mcp.callTool({ name: tool, arguments: args });
          const content = (r.content as Array<{ type: string; text?: string }> | undefined) ?? [];
          recordMcp({ tool, args, isError: Boolean(r.isError), content: content.map(parsed) });
          const id = createdId(content.map((c) => c.text ?? '').join('\n'), keep);
          if (keep && id && !r.isError) ids[keep] = id;
        } catch (err) {
          // A protocol error (the Node SDK refuses a result whose text is undefined) is an answer, not a failure.
          const e = err as { code?: number; message?: string };
          if (typeof e.code !== 'number') throw err;
          recordMcp({ tool, args, protocolError: `${e.code} ${e.message}` });
        }
      });
    }
  } finally {
    await mcp.close();
    await new Promise<void>((r) => { proxy.close(() => r()); proxy.closeAllConnections(); });
  }
}
