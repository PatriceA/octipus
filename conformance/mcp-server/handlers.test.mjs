// Every tool of the full toolset against a stub backend, in four passes:
// `rich` (answers that reach each formatting branch), `empty` (`{}` and empty
// results), `error` (500 with a JSON body; backend tools answer `{ error }`)
// and `not-json` (2xx text that is not JSON). For each call the test keeps
// the backend requests (method, path, body, Idempotency-Key) and the tool
// result, and compares them with `handlers.golden.json`, recorded from the
// Node server: `UPDATE_GOLDEN=1 node --test mcp-server/handlers.test.mjs`.
// The Rust server (MCP_SERVER_BIN) must give the same file byte for byte.
import assert from 'node:assert/strict';
import { readFileSync, writeFileSync } from 'node:fs';
import test from 'node:test';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import { listen, serverCommand } from './entry.mjs';

const GOLDEN = new URL('./handlers.golden.json', import.meta.url);
const contract = JSON.parse(readFileSync(new URL('../../contract/mcp-tools.json', import.meta.url), 'utf8'));
const gating = contract.tools.map(tool => tool.gating).filter(Boolean);
const modules = [...new Set(gating.flatMap(g => g.modules))];
const capabilities = [...new Set(gating.flatMap(g => g.capabilities))].map(id => ({ id, on: true }));

const UUID = /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g;
const MARKER = '[[octi-ui:11111111-1111-4111-8111-111111111111|Loan calculator]]';

/** Arguments per tool: every optional argument that changes the request is set. */
const ARGS = {
  get_skill: { skill_id: 'arch' },
  list_skills: {},
  octipus_add_profile_fact: { id: 'p1', key: 'city', value: 'Frankfurt', source: 'chat' },
  octipus_capture_note: { text: 'milk', date: '2026-11-25' },
  octipus_chat: { message: 'hi', project_path: 'C:\\work\\loans', clientRequestId: 'chat-key' },
  octipus_complete_task: { id: 't1' },
  octipus_create_artifact: { slug: 'kpi', title: 'KPI', type: 'dashboard', visibility: 'private', css: 'a{}' },
  octipus_create_pipeline: { templateName: 'dev', description: 'Build it', clientRequestId: 'pipe-key' },
  octipus_create_profile: { name: 'Ann', relationship: 'friend' },
  octipus_create_recurring_task: { name: 'Daily', trigger: 'schedule', trigger_config: '{"cronExpression":"0 9 * * *"}', action: 'notify', action_config: '{"notifyOwner":true}', description: 'd' },
  octipus_create_skill: { name: 'cloud', description: 'Cloud', principles: ['p'] },
  octipus_create_task: { title: 'Pay', priority: 2, dueAt: '2026-12-01T09:00:00Z', clientRequestId: 'task-key' },
  octipus_delete_artifact: { id: 'a1' },
  octipus_delete_document: { document_id: 'd1' },
  octipus_delete_recurring_task: { hook_id: 'h1' },
  octipus_delete_skill: { skill_id: 'cloud' },
  octipus_describe_image: { image: 'data:image/png;base64,iVBO Rw0K', question: 'what?' },
  octipus_execute_tool: { tool_id: 'filesystem', tool_name: 'read_file', args: { path: '/etc/hostname' } },
  octipus_fetch_page: { url: 'https://example.com/a b' },
  octipus_forget_memory: { id: 'm1' },
  octipus_gateway_adapters: {},
  octipus_gateway_connections: {},
  octipus_gateway_status: {},
  octipus_generate_image: { prompt: 'a cat', aspect_ratio: 'square', n: 1 },
  octipus_get_agent_activity: { session_id: 's 1', agent_id: 'a&1', after_event_id: 3, include_events: true, limit: 5 },
  octipus_get_agent_events: { agent_id: 'a/1', after_seq: 2 },
  octipus_get_artifact: { id: 'a1' },
  octipus_get_artifact_spec: { slugOrId: 'kpi board' },
  octipus_get_document: { document_id: 'd1' },
  octipus_get_email_summary: { provider: 'gmail', id: 'e1' },
  octipus_get_messages: { session_id: 's1', limit: 10 },
  octipus_get_pipeline: { pipeline_id: 'pl1' },
  octipus_get_profile: { name: 'Ann' },
  octipus_get_setting: { key: 'ui/theme' },
  octipus_get_skill: { skill_id: 'arch' },
  octipus_health: {},
  octipus_health_channels: {},
  octipus_health_models: {},
  octipus_index_file: { path: '/docs/a.md' },
  octipus_list_agents: {},
  octipus_list_artifact_share_links: { id: 'a1' },
  octipus_list_artifact_versions: { id: 'a1' },
  octipus_list_artifacts: {},
  octipus_list_audit_log: {},
  octipus_list_channels: {},
  octipus_list_documents: {},
  octipus_list_memories: { factType: 'pref erence', limit: 5, includeHistory: true },
  octipus_list_models: {},
  octipus_list_notes: { tag: 'x', limit: 3 },
  octipus_list_pipeline_templates: {},
  octipus_list_pipelines: {},
  octipus_list_plugins: {},
  octipus_list_profiles: {},
  octipus_list_recurring_tasks: {},
  octipus_list_sessions: {},
  octipus_list_settings: {},
  octipus_list_skills: {},
  octipus_list_tasks: { status: 'open', view: 'today' },
  octipus_list_tools: {},
  octipus_mint_artifact_share_link: { id: 'a1', ttlSeconds: 60, scope: { read: true } },
  octipus_model_health: {},
  octipus_process_emails: { provider: 'outlook', batchSize: 2, pageToken: 'n2' },
  octipus_read_knowledge: { id: 'k1' },
  octipus_read_note: { slug: 'daily' },
  octipus_refresh_artifact: { id: 'a1' },
  octipus_reload_plugin: { name: '@scope/reader' },
  octipus_reset_setting: { key: 'ui/theme' },
  octipus_search: { query: 'rust' },
  octipus_search_knowledge: { query: 'loans', mode: 'keyword' },
  octipus_search_notes: { query: 'milk', limit: 2 },
  octipus_search_profiles: { query: 'Frankfurt' },
  octipus_send_agent_message: { agent_id: 'a1', message: 'status?' },
  octipus_send_channel_message: { channel: 'slack', target: 'C1', message: 'hello', reply_to: 'th1' },
  octipus_server_time: {},
  octipus_spawn_agent: { message: 'research', topic: 'research', clientRequestId: 'spawn-key' },
  octipus_speak: { text: 'hello', style: 'calm', speed: 1.5 },
  octipus_stop_agent: { agent_id: 'a1' },
  octipus_stop_pipeline: { pipeline_id: 'pl1' },
  octipus_toggle_hook: { hook_id: 'h1', enabled: false },
  octipus_transcribe_audio: { audio: 'data:audio/wav;base64,UklG', format: 'wav' },
  octipus_update_artifact: { id: 'a1', title: 'KPI 2', changeSummary: 'rename' },
  octipus_update_recurring_task: { hook_id: 'h1', name: 'Nightly', trigger_config: '{"cronExpression":"0 1 * * *"}', is_enabled: false },
  octipus_update_setting: { key: 'ui/theme', value: '{"dark":true}' },
  octipus_update_skill: { skill_id: 'arch', content: 'Updated' },
  octipus_update_task: { id: 't1', status: 'done', category: '' },
  octipus_upload_document: { path: '/docs/b.pdf' },
  octipus_write_note: { title: 'Daily', body: 'See [[Home]] #todo', noteKind: 'note', tags: ['a'] },
  update_skill: { skill_id: 'missing', name: 'x' },
};

/** Extra calls that reach branches the main arguments do not. */
const EXTRA = [
  ['octipus_create_recurring_task', { name: 'Bad', trigger: 'schedule', trigger_config: '{cron', action: 'notify', action_config: '{}' }],
  ['octipus_update_recurring_task', { hook_id: 'h1', action_config: 'nope' }],
  ['octipus_update_setting', { key: 'plain', value: 'not json' }],
  ['octipus_create_profile', { name: 'Bo', category: '' }],
  ['octipus_get_profile', { id: 'p1', name: '' }],
  ['octipus_chat', { message: 'again', session_id: 's1', clientRequestId: 'chat-key-2' }],
  ['octipus_execute_tool', { tool_id: 'shell', tool_name: 'execute' }],
  ['octipus_toggle_hook', { hook_id: 'h2', enabled: true }],
];

function richResult(name) {
  switch (name) {
    case 'search_knowledge': return { results: [
      { id: 'k1', similarity: 0.91, purpose: 'spec', filePath: '/docs/a.md', abstract: 'Loan rules' },
      { id: 'k2', similarity: 0.5, sourceType: null, content: `${'x'.repeat(199)}😀 tail` },
      { id: 'k3', similarity: 0.4, purpose: null, sourceType: 'code' },
    ] };
    case 'read_knowledge': return { purpose: null, sourceType: 'code', filePath: '/src/a.ts', content: 'body' };
    case 'index_file': return { indexed: true, chunks: 3, path: '/docs/a.md' };
    case 'send_message': return { success: true, messageId: 'msg-1' };
    case 'list_channels': return { channels: [{ type: 'slack', name: 'Team', connected: true }, { type: 'telegram', name: 'Bot', connected: false }] };
    case 'list_profiles': return { profiles: [{ id: 'p1', name: 'Ann', category: 'person', relationship: 'friend', factCount: 2 }, { id: 'p2', name: 'Fido', category: 'pet', factCount: null }] };
    case 'search_profiles': return { profiles: [{ id: 'p1', name: 'Ann', category: 'person', relationship: 'friend', facts: [{ key: 'city', value: 'Frankfurt' }, { key: 'job', value: 'dev' }] }, { id: 'p3', name: 'Acme', category: 'organization' }] };
    case 'read_file': return 'hostname\n';
    default: return { ok: true, tool: name, n: 1.0 };
  }
}

/** The rich answer for a backend request (shared by every pass that answers 2xx). */
function richAnswer(method, path) {
  const tool = path.match(/^\/api\/tools\/[^/]+\/tools\/([^/]+)\/execute$/);
  if (tool) return { result: richResult(tool[1]) };
  if (path === '/api/voice/speak') return Buffer.from('ID3audio');
  if (path === '/api/media/images') return { images: [{ mimeType: 'image/png', base64: 'iVBORw0K' }], model: 'img-1', revisedPrompt: 'a cat, photo' };
  if (path === '/api/media/describe') return { description: 'A cat.', model: 'vision-1' };
  if (path === '/api/voice/transcribe') return { text: 'hello', model: 'whisper', language: 'en', duration: 2.5 };
  if (path === '/api/chat') return { response: 'Hi there', sessionId: 's1', agentId: 'ag1', metadata: { model: 'fake', tokens: 12, latencyMs: 0, cached: true } };
  if (path === '/api/sessions' && method === 'POST') return { id: 's-new' };
  if (path === '/api/agents' && method === 'POST') return { id: 'ag2', sessionId: 's-new', model: 'fake', topic: 'research', status: 'running', extra: 1 };
  if (path.startsWith('/api/agents/activity')) return { sessionId: 's 1', agents: [{ id: 'a1', events: [] }] };
  if (path.includes('/events')) return { events: [{ seq: 3, type: 'tool', data: { name: 'x' }, timestamp: '2026-11-25T00:00:00Z' }] };
  if (path.endsWith('/message')) return { response: 'All good' };
  if (path.endsWith('/reload')) return { message: 'Reloaded reader', name: 'reader', version: '1.2.0', tools: 4 };
  if (path === '/api/hooks' && method === 'POST') return { id: 'h9', nextRunAt: '2026-11-26T09:00:00.000Z' };
  if (path.startsWith('/api/hooks/') && method === 'PATCH') return { id: 'h1', name: 'Nightly', isEnabled: false };
  if (path.startsWith('/api/memory') && method === 'GET') return { memories: [{ id: 'm1', factType: 'preference', content: 'likes tea' }, { id: 'm2', factType: 'fact', content: 'lives in FFM' }], total: 2 };
  if (path === '/api/tools') return { tools: [
    { id: 'filesystem', name: 'Filesystem', version: '1.0.0', description: 'Files', tools: [{ name: 'read_file', description: 'Read a file' }] },
    { id: 'browser', name: 'Browser', version: '2.0.0', description: 'Web', status: 'unavailable', statusReason: 'no chrome', tools: [] },
  ] };
  if (path === '/api/plugins') return { plugins: [
    { name: 'reader', version: '1.2.0', description: 'Reads pages', author: 'Octipus', directory: '/p', tools: [{ name: 'read', description: 'Read' }, { name: 'list', description: 'List' }] },
    { name: 'bare', version: '0.1.0', description: 'No author', directory: '/q', tools: [] },
  ] };
  if (path === '/api/hooks') return { hooks: [
    { id: 'h1', name: 'Daily', trigger: 'schedule', action: 'notify', triggerConfig: { cronExpression: '0 9 * * *' }, isEnabled: true, executionCount: 4, nextRunAt: '2026-11-26T09:00:00.000Z' },
    { id: 'h2', name: 'On fail', trigger: 'agent_failed', action: 'webhook', triggerConfig: {}, isEnabled: false, executionCount: 0, nextRunAt: null },
  ] };
  if (path === '/api/skills') return { skills: [{ id: 'arch', name: 'Architecture', category: 'engineering', description: 'Design', isSystem: true }] };
  if (path.startsWith('/api/sessions/')) return { messages: [
    { id: 'u1', role: 'user', content: MARKER, timestamp: 't' },
    { id: 'a1', role: 'assistant', content: `Here:\n${MARKER}\nDone.`, timestamp: 't' },
  ] };
  if (path.startsWith('/api/sessions')) return { sessions: [{ id: 's1', channel: 'mcp', status: 'active' }] };
  if (path === '/api/agents') return { agents: [{ id: 'a1', status: 'running' }] };
  if (path === '/api/models') return { models: [{ name: 'fake', provider: 'custom', isDefault: true }] };
  return { path, method, data: { list: [1, 2], nested: { ok: true }, when: '2026-11-25T00:00:00Z' } };
}

const PASSES = {
  rich: (method, path) => [200, richAnswer(method, path)],
  empty: (method, path) => [200, path.startsWith('/api/tools/') ? { result: {} } : path === '/api/voice/speak' ? Buffer.alloc(0) : {}],
  error: (method, path) => (path.startsWith('/api/tools/') ? [200, { error: `tool broke at ${path}` }] : [500, { error: 'boom', path }]),
  'not-json': () => [200, 'not json'],
};

async function runPass(t, pass) {
  const answer = PASSES[pass];
  let requests = [];
  const url = await listen(t, async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    if (req.url === '/api/modules') {
      res.setHeader('Content-Type', 'application/json');
      res.end(JSON.stringify({ enabled: modules, capabilities }));
      return;
    }
    const raw = Buffer.concat(chunks).toString();
    let body = raw || null;
    try { body = raw ? JSON.parse(raw) : null; } catch { /* kept as text */ }
    if (body && typeof body.channelId === 'string') body.channelId = body.channelId.replace(/^mcp-[0-9a-z]+$/, 'mcp-<time36>');
    const key = req.headers['idempotency-key'];
    requests.push({ method: req.method, path: req.url, body, key: key ? key.replace(UUID, '<uuid>') : null });
    const [status, data] = answer(req.method, req.url.split('?')[0]);
    if (Buffer.isBuffer(data)) {
      res.writeHead(status, { 'Content-Type': 'audio/mpeg; charset=binary' });
      res.end(data);
    } else if (typeof data === 'string') {
      res.writeHead(status, { 'Content-Type': 'text/plain' });
      res.end(data);
    } else {
      res.writeHead(status, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify(data));
    }
  });
  const client = new Client({ name: `handlers-${pass}`, version: '1' });
  t.after(() => client.close());
  await client.connect(new StdioClientTransport({ ...serverCommand([]), env: { OCTIPUS_URL: url, OCTIPUS_API_KEY: 'k' }, stderr: 'pipe' }));
  // Wait until the module read opened every gate.
  for (let i = 0; i < 100 && (await client.listTools()).tools.length < contract.counts.tools; i++) await new Promise(r => setTimeout(r, 50));
  const out = [];
  const calls = [...Object.entries(ARGS), ...EXTRA];
  for (const [name, args] of calls) {
    requests = [];
    let r;
    try {
      r = await client.callTool({ name, arguments: args });
    } catch (err) {
      // The Node SDK rejects a handler result that is not a valid CallToolResult (text: undefined).
      out.push({ name, args, requests, protocolError: { code: err.code, message: String(err.message).split('\n')[0] } });
      continue;
    }
    const content = (r.content ?? []).map(c => ({ ...c, ...(c.text ? { text: c.text.replace(UUID, '<uuid>') } : {}) }));
    out.push({ name, args, requests, isError: r.isError ?? false, content });
  }
  return out;
}

test('every tool sends the same requests and returns the same results as the Node server', { timeout: 120000 }, async t => {
  const missing = contract.tools.map(tool => tool.name).filter(name => !(name in ARGS));
  assert.deepEqual(missing, [], 'tools without arguments in ARGS');
  const result = {};
  for (const pass of Object.keys(PASSES)) result[pass] = await runPass(t, pass);
  const text = `${JSON.stringify(result, null, 1)}\n`;
  if (process.env.UPDATE_GOLDEN) {
    if (process.env.MCP_SERVER_BIN) throw new Error('the golden file is recorded from the Node server');
    writeFileSync(GOLDEN, text);
    return;
  }
  const golden = JSON.parse(readFileSync(GOLDEN, 'utf8'));
  for (const pass of Object.keys(PASSES)) {
    for (const [i, call] of result[pass].entries()) assert.deepEqual(call, golden[pass][i], `${pass}: ${call.name} ${JSON.stringify(call.args)}`);
  }
  assert.equal(text, readFileSync(GOLDEN, 'utf8'));
});
