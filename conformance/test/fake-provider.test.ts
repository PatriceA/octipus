import assert from 'node:assert/strict';
import { after, before, describe, it } from 'node:test';
import OpenAI from 'openai';
import { fakeEmbedder } from '../node-reference/src/test-helpers/fake-embedding.ts';
import { type FakeProvider, type ProviderScript, startFakeProvider } from '../src/fake-provider.ts';

const SCRIPT: ProviderScript = {
  rules: [
    { match: { lastUser: 'weather', afterTool: false, tool: 'get_weather' }, reply: { text: 'Checking the weather now.', toolCalls: [{ name: 'get_weather', arguments: { city: 'Berlin', days: 2 } }] } },
    { match: { afterTool: true }, reply: { text: 'It is sunny in Berlin today.' } },
    { match: { lastUser: '^once$' }, times: 1, reply: { text: 'first' } },
    { match: { lastUser: '^once$' }, reply: { text: 'second' } },
    { match: { lastUser: 'fail' }, reply: { status: 503, error: 'overloaded' } },
  ],
  models: ['fake-model'],
};

const weatherTool = { type: 'function' as const, function: { name: 'get_weather', parameters: { type: 'object', properties: { city: { type: 'string' } } } } };

async function post(url: string, body: unknown): Promise<Response> {
  return fetch(url, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) });
}

/** Parse an SSE body into [event, data] pairs. */
function sseEvents(text: string): Array<{ event?: string; data: string }> {
  return text.split('\n\n').filter(Boolean).map((block) => {
    const lines = block.split('\n');
    return { event: lines.find((l) => l.startsWith('event: '))?.slice(7), data: lines.filter((l) => l.startsWith('data: ')).map((l) => l.slice(6)).join('\n') };
  });
}

describe('fake provider', () => {
  let p: FakeProvider;
  let openai: OpenAI;
  before(async () => {
    p = await startFakeProvider(SCRIPT);
    openai = new OpenAI({ baseURL: `${p.url}/v1`, apiKey: 'x', maxRetries: 0 });
  });
  after(() => p.close());

  it('OpenAI: non-streaming tool call through the official SDK', async () => {
    const r = await openai.chat.completions.create({ model: 'fake-model', messages: [{ role: 'user', content: 'weather in Berlin?' }], tools: [weatherTool] });
    const call = r.choices[0].message.tool_calls?.[0];
    assert.equal(r.choices[0].finish_reason, 'tool_calls');
    assert.equal(call?.type === 'function' && call.function.name, 'get_weather');
    assert.deepEqual(call?.type === 'function' && JSON.parse(call.function.arguments), { city: 'Berlin', days: 2 });
  });

  it('OpenAI: streamed text and tool call reassemble through the SDK; ids are content-derived', async () => {
    const run = async () => {
      const stream = await openai.chat.completions.create({ model: 'fake-model', stream: true, messages: [{ role: 'user', content: 'weather in Berlin?' }], tools: [weatherTool] });
      let text = '';
      let name = '';
      let args = '';
      let id = '';
      let finish = '';
      let chunks = 0;
      for await (const c of stream) {
        chunks++;
        const d = c.choices[0]?.delta;
        text += d?.content ?? '';
        for (const t of d?.tool_calls ?? []) {
          id ||= t.id ?? '';
          name += t.function?.name ?? '';
          args += t.function?.arguments ?? '';
        }
        finish ||= c.choices[0]?.finish_reason ?? '';
      }
      return { text, name, args: JSON.parse(args), id, finish, chunks };
    };
    const a = await run();
    assert.equal(a.text, 'Checking the weather now.');
    assert.equal(a.name, 'get_weather');
    assert.deepEqual(a.args, { city: 'Berlin', days: 2 });
    assert.equal(a.finish, 'tool_calls');
    assert.ok(a.chunks >= 4, 'text and arguments arrive split over several chunks');
    assert.equal((await run()).id, a.id);
  });

  it('OpenAI: tool result turn gets the follow-up rule', async () => {
    const r = await openai.chat.completions.create({
      model: 'fake-model',
      messages: [
        { role: 'user', content: 'weather in Berlin?' },
        { role: 'assistant', content: null, tool_calls: [{ id: 'c1', type: 'function', function: { name: 'get_weather', arguments: '{}' } }] },
        { role: 'tool', tool_call_id: 'c1', content: 'sunny' },
      ],
    });
    assert.equal(r.choices[0].message.content, 'It is sunny in Berlin today.');
  });

  it('times: rules are consumed in request order', async () => {
    const ask = async () => (await openai.chat.completions.create({ model: 'm', messages: [{ role: 'user', content: 'once' }] })).choices[0].message.content;
    assert.equal(await ask(), 'first');
    assert.equal(await ask(), 'second');
  });

  it('scripted error status reaches the client', async () => {
    const r = await post(`${p.url}/v1/chat/completions`, { model: 'm', messages: [{ role: 'user', content: 'please fail' }] });
    assert.equal(r.status, 503);
    assert.match(await r.text(), /overloaded/);
  });

  it('unknown request fails loudly and is recorded', async () => {
    const before = p.unmatched.length;
    const r = await post(`${p.url}/v1/chat/completions`, { model: 'm', messages: [{ role: 'user', content: 'nothing scripts this' }] });
    assert.equal(r.status, 500);
    assert.match(await r.text(), /no scripted reply/);
    assert.equal(p.unmatched.length, before + 1);
    assert.equal((await post(`${p.url}/v1/unknown`, {})).status, 404);
  });

  it('Anthropic: JSON and SSE carry text and tool_use', async () => {
    const body = { model: 'claude-fake', max_tokens: 100, system: 'sys', messages: [{ role: 'user', content: [{ type: 'text', text: 'weather?' }] }], tools: [{ name: 'get_weather', input_schema: { type: 'object' } }] };
    const json = (await (await post(`${p.url}/v1/messages`, body)).json()) as { content: Array<{ type: string; text?: string; input?: unknown }>; stop_reason: string };
    assert.equal(json.stop_reason, 'tool_use');
    assert.deepEqual(json.content.map((c) => c.type), ['text', 'tool_use']);
    assert.deepEqual(json.content[1].input, { city: 'Berlin', days: 2 });

    const r = await post(`${p.url}/v1/messages`, { ...body, stream: true });
    assert.equal(r.headers.get('content-type'), 'text/event-stream');
    const events = sseEvents(await r.text());
    for (const e of events) assert.equal(JSON.parse(e.data).type, e.event, 'event name matches data.type');
    assert.deepEqual([events[0].event, events.at(-1)?.event], ['message_start', 'message_stop']);
    const deltas = events.filter((e) => e.event === 'content_block_delta').map((e) => JSON.parse(e.data).delta);
    assert.equal(deltas.filter((d) => d.type === 'text_delta').map((d) => d.text).join(''), 'Checking the weather now.');
    assert.deepEqual(JSON.parse(deltas.filter((d) => d.type === 'input_json_delta').map((d) => d.partial_json).join('')), { city: 'Berlin', days: 2 });
    assert.equal(JSON.parse(events.find((e) => e.event === 'message_delta')?.data ?? '{}').delta.stop_reason, 'tool_use');

    const followUp = { ...body, messages: [...body.messages, { role: 'assistant', content: [{ type: 'tool_use', id: 't', name: 'get_weather', input: {} }] }, { role: 'user', content: [{ type: 'tool_result', tool_use_id: 't', content: 'sunny' }] }] };
    const j2 = (await (await post(`${p.url}/v1/messages`, followUp)).json()) as { content: Array<{ text: string }> };
    assert.equal(j2.content[0].text, 'It is sunny in Berlin today.');
  });

  it('Ollama: NDJSON stream by default, JSON with stream:false, tool calls with object arguments', async () => {
    const body = { model: 'llama-fake', messages: [{ role: 'user', content: 'weather?' }], tools: [weatherTool] };
    const r = await post(`${p.url}/api/chat`, body);
    assert.equal(r.headers.get('content-type'), 'application/x-ndjson');
    const lines = (await r.text()).trim().split('\n').map((l) => JSON.parse(l));
    assert.ok(lines.length >= 2);
    assert.deepEqual(lines.map((l) => l.done), [...lines.slice(1).map(() => false), true]);
    assert.equal(lines.map((l) => l.message.content).join(''), 'Checking the weather now.');
    assert.deepEqual(lines.at(-1).message.tool_calls, [{ function: { name: 'get_weather', arguments: { city: 'Berlin', days: 2 } } }]);

    const j = (await (await post(`${p.url}/api/chat`, { ...body, stream: false })).json()) as { done: boolean; message: { content: string } };
    assert.equal(j.done, true);
    assert.equal(j.message.content, 'Checking the weather now.');
  });

  it('embeddings mirror src/test-helpers/fake-embedding.ts on all three endpoints', async () => {
    const expected = fakeEmbedder()('pricing of the product');
    const o = await openai.embeddings.create({ model: 'emb', input: ['pricing of the product'] });
    assert.deepEqual(o.data[0].embedding, expected);
    const e = (await (await post(`${p.url}/api/embed`, { model: 'emb', input: 'pricing of the product' })).json()) as { embeddings: number[][] };
    assert.deepEqual(e.embeddings[0], expected);
    const legacy = (await (await post(`${p.url}/api/embeddings`, { model: 'emb', prompt: 'pricing of the product' })).json()) as { embedding: number[] };
    assert.deepEqual(legacy.embedding, expected);
  });

  it('model listings', async () => {
    const list = await openai.models.list();
    assert.deepEqual(list.data.map((m) => m.id), ['fake-model']);
    const tags = (await (await fetch(`${p.url}/api/tags`)).json()) as { models: Array<{ name: string }> };
    assert.deepEqual(tags.models.map((m) => m.name), ['fake-model']);
  });

  it('delayMs fixes the completion order of concurrent requests', async () => {
    p.load({ rules: [{ match: { lastUser: 'slow' }, reply: { text: 'slow', delayMs: 150 } }, { reply: { text: 'fast' } }] });
    const done: string[] = [];
    const ask = (q: string) => openai.chat.completions.create({ model: 'm', messages: [{ role: 'user', content: q }] }).then((r) => done.push(String(r.choices[0].message.content)));
    await Promise.all([ask('slow'), ask('quick')]);
    assert.deepEqual(done, ['fast', 'slow']);
  });

  it('load() swaps the script and resets the logs', async () => {
    p.load({ rules: [{ reply: { text: 'swapped' } }] });
    assert.equal(p.log.length, 0);
    const r = await openai.chat.completions.create({ model: 'm', messages: [{ role: 'user', content: 'anything' }] });
    assert.equal(r.choices[0].message.content, 'swapped');
    assert.deepEqual(p.log.map((l) => l.rule), [0]);
  });
});

/**
 * Every chat dialect × stream mode × with/without tool call, decoded the way a
 * client reassembles it: the same scripted reply must arrive whole on each path.
 */
describe('fake provider: protocol × stream × tool-call matrix', () => {
  const MATRIX: ProviderScript = {
    rules: [
      { match: { lastUser: '^tool$' }, reply: { text: 'Calling a tool now.', toolCalls: [{ name: 'lookup', arguments: { q: 'x', n: 1 } }] } },
      { match: { lastUser: '^text$' }, reply: { text: 'Plain answer with several words.' } },
    ],
  };
  let p: FakeProvider;
  before(async () => { p = await startFakeProvider(MATRIX); });
  after(() => p.close());

  type Decoded = { text: string; calls: Array<{ name: string; args: unknown }> };

  const decoders: Record<'openai' | 'anthropic' | 'ollama', (stream: boolean, r: Response) => Promise<Decoded>> = {
    async openai(stream, r) {
      if (!stream) {
        const msg = ((await r.json()) as { choices: Array<{ message: { content: string | null; tool_calls?: Array<{ function: { name: string; arguments: string } }> } }> }).choices[0].message;
        return { text: msg.content ?? '', calls: (msg.tool_calls ?? []).map((c) => ({ name: c.function.name, args: JSON.parse(c.function.arguments) })) };
      }
      const events = sseEvents(await r.text()).map((e) => e.data);
      assert.equal(events.at(-1), '[DONE]');
      let text = '';
      const calls: Array<{ name: string; args: string }> = [];
      for (const d of events.slice(0, -1).map((x) => JSON.parse(x).choices[0].delta)) {
        text += d.content ?? '';
        for (const tc of d.tool_calls ?? []) {
          calls[tc.index] ??= { name: '', args: '' };
          calls[tc.index].name += tc.function?.name ?? '';
          calls[tc.index].args += tc.function?.arguments ?? '';
        }
      }
      return { text, calls: calls.map((c) => ({ name: c.name, args: JSON.parse(c.args) })) };
    },
    async anthropic(stream, r) {
      if (!stream) {
        const content = ((await r.json()) as { content: Array<{ type: string; text?: string; name?: string; input?: unknown }> }).content;
        return { text: content.filter((c) => c.type === 'text').map((c) => c.text).join(''), calls: content.filter((c) => c.type === 'tool_use').map((c) => ({ name: String(c.name), args: c.input })) };
      }
      let text = '';
      const calls: Array<{ name: string; args: string }> = [];
      for (const e of sseEvents(await r.text()).map((x) => JSON.parse(x.data))) {
        if (e.type === 'content_block_start' && e.content_block.type === 'tool_use') calls[e.index] = { name: e.content_block.name, args: '' };
        if (e.type === 'content_block_delta' && e.delta.type === 'text_delta') text += e.delta.text;
        if (e.type === 'content_block_delta' && e.delta.type === 'input_json_delta') calls[e.index].args += e.delta.partial_json;
      }
      return { text, calls: calls.filter(Boolean).map((c) => ({ name: c.name, args: JSON.parse(c.args) })) };
    },
    async ollama(stream, r) {
      const lines = stream ? (await r.text()).trim().split('\n').map((l) => JSON.parse(l)) : [await r.json()];
      assert.equal(lines.at(-1).done, true);
      const calls = lines.flatMap((l) => l.message.tool_calls ?? []) as Array<{ function: { name: string; arguments: unknown } }>;
      return { text: lines.map((l) => l.message.content).join(''), calls: calls.map((c) => ({ name: c.function.name, args: c.function.arguments })) };
    },
  };

  const request = (api: 'openai' | 'anthropic' | 'ollama', stream: boolean, prompt: string) => {
    const tools = [{ type: 'function', function: { name: 'lookup', parameters: { type: 'object' } } }];
    if (api === 'openai') return post(`${p.url}/v1/chat/completions`, { model: 'm', stream, messages: [{ role: 'user', content: prompt }], tools });
    if (api === 'anthropic') return post(`${p.url}/v1/messages`, { model: 'm', stream, max_tokens: 10, messages: [{ role: 'user', content: prompt }], tools: [{ name: 'lookup', input_schema: { type: 'object' } }] });
    return post(`${p.url}/api/chat`, { model: 'm', stream, messages: [{ role: 'user', content: prompt }], tools });
  };

  for (const api of ['openai', 'anthropic', 'ollama'] as const) {
    for (const stream of [false, true]) {
      for (const withTool of [false, true]) {
        it(`${api} ${stream ? 'streaming' : 'non-streaming'} ${withTool ? 'with' : 'without'} tool call`, async () => {
          const r = await request(api, stream, withTool ? 'tool' : 'text');
          assert.equal(r.status, 200);
          const expectedType = !stream ? 'application/json' : api === 'ollama' ? 'application/x-ndjson' : 'text/event-stream';
          assert.equal(r.headers.get('content-type'), expectedType);
          assert.deepEqual(await decoders[api](stream, r), withTool
            ? { text: 'Calling a tool now.', calls: [{ name: 'lookup', args: { q: 'x', n: 1 } }] }
            : { text: 'Plain answer with several words.', calls: [] });
        });
      }
    }
  }

  it('Ollama /api/generate: NDJSON by default, JSON with stream:false, tool calls refused', async () => {
    const lines = (await (await post(`${p.url}/api/generate`, { model: 'ocr', prompt: 'text' })).text()).trim().split('\n').map((l) => JSON.parse(l));
    assert.equal(lines.map((l) => l.response).join(''), 'Plain answer with several words.');
    assert.deepEqual(lines.map((l) => l.done), [...lines.slice(1).map(() => false), true]);
    const j = (await (await post(`${p.url}/api/generate`, { model: 'ocr', prompt: 'text', stream: false, images: ['aGk='] })).json()) as { response: string; done: boolean };
    assert.deepEqual([j.response, j.done], ['Plain answer with several words.', true]);
    assert.equal((await post(`${p.url}/api/generate`, { model: 'ocr', prompt: 'tool', stream: false })).status, 400);
  });

  it('an unmatched request in any dialect is a 500 and lands in `unmatched`', async () => {
    p.load(MATRIX);
    for (const api of ['openai', 'anthropic', 'ollama'] as const) assert.equal((await request(api, false, 'nothing scripted')).status, 500);
    assert.equal((await post(`${p.url}/api/generate`, { model: 'ocr', prompt: 'nothing', stream: false })).status, 500);
    assert.deepEqual(p.unmatched.map((u) => u.path), ['/v1/chat/completions', '/v1/messages', '/api/chat', '/api/generate']);
    assert.deepEqual(p.log.map((l) => l.rule), [null, null, null, null]);
  });
});
