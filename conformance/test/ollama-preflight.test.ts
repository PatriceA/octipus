import assert from 'node:assert/strict';
import { createServer, type Server } from 'node:http';
import type { AddressInfo } from 'node:net';
import { describe, it } from 'node:test';
import { requireOllama } from '../src/run.ts';

// The recorded `ollama` capability row depends on the host's Ollama (docs/handoffs/c3815e7e.md).
async function serve(status: number): Promise<{ server: Server; url: string }> {
  const server = createServer((_req, res) => { res.statusCode = status; res.end('{}'); });
  await new Promise<void>((done) => server.listen(0, '127.0.0.1', done));
  return { server, url: `http://127.0.0.1:${(server.address() as AddressInfo).port}/api/tags` };
}

describe('Ollama preflight', () => {
  it('accepts a reachable Ollama, as Node\'s probe does for any status below 500', async () => {
    for (const status of [200, 404]) {
      const { server, url } = await serve(status);
      try { await requireOllama(url); } finally { server.close(); }
    }
  });

  it('rejects a 5xx answer and a refused connection', async () => {
    const { server, url } = await serve(503);
    try {
      await assert.rejects(requireOllama(url), /unreachable \(HTTP 503\)/);
    } finally { await new Promise((done) => server.close(done)); }
    await assert.rejects(requireOllama(url), /unreachable \(fetch failed\)/);
  });
});
