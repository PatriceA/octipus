/**
 * MCP scenario: the standalone MCP server (mcp-server/) driving the backend under test.
 *
 * `createServer()` from mcp-server/src runs in this process behind an in-memory
 * MCP client (the same approach as contract/scripts/mcp.ts), so every backend
 * request it makes goes through the recording `fetch` and is compared like any
 * other scenario traffic. The mcp-server/test suites themselves stub the backend
 * and test the MCP server only; see conformance/README.md.
 *
 * Called: every `octipus_list_*` / `octipus_get_*` tool whose input schema has no
 * required argument — reads whose result depends only on backend state. Each
 * call is one test named `mcp:<tool>`, which `npm run coverage` counts as
 * coverage of that tool.
 */
import { join, resolve } from 'node:path';
import type { APIClient } from '../../scripts/e2e/client.ts';
import type { TestRunner } from '../../scripts/e2e/runner.ts';

const MCP = resolve(import.meta.dirname, '../../mcp-server');
const sdk = (p: string) => import(join(MCP, 'node_modules/@modelcontextprotocol/sdk/dist/esm', p));

interface ToolInfo { name: string; inputSchema?: { required?: string[] } }
interface CallResult { isError?: boolean; content?: Array<{ type: string; text?: string }> }
interface McpClient {
  connect(t: unknown): Promise<void>;
  listTools(p?: { cursor?: string }): Promise<{ tools: ToolInfo[]; nextCursor?: string }>;
  callTool(p: { name: string; arguments: Record<string, unknown> }): Promise<CallResult>;
  close(): Promise<void>;
}

/** Read-only tools a scenario can call without inventing arguments. */
export const isArgumentFreeRead = (t: ToolInfo): boolean => /^octipus_(list|get)_/.test(t.name) && !(t.inputSchema?.required?.length);

export async function testMcpTools(runner: TestRunner, _client: APIClient): Promise<void> {
  const { fixtures, BASE_URL } = await import('../../scripts/e2e/fixtures.ts');
  if (!fixtures.authToken) throw new Error('mcp-tools needs the session token of the auth scenario');
  const token = fixtures.authToken;
  const backendOrigin = new URL(BASE_URL).origin;
  const { Client } = await sdk('client/index.js');
  const { InMemoryTransport } = await sdk('inMemory.js');
  // OctiClient reads its credential when created; the e2e user's session token is a valid bearer.
  process.env.OCTIPUS_API_KEY = token;
  const { createServer } = (await import(join(MCP, 'src/server.ts'))) as { createServer: (url: string, o: { toolset: 'full' }) => { connect(t: unknown): Promise<void>; close(): Promise<void> } };
  const server = createServer(backendOrigin, { toolset: 'full' });
  const client = new Client({ name: 'octipus-conformance', version: '1' }) as McpClient;
  const [clientSide, serverSide] = InMemoryTransport.createLinkedPair();
  try {
    await server.connect(serverSide);
    await client.connect(clientSide);
    // ponytail: fixed wait for createServer's un-awaited /api/modules probe, which decides the visible tools; a local
    // backend answers in milliseconds. Replace with a probe hook if mcp-server ever exposes one.
    await new Promise((r) => setTimeout(r, 1000));
    const tools: ToolInfo[] = [];
    let cursor: string | undefined;
    do {
      const page = await client.listTools(cursor ? { cursor } : undefined);
      tools.push(...page.tools);
      cursor = page.nextCursor;
    } while (cursor);
    await runner.test('mcp tools/list answers', async () => {
      if (!tools.length) throw new Error('no tools listed');
    });
    for (const tool of tools.filter(isArgumentFreeRead).sort((a, b) => a.name.localeCompare(b.name))) {
      await runner.test(`mcp:${tool.name}`, async () => {
        const r = await client.callTool({ name: tool.name, arguments: {} });
        if (r.isError) throw new Error((r.content ?? []).map((c) => c.text ?? '').join(' ').slice(0, 300));
      });
    }
  } finally {
    // Closing the server also stops its 60 s module refresh timer, so no request leaks into a later scenario.
    await client.close();
    await server.close();
  }
}
