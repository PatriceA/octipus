/**
 * Records `voice_body_limit_fixture.json`: how large a request body Node's
 * HTTP layer (src/api/http on `@hono/node-server`) hands to a route. The
 * voice routes use its two body paths: the global parse (a `t.Object` body,
 * e.g. `/transcribe`) and `type: 'text'` with `request.text()` (the carrier
 * webhooks). Node sets no size limit; the ceiling is V8's longest string,
 * because both paths read the body as one string. The Rust port
 * (routes/voice/mod.rs, tests/voice_dark.rs) takes the same ceiling.
 *
 * Run from the repository root (needs ~3 GiB of free memory):
 *   TSX_TSCONFIG_PATH=tsconfig.json node_modules/.bin/tsx \
 *     --import ./scripts/md-loader.mjs rust/crates/octipus-api/tests/voice_body_limit_record.ts
 */
import { constants } from 'node:buffer';
import { writeFileSync } from 'node:fs';
import { Elysia, listen, t } from '@/api/http';

const MIB = 1024 * 1024;
const BUN_DEFAULT = 128 * MIB;

const app = new Elysia()
  .post('/json', ({ body }) => ({ audioLength: (body as { audio: string }).audio.length }), {
    body: t.Object({ audio: t.String() }),
  })
  .post('/text', ({ body }) => ({ length: (body as string).length }), {
    type: 'text',
    parse: ({ request }) => request.text(),
  });
const server = listen(app, { hostname: '127.0.0.1', port: 0 });
// `listen` binds asynchronously; the port reads 0 until then.
while (server.port === 0) await new Promise((r) => setTimeout(r, 10));

/** A JSON body `{"audio":"AAA…"}` of exactly `bytes` bytes. */
function jsonBody(bytes: number): Buffer {
  const head = Buffer.from('{"audio":"');
  const tail = Buffer.from('"}');
  const out = Buffer.alloc(bytes, 'A');
  head.copy(out, 0);
  tail.copy(out, bytes - tail.length);
  return out;
}

const cases: unknown[] = [];
try {
  for (const [route, bytes] of [
    ['/json', BUN_DEFAULT + 1],
    ['/text', BUN_DEFAULT + 1],
    ['/json', constants.MAX_STRING_LENGTH],
    ['/text', constants.MAX_STRING_LENGTH],
    ['/json', constants.MAX_STRING_LENGTH + 1],
    ['/text', constants.MAX_STRING_LENGTH + 1],
  ] as const) {
    const body = route === '/json' ? jsonBody(bytes) : Buffer.alloc(bytes, '!');
    const res = await fetch(`http://127.0.0.1:${server.port}${route}`, {
      method: 'POST',
      headers: { 'content-type': route === '/json' ? 'application/json' : 'text/plain' },
      body,
    });
    const answer = await res.text();
    cases.push({ route, bytes, status: res.status, answer: answer.slice(0, 200) });
    console.log(route, bytes, res.status, answer.slice(0, 120));
  }
} finally {
  server.stop(true);
}

writeFileSync(
  new URL('./voice_body_limit_fixture.json', import.meta.url),
  `${JSON.stringify({ node: process.version, maxStringLength: constants.MAX_STRING_LENGTH, cases }, null, 2)}\n`
);
