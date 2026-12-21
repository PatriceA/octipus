/**
 * Deterministic fake model provider for the conformance harness.
 *
 * One HTTP server speaks three wire dialects so the backend under test can be
 * pointed at it whatever provider a model row names:
 *   - OpenAI-compatible: POST {prefix}/chat/completions (JSON or SSE), POST {prefix}/embeddings, GET {prefix}/models
 *   - Anthropic:         POST {prefix}/messages (JSON or SSE events)
 *   - Ollama:            POST /api/chat and /api/generate (JSON or NDJSON), POST /api/embed, POST /api/embeddings, GET /api/tags, POST /api/show, GET /api/version
 *
 * Replies come from a scenario script (see `ProviderScript`). A chat request
 * no rule matches is answered 500 and recorded in `unmatched`, which the
 * runner turns into a scenario failure: unknown requests fail loudly.
 * Embeddings reuse the backend's own deterministic stand-in
 * (src/test-helpers/fake-embedding.ts), imported rather than copied.
 */
import { createHash } from 'node:crypto';
import { createServer, type IncomingMessage, type Server, type ServerResponse } from 'node:http';
import type { AddressInfo } from 'node:net';
import { fakeEmbedder } from '../node-reference/src/test-helpers/fake-embedding.ts';
import { maskClocks } from './normalize.ts';

export type Api = 'openai' | 'anthropic' | 'ollama' | 'ollama-generate';

export interface ScriptedToolCall { name: string; arguments: Record<string, unknown> }

export interface ScriptedReply {
  text?: string;
  toolCalls?: ScriptedToolCall[];
  /** Answer with this HTTP status and `error` as the provider error message instead of a completion. */
  status?: number;
  error?: string;
  /** Hold the reply this long. Gives concurrent requests (parallel children) a fixed completion order. */
  delayMs?: number;
}

export interface Rule {
  /** All present conditions must hold. Strings are regular expressions (flag `s`). */
  match?: {
    api?: Api;
    model?: string;
    /** Text of the last user message that is not a tool result. */
    lastUser?: string;
    system?: string;
    /** Any message text, system included. */
    anyText?: string;
    /** A tool with exactly this name is offered. */
    tool?: string;
    /** The last message is a tool result (true) or not (false). */
    afterTool?: boolean;
    /** The most recent assistant turn called a tool with exactly this name. */
    lastCall?: string;
  };
  reply: ScriptedReply;
  /** Rule is consumed after this many uses (request-order scripting). Unlimited when absent. */
  times?: number;
  /** Free text for humans reading the script. */
  note?: string;
}

export interface ProviderScript {
  rules: Rule[];
  /** Ids served by the model listing endpoints. */
  models?: string[];
  embedding?: { dimension?: number; aliases?: Record<string, string> };
}

export interface ChatView {
  api: Api;
  model: string;
  stream: boolean;
  system: string;
  lastUser: string;
  allText: string;
  tools: string[];
  afterTool: boolean;
  /** Tool names called by the most recent assistant message that called any. */
  lastCalls: string[];
}

export interface ProviderLogEntry { api: Api | 'embeddings' | 'models' | 'health' | 'invalid'; path: string; model: string; rule: number | null; lastUser?: string; afterTool?: boolean; tools?: number }

type Json = Record<string, unknown>;

function textOf(content: unknown): string {
  if (typeof content === 'string') return content;
  if (Array.isArray(content)) {
    return content.map((p) => {
      const part = p as Json;
      if (typeof part.text === 'string') return part.text;
      if (part.type === 'tool_result') return textOf(part.content);
      return '';
    }).join('\n');
  }
  return '';
}

const isToolResultMessage = (api: Api, m: Json): boolean =>
  api === 'anthropic'
    ? m.role === 'user' && Array.isArray(m.content) && (m.content as Json[]).some((b) => b.type === 'tool_result')
    : m.role === 'tool';

/** The provider-neutral view of a chat request that rules match against. */
export function chatView(api: Api, body: Json): ChatView {
  // /api/generate is a single prompt (the backend's OCR fallback): no history, no tools.
  if (api === 'ollama-generate') {
    const prompt = textOf(body.prompt);
    const system = textOf(body.system);
    return { api, model: String(body.model ?? ''), stream: body.stream !== false, system, lastUser: prompt, allText: [system, prompt].join('\n'), tools: [], afterTool: false, lastCalls: [] };
  }
  const messages = (Array.isArray(body.messages) ? body.messages : []) as Json[];
  const systemParts = [textOf(body.system), ...messages.filter((m) => m.role === 'system').map((m) => textOf(m.content))];
  const lastUserMsg = [...messages].reverse().find((m) => m.role === 'user' && !isToolResultMessage(api, m));
  const last = messages[messages.length - 1];
  const lastCaller = [...messages].reverse().find((m) => m.role === 'assistant' && (Array.isArray(m.tool_calls) || (Array.isArray(m.content) && (m.content as Json[]).some((b) => b.type === 'tool_use'))));
  const lastCalls = !lastCaller ? [] : Array.isArray(lastCaller.tool_calls)
    ? (lastCaller.tool_calls as Json[]).map((c) => String((c.function as Json | undefined)?.name ?? ''))
    : (lastCaller.content as Json[]).filter((b) => b.type === 'tool_use').map((b) => String(b.name));
  const tools = ((Array.isArray(body.tools) ? body.tools : []) as Json[])
    .map((t) => String((t.function as Json | undefined)?.name ?? t.name ?? ''));
  return {
    api,
    model: String(body.model ?? ''),
    // Ollama streams unless told not to; the other two only when asked.
    stream: api === 'ollama' ? body.stream !== false : body.stream === true,
    system: systemParts.filter(Boolean).join('\n'),
    lastUser: lastUserMsg ? textOf(lastUserMsg.content) : '',
    allText: [...systemParts, ...messages.map((m) => textOf(m.content))].join('\n'),
    tools,
    afterTool: last ? isToolResultMessage(api, last) : false,
    lastCalls,
  };
}

const re = (pattern: string) => new RegExp(pattern, 's');

export function ruleMatches(rule: Rule, view: ChatView): boolean {
  const m = rule.match ?? {};
  if (m.api && m.api !== view.api) return false;
  if (m.model && !re(m.model).test(view.model)) return false;
  if (m.lastUser && !re(m.lastUser).test(view.lastUser)) return false;
  if (m.system && !re(m.system).test(view.system)) return false;
  if (m.anyText && !re(m.anyText).test(view.allText)) return false;
  if (m.tool && !view.tools.includes(m.tool)) return false;
  if (m.afterTool !== undefined && m.afterTool !== view.afterTool) return false;
  if (m.lastCall && !view.lastCalls.includes(m.lastCall)) return false;
  return true;
}

/** Tool-call ids depend on content, not arrival order, so concurrent requests stay deterministic. */
function callId(view: ChatView, call: ScriptedToolCall, i: number): string {
  return `call_${createHash('sha1').update(`${view.lastUser}\0${call.name}\0${JSON.stringify(call.arguments)}\0${i}`).digest('hex').slice(0, 12)}`;
}

/** Split text into two chunks so clients must accumulate deltas. */
function chunks(text: string): string[] {
  const cut = text.indexOf(' ', Math.floor(text.length / 2));
  return cut > 0 ? [text.slice(0, cut), text.slice(cut)] : [text];
}

const USAGE = { input: 100, output: 25 };

// ── wire renderers ─────────────────────────────────────────────────────

function openaiBody(view: ChatView, reply: ScriptedReply): Json {
  const calls = (reply.toolCalls ?? []).map((c, i) => ({ id: callId(view, c, i), type: 'function', function: { name: c.name, arguments: JSON.stringify(c.arguments) } }));
  return {
    id: 'chatcmpl-fake', object: 'chat.completion', created: 1, model: view.model,
    choices: [{ index: 0, message: { role: 'assistant', content: reply.text ?? null, ...(calls.length ? { tool_calls: calls } : {}) }, finish_reason: calls.length ? 'tool_calls' : 'stop' }],
    usage: { prompt_tokens: USAGE.input, completion_tokens: USAGE.output, total_tokens: USAGE.input + USAGE.output },
  };
}

function openaiStream(view: ChatView, reply: ScriptedReply): string[] {
  const base = { id: 'chatcmpl-fake', object: 'chat.completion.chunk', created: 1, model: view.model };
  const ev = (delta: Json, finish: string | null, extra: Json = {}) => ({ ...base, choices: [{ index: 0, delta, finish_reason: finish }], ...extra });
  const out: Json[] = [ev({ role: 'assistant', content: '' }, null)];
  for (const c of chunks(reply.text ?? '')) if (c) out.push(ev({ content: c }, null));
  (reply.toolCalls ?? []).forEach((c, i) => {
    const args = JSON.stringify(c.arguments);
    const half = Math.floor(args.length / 2);
    out.push(ev({ tool_calls: [{ index: i, id: callId(view, c, i), type: 'function', function: { name: c.name, arguments: args.slice(0, half) } }] }, null));
    out.push(ev({ tool_calls: [{ index: i, function: { arguments: args.slice(half) } }] }, null));
  });
  out.push(ev({}, reply.toolCalls?.length ? 'tool_calls' : 'stop',
    { usage: { prompt_tokens: USAGE.input, completion_tokens: USAGE.output, total_tokens: USAGE.input + USAGE.output } }));
  return [...out.map((e) => `data: ${JSON.stringify(e)}\n\n`), 'data: [DONE]\n\n'];
}

function anthropicContent(view: ChatView, reply: ScriptedReply): Json[] {
  return [
    ...(reply.text ? [{ type: 'text', text: reply.text }] : []),
    ...(reply.toolCalls ?? []).map((c, i) => ({ type: 'tool_use', id: callId(view, c, i).replace('call_', 'toolu_'), name: c.name, input: c.arguments })),
  ];
}

function anthropicBody(view: ChatView, reply: ScriptedReply): Json {
  return {
    id: 'msg_fake', type: 'message', role: 'assistant', model: view.model, content: anthropicContent(view, reply),
    stop_reason: reply.toolCalls?.length ? 'tool_use' : 'end_turn', stop_sequence: null,
    usage: { input_tokens: USAGE.input, output_tokens: USAGE.output },
  };
}

function anthropicStream(view: ChatView, reply: ScriptedReply): string[] {
  const out: Array<[string, Json]> = [['message_start', { type: 'message_start', message: { ...anthropicBody(view, reply), content: [], stop_reason: null, usage: { input_tokens: USAGE.input, output_tokens: 0 } } }]];
  anthropicContent(view, reply).forEach((block, index) => {
    if (block.type === 'text') {
      out.push(['content_block_start', { type: 'content_block_start', index, content_block: { type: 'text', text: '' } }]);
      for (const c of chunks(String(block.text))) out.push(['content_block_delta', { type: 'content_block_delta', index, delta: { type: 'text_delta', text: c } }]);
    } else {
      const args = JSON.stringify(block.input);
      const half = Math.floor(args.length / 2);
      out.push(['content_block_start', { type: 'content_block_start', index, content_block: { ...block, input: {} } }]);
      for (const part of [args.slice(0, half), args.slice(half)]) out.push(['content_block_delta', { type: 'content_block_delta', index, delta: { type: 'input_json_delta', partial_json: part } }]);
    }
    out.push(['content_block_stop', { type: 'content_block_stop', index }]);
  });
  out.push(['message_delta', { type: 'message_delta', delta: { stop_reason: reply.toolCalls?.length ? 'tool_use' : 'end_turn', stop_sequence: null }, usage: { output_tokens: USAGE.output } }]);
  out.push(['message_stop', { type: 'message_stop' }]);
  return out.map(([event, data]) => `event: ${event}\ndata: ${JSON.stringify(data)}\n\n`);
}

const OLLAMA_TS = '2026-01-01T00:00:00Z';

function ollamaFinal(view: ChatView, reply: ScriptedReply, content: string): Json {
  const calls = (reply.toolCalls ?? []).map((c) => ({ function: { name: c.name, arguments: c.arguments } }));
  return {
    model: view.model, created_at: OLLAMA_TS, message: { role: 'assistant', content, ...(calls.length ? { tool_calls: calls } : {}) },
    done: true, done_reason: 'stop', total_duration: 1, load_duration: 1, prompt_eval_count: USAGE.input, prompt_eval_duration: 1, eval_count: USAGE.output, eval_duration: 1,
  };
}

function ollamaStream(view: ChatView, reply: ScriptedReply): string[] {
  const lines = chunks(reply.text ?? '').filter(Boolean)
    .map((c) => ({ model: view.model, created_at: OLLAMA_TS, message: { role: 'assistant', content: c }, done: false }));
  return [...lines, ollamaFinal(view, reply, '')].map((l) => `${JSON.stringify(l)}\n`);
}

function ollamaGenerateFinal(view: ChatView, response: string): Json {
  return {
    model: view.model, created_at: OLLAMA_TS, response, done: true, done_reason: 'stop',
    total_duration: 1, load_duration: 1, prompt_eval_count: USAGE.input, prompt_eval_duration: 1, eval_count: USAGE.output, eval_duration: 1,
  };
}

function ollamaGenerateStream(view: ChatView, reply: ScriptedReply): string[] {
  const lines = chunks(reply.text ?? '').filter(Boolean).map((c) => ({ model: view.model, created_at: OLLAMA_TS, response: c, done: false }));
  return [...lines, ollamaGenerateFinal(view, '')].map((l) => `${JSON.stringify(l)}\n`);
}

// ── server ─────────────────────────────────────────────────────────────

export interface FakeProvider {
  url: string;
  /** Replace the script (between scenarios). Resets rule use counts and logs. */
  load(script: ProviderScript): void;
  log: ProviderLogEntry[];
  unmatched: Array<{ path: string; view: ChatView | { lastUser: string } }>;
  close(): Promise<void>;
}

async function readJson(req: IncomingMessage): Promise<Json> {
  let raw = '';
  for await (const chunk of req) raw += chunk;
  if (!raw) return {};
  try {
    return JSON.parse(raw) as Json;
  } catch {
    throw new Error(`request body is not JSON: ${raw.slice(0, 200)}`);
  }
}

function send(res: ServerResponse, status: number, body: unknown): void {
  res.writeHead(status, { 'content-type': 'application/json' });
  res.end(JSON.stringify(body));
}

function stream(res: ServerResponse, contentType: string, parts: string[]): void {
  res.writeHead(200, { 'content-type': contentType, 'cache-control': 'no-cache' });
  for (const p of parts) res.write(p);
  res.end();
}

export async function startFakeProvider(initial: ProviderScript = { rules: [] }, port = 0): Promise<FakeProvider> {
  let script = initial;
  let uses: number[] = [];
  const state = { log: [] as ProviderLogEntry[], unmatched: [] as FakeProvider['unmatched'] };
  const reset = (s: ProviderScript) => { script = s; uses = s.rules.map(() => 0); state.log = []; state.unmatched = []; };
  reset(initial);

  const recordInvalid = (path: string, reason: string) => {
    state.unmatched.push({ path, view: { lastUser: reason } });
    state.log.push({ api: 'invalid', path, model: '', rule: null, lastUser: reason });
    process.stderr.write(`[fake-provider] UNMATCHED ${reason}\n`);
  };

  const embedText = (texts: string[]) => {
    const embed = fakeEmbedder({ dimension: script.embedding?.dimension, aliases: script.embedding?.aliases });
    return texts.map((t) => embed(t));
  };

  const chat = async (api: Api, path: string, body: Json, res: ServerResponse) => {
    const view = chatView(api, body);
    const index = script.rules.findIndex((r, i) => (r.times === undefined || uses[i] < r.times) && ruleMatches(r, view));
    // The clock line is masked before the cut: its length follows the date and would move the cut.
    state.log.push({ api, path, model: view.model, rule: index < 0 ? null : index, lastUser: maskClocks(view.lastUser).slice(0, 160), afterTool: view.afterTool, tools: view.tools.length });
    if (index < 0) {
      state.unmatched.push({ path, view });
      process.stderr.write(`[fake-provider] UNMATCHED ${api} ${path} model=${view.model} lastUser=${JSON.stringify(view.lastUser.slice(0, 120))}\n`);
      return send(res, 500, { error: { type: 'conformance_unmatched', message: `conformance fake provider: no scripted reply for ${api} request (lastUser: ${view.lastUser.slice(0, 80)})` } });
    }
    uses[index]++;
    const reply = script.rules[index].reply;
    if (reply.delayMs) await new Promise((r) => setTimeout(r, reply.delayMs));
    if (reply.status) return send(res, reply.status, { error: { type: 'scripted_error', message: reply.error ?? 'scripted error' } });
    if (api === 'openai') return view.stream ? stream(res, 'text/event-stream', openaiStream(view, reply)) : send(res, 200, openaiBody(view, reply));
    if (api === 'anthropic') return view.stream ? stream(res, 'text/event-stream', anthropicStream(view, reply)) : send(res, 200, anthropicBody(view, reply));
    if (api === 'ollama-generate') {
      // The generate endpoint has no tool calling; a script that asks for one is a script error, not a reply.
      if (reply.toolCalls?.length) return send(res, 400, { error: 'fake provider: /api/generate cannot return tool calls' });
      return view.stream ? stream(res, 'application/x-ndjson', ollamaGenerateStream(view, reply)) : send(res, 200, ollamaGenerateFinal(view, reply.text ?? ''));
    }
    return view.stream ? stream(res, 'application/x-ndjson', ollamaStream(view, reply)) : send(res, 200, ollamaFinal(view, reply, reply.text ?? ''));
  };

  const server: Server = createServer((req, res) => {
    void (async () => {
      const path = (req.url ?? '/').split('?')[0];
      const models = script.models ?? ['fake-model'];
      try {
        if (req.method === 'GET' && path.endsWith('/health/liveliness')) {
          state.log.push({ api: 'health', path, model: '', rule: null });
          return send(res, 200, { status: 'ok' });
        }
        if (req.method === 'GET' && path.endsWith('/model/info')) {
          state.log.push({ api: 'models', path, model: '', rule: null });
          return send(res, 200, { data: models.map((id) => ({ model_name: id, litellm_params: { model: `openai/${id}` } })) });
        }
        if (req.method === 'GET' && path.endsWith('/models')) {
          state.log.push({ api: 'models', path, model: '', rule: null });
          return send(res, 200, { object: 'list', data: models.map((id) => ({ id, object: 'model', created: 1, owned_by: 'conformance' })) });
        }
        if (req.method === 'GET' && path === '/api/tags') return send(res, 200, { models: models.map((name) => ({ name, model: name, modified_at: OLLAMA_TS, size: 1, digest: 'fake', details: { parameter_size: '8B', family: 'fake' } })) });
        if (req.method === 'GET' && path === '/api/version') return send(res, 200, { version: '0.0.0-conformance' });
        if (req.method === 'GET' && (path === '/' || path === '')) return send(res, 200, { status: 'fake provider ok' });
        // The detailed health check probes each custom endpoint with HEAD; any answer means reachable.
        if (req.method === 'HEAD') return send(res, 200, {});
        // SEARXNG_URL points here (run.ts): one fixed result, so web search never reaches the live web.
        if (req.method === 'GET' && path === '/searxng/search') {
          return send(res, 200, { results: [{ title: 'Conformance result', url: 'https://example.invalid/', content: 'Fixed search snippet.', engine: 'conformance' }] });
        }
        if (req.method !== 'POST') {
          recordInvalid(path, `unknown route ${req.method} ${path}`);
          return send(res, 404, { error: `fake provider: unknown route ${req.method} ${path}` });
        }

        const body = await readJson(req);
        if (path.endsWith('/chat/completions')) return await chat('openai', path, body, res);
        if (path.endsWith('/messages')) return await chat('anthropic', path, body, res);
        if (path === '/api/chat') return await chat('ollama', path, body, res);
        if (path === '/api/generate') return await chat('ollama-generate', path, body, res);
        if (path === '/api/show') return send(res, 200, { details: { parameter_size: '8B', family: 'fake' }, model_info: { 'general.context_length': 32768 }, capabilities: ['completion', 'tools'] });
        if (path.endsWith('/embeddings') && path !== '/api/embeddings') {
          const input = Array.isArray(body.input) ? body.input.map(String) : [String(body.input ?? '')];
          state.log.push({ api: 'embeddings', path, model: String(body.model ?? ''), rule: null });
          return send(res, 200, { object: 'list', model: body.model, data: embedText(input).map((embedding, index) => ({ object: 'embedding', index, embedding })), usage: { prompt_tokens: input.length, total_tokens: input.length } });
        }
        if (path === '/api/embed') {
          const input = Array.isArray(body.input) ? body.input.map(String) : [String(body.input ?? '')];
          state.log.push({ api: 'embeddings', path, model: String(body.model ?? ''), rule: null });
          return send(res, 200, { model: body.model, embeddings: embedText(input) });
        }
        if (path === '/api/embeddings') {
          state.log.push({ api: 'embeddings', path, model: String(body.model ?? ''), rule: null });
          return send(res, 200, { embedding: embedText([String(body.prompt ?? '')])[0] });
        }
        recordInvalid(path, `unknown route POST ${path}`);
        return send(res, 404, { error: `fake provider: unknown route POST ${path}` });
      } catch (err) {
        recordInvalid(path, (err as Error).message);
        if (!res.headersSent) send(res, 400, { error: (err as Error).message });
        else res.end();
      }
    })();
  });
  await new Promise<void>((resolve) => server.listen(port, '127.0.0.1', resolve));
  const { port: bound } = server.address() as AddressInfo;
  return {
    url: `http://127.0.0.1:${bound}`,
    load: reset,
    get log() { return state.log; },
    get unmatched() { return state.unmatched; },
    close: () => new Promise<void>((resolve) => { server.closeAllConnections(); server.close(() => resolve()); }),
  };
}
