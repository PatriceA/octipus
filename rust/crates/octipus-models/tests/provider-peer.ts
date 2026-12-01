/**
 * Node side of tests/node_parity.rs: runs every case of
 * tests/fixtures/provider-parity.json through the Node provider classes with
 * `fetch` stubbed, and prints one JSON array of results:
 *
 *   - `body`: the request each provider sends, whole and streamed
 *     (`{ url, headers, body }` of the first request; the API key in the URL
 *     and headers is shown as `<redacted>`, headers are the case's `headers`
 *     names plus `anthropic-beta` and `x-grok-conv-id`);
 *   - `response`: the CompletionResult `complete()` returns, or
 *     `collectStream(stream())` for a streamed case, for a scripted reply
 *     (answered with the case's `status`, 200 by default);
 *   - `collect`: `collectStream` over the case's chunks.
 *
 * Deleted with src/ in phase 6.
 */
import { readFileSync } from 'node:fs';
import { getConfig } from '@/config';
import type { CompletionOptions, StreamChunk } from '@/models/litellm-client';
import {
  AnthropicProvider, CustomAnthropicCompatProvider, DeepSeekProvider, GeminiProvider, GrokProvider,
  MetaProvider, MistralProvider, MoonshotProvider, OllamaProvider, OpenAIProvider, OpenRouterProvider, ZaiProvider,
} from '@/models/providers';
import { CustomGeminiCompatProvider } from '@/models/providers/custom/gemini-compat-provider';
import { CustomOpenAICompatProvider } from '@/models/providers/custom/openai-compat-provider';
import { getLiteLLMClient } from '@/models/litellm-client';
import type { ModelProvider } from '@/models/providers/interface';
import { collectStream } from '@/models/stream-collect';

interface Case {
  name: string;
  kind: 'body' | 'response' | 'collect';
  provider: string;
  stream?: boolean;
  env?: Record<string, string>;
  ollama?: { contextLength?: number; keepAlive?: string };
  /** A custom provider's `metadata.customProvider` (default: bearer auth). */
  custom?: Record<string, unknown>;
  /** Header names compared besides `anthropic-beta` and `x-grok-conv-id`. */
  headers?: string[];
  options: Record<string, unknown>;
  reply?: string;
  status?: number;
  chunks?: StreamChunk[];
}

const fixture = JSON.parse(readFileSync(process.argv[2], 'utf8')) as {
  messageSets: Record<string, unknown[]>;
  toolSets: Record<string, unknown[]>;
  cases: Case[];
};

/** The case's options as Node's CompletionOptions (named sets resolved, timestamps added). */
function options(c: Case): CompletionOptions {
  const o = structuredClone(c.options) as Record<string, unknown>;
  if (typeof o.messages === 'string') o.messages = structuredClone(fixture.messageSets[o.messages]);
  if (typeof o.tools === 'string') o.tools = structuredClone(fixture.toolSets[o.tools]);
  o.messages = (o.messages as Array<Record<string, unknown>>).map((m) => ({ ...m, timestamp: new Date(0) }));
  o.apiKey = 'test-key';
  if (c.provider.startsWith('custom-')) {
    o.customProviderOverride = { baseUrl: 'https://gw.test', apiKey: 'test-key', modelId: '', custom: c.custom ?? { auth: { type: 'bearer' } } };
  }
  return o as unknown as CompletionOptions;
}

function provider(name: string): ModelProvider {
  switch (name) {
    case 'openai': return new OpenAIProvider();
    case 'anthropic': return new AnthropicProvider();
    case 'custom-anthropic': return new CustomAnthropicCompatProvider();
    case 'custom-openai': return new CustomOpenAICompatProvider();
    case 'custom-gemini': return new CustomGeminiCompatProvider();
    // LiteLLMProvider's request methods without the usage accounting around them (it needs a database).
    case 'litellm': {
      const client = getLiteLLMClient() as unknown as {
        completeProxyRequest(o: CompletionOptions): ReturnType<ModelProvider['complete']>;
        streamProxyRequest(o: CompletionOptions): ReturnType<ModelProvider['stream']>;
      };
      return { name: 'litellm', complete: (o) => client.completeProxyRequest(o), stream: (o) => client.streamProxyRequest(o) } as ModelProvider;
    }
    case 'deepseek': return new DeepSeekProvider();
    case 'mistral': return new MistralProvider();
    case 'grok': return new GrokProvider();
    case 'openrouter': return new OpenRouterProvider();
    case 'moonshot': return new MoonshotProvider();
    case 'zai': return new ZaiProvider();
    case 'meta': return new MetaProvider();
    case 'gemini': return new GeminiProvider();
    case 'ollama': return new OllamaProvider('http://ollama.test');
    default: throw new Error(`unknown provider ${name}`);
  }
}

/** A minimal successful answer for a captured request. */
function genericReply(url: string, stream: boolean, provider: string): { body: string; type: string } {
  if (provider === 'custom-gemini') {
    const answer = { candidates: [{ content: { role: 'model', parts: [{ text: 'ok' }] }, finishReason: 'STOP' }], usageMetadata: { promptTokenCount: 1, candidatesTokenCount: 1 } };
    return stream ? { type: 'text/event-stream', body: `data: ${JSON.stringify(answer)}\n\n` } : { type: 'application/json', body: JSON.stringify(answer) };
  }
  if (url.endsWith('/messages') || provider === 'custom-anthropic') {
    if (!stream) return { type: 'application/json', body: JSON.stringify({ id: 'msg_1', type: 'message', role: 'assistant', model: 'm', content: [{ type: 'text', text: 'ok' }], stop_reason: 'end_turn', usage: { input_tokens: 1, output_tokens: 1 } }) };
    const events = [
      { type: 'message_start', message: { id: 'msg_1', model: 'm', usage: { input_tokens: 1, output_tokens: 1 } } },
      { type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } },
      { type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: 'ok' } },
      { type: 'message_delta', delta: { stop_reason: 'end_turn' }, usage: { output_tokens: 1 } },
    ];
    return { type: 'text/event-stream', body: events.map((e) => `event: ${e.type}\ndata: ${JSON.stringify(e)}\n\n`).join('') };
  }
  if (url.endsWith('/api/chat')) {
    const line = { model: 'm', message: { role: 'assistant', content: 'ok' }, done: true, prompt_eval_count: 1, eval_count: 1 };
    return { type: stream ? 'application/x-ndjson' : 'application/json', body: JSON.stringify(line) + (stream ? '\n' : '') };
  }
  if (!stream) return { type: 'application/json', body: JSON.stringify({ id: 'c1', object: 'chat.completion', model: 'm', choices: [{ index: 0, message: { role: 'assistant', content: 'ok' }, finish_reason: 'stop' }], usage: { prompt_tokens: 1, completion_tokens: 1, total_tokens: 2 } }) };
  const chunk = { id: 'c1', object: 'chat.completion.chunk', model: 'm', choices: [{ index: 0, delta: { content: 'ok' }, finish_reason: 'stop' }] };
  return { type: 'text/event-stream', body: `data: ${JSON.stringify(chunk)}\n\ndata: [DONE]\n\n` };
}

const KEPT_HEADERS = ['anthropic-beta', 'x-grok-conv-id'];
const redact = (text: string) => text.replaceAll('test-key', '<redacted>');
let current: { provider: string; kept: string[]; reply?: string; status?: number; stream: boolean; requests: Array<Record<string, unknown>> } = { provider: '', kept: KEPT_HEADERS, stream: false, requests: [] };

globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
  const url = input instanceof Request ? input.url : String(input);
  const raw = init?.body ?? (input instanceof Request ? await input.text() : undefined);
  const headers = new Headers(init?.headers ?? (input instanceof Request ? input.headers : undefined));
  current.requests.push({
    url: redact(url),
    headers: Object.fromEntries(current.kept.filter((h) => headers.has(h)).map((h) => [h, redact(headers.get(h) as string)])),
    body: typeof raw === 'string' ? JSON.parse(raw) : null,
  });
  const generic = genericReply(url, current.stream, current.provider);
  const body = current.reply ?? generic.body;
  const status = current.status ?? 200;
  const type = current.reply === undefined ? generic.type
    : status !== 200 ? 'application/json'
    : url.endsWith('/api/chat') ? 'application/x-ndjson' : current.stream ? 'text/event-stream' : 'application/json';
  // An error reply is answered once: the OpenAI SDK's own retries are told off.
  const extra: Record<string, string> = status === 200 ? {} : { 'x-should-retry': 'false' };
  return new Response(body, { status, headers: { 'content-type': type, ...extra } });
}) as typeof fetch;

/** What both sides compare of a completion. */
function view(r: Record<string, any>) {
  return {
    content: r.content,
    toolCalls: (r.toolCalls ?? []).map((tc: any) => ({ id: tc.id, name: tc.name, arguments: tc.arguments })),
    finishReason: r.finishReason,
    model: r.model ?? null,
    requestId: r.requestId ?? null,
    reasoningContent: r.reasoningContent ?? null,
    providerRaw: r.providerRaw ?? null,
    usage: { inputTokens: r.usage.inputTokens, outputTokens: r.usage.outputTokens, totalTokens: r.usage.totalTokens, available: r.usage.available },
  };
}

function errorView(e: any) {
  return { error: { reason: e?.reason ?? null, message: String(e?.message ?? e) } };
}

async function drain(gen: AsyncGenerator<StreamChunk>) {
  for await (const _ of gen) { /* the request is what matters */ }
}

async function* replay(chunks: StreamChunk[]): AsyncGenerator<StreamChunk> {
  for (const c of chunks) yield c;
}

// The env config needs these to validate; dummy values, nothing is encrypted or signed here.
for (const key of ['MASTER_KEY', 'JWT_SECRET', 'SESSION_SECRET']) process.env[key] ??= 'provider-peer-placeholder-0123456789abcdef';
const cfg = getConfig();
// The LiteLLM client is built on first use from these.
cfg.litellm.proxyUrl = 'http://litellm.test';
cfg.litellm.apiKey = 'test-key';
const results: unknown[] = [];
for (const c of fixture.cases) {
  const savedEnv: Record<string, string | undefined> = {};
  for (const [k, v] of Object.entries(c.env ?? {})) { savedEnv[k] = process.env[k]; process.env[k] = v; }
  const savedOllama = { ...cfg.ollama };
  cfg.ollama.contextLength = c.ollama?.contextLength;
  if (c.ollama?.keepAlive) cfg.ollama.keepAlive = c.ollama.keepAlive;
  try {
    if (c.kind === 'body') {
      const out: Record<string, unknown> = { name: c.name };
      for (const stream of [false, true]) {
        current = { provider: c.provider, kept: [...KEPT_HEADERS, ...(c.headers ?? [])], stream, requests: [] };
        const p = provider(c.provider);
        try {
          if (stream) await drain(p.stream(options(c)));
          else await p.complete(options(c));
          out[stream ? 'stream' : 'whole'] = current.requests[0] ?? null;
        } catch (e) {
          out[stream ? 'stream' : 'whole'] = errorView(e);
        }
      }
      results.push(out);
    } else if (c.kind === 'response') {
      current = { provider: c.provider, kept: KEPT_HEADERS, stream: !!c.stream, reply: c.reply, status: c.status, requests: [] };
      const p = provider(c.provider);
      const o = options(c);
      try {
        const r = c.stream ? await collectStream(p.stream(o), o, p.name) : await p.complete(o);
        results.push({ name: c.name, result: view(r as unknown as Record<string, any>) });
      } catch (e) {
        results.push({ name: c.name, result: errorView(e) });
      }
    } else {
      try {
        const r = await collectStream(replay(c.chunks ?? []), options(c), c.provider);
        results.push({ name: c.name, result: view(r as unknown as Record<string, any>) });
      } catch (e) {
        results.push({ name: c.name, result: errorView(e) });
      }
    }
  } finally {
    for (const [k, v] of Object.entries(savedEnv)) { if (v === undefined) delete process.env[k]; else process.env[k] = v; }
    Object.assign(cfg.ollama, savedOllama);
    if (savedOllama.contextLength === undefined) delete (cfg.ollama as { contextLength?: number }).contextLength;
  }
}
// Exit only once the pipe has taken all of it (a large write to a pipe is asynchronous).
process.stdout.write(`\n${JSON.stringify(results)}\n`, () => process.exit(0));
