/**
 * contract/mcp-tools.json — the tools of the standalone MCP server (mcp-server/).
 *
 * Read over the MCP protocol itself: `createServer()` from mcp-server/src is
 * connected to an in-memory client and `tools/list` answers, so the schemas
 * are the ones a client receives, not a re-derivation of the Zod source.
 *
 * - group: the mcp-server/src/tools/<group>.ts file whose register function
 *   adds the tool (each register function run alone on a fresh server).
 * - gating: the module / capability that hides a tool, found by answering the
 *   server's own `/api/modules` probe with one module or capability on at a
 *   time (MODULES from src/modules, CAPABILITIES from src/shared).
 * - toolsets: `full` lists every tool; `compact` offers three tools and
 *   reaches the full set through `octipus_call_tool`.
 */
import { readdirSync } from 'node:fs';
import { join } from 'node:path';
import { applyContractEnv, REPO_ROOT, report, writeStable } from './lib';

applyContractEnv();

const MCP = join(REPO_ROOT, 'mcp-server');
const sdk = (p: string) => import(join(MCP, 'node_modules/@modelcontextprotocol/sdk/dist/esm', p));
const { Client } = await sdk('client/index.js');
const { InMemoryTransport } = await sdk('inMemory.js');
const { McpServer } = await sdk('server/mcp.js');
const { createServer } = await import(join(MCP, 'src/server.ts'));
const { OctiClient } = await import(join(MCP, 'src/client.ts'));
const { MODULES } = await import('@/modules');
const { CAPABILITIES } = await import('@/shared/capabilities');

type Json = Record<string, unknown>;
/** Code-unit order: unlike localeCompare it does not depend on the host's ICU locale. */
const byName = (a: string, b: string): number => (a < b ? -1 : a > b ? 1 : 0);
interface ToolInfo { name: string; description?: string; inputSchema: Json; outputSchema?: Json; annotations?: Json; title?: string }
interface ModulesState { enabled: string[]; capabilities: Record<string, boolean> | null }

// No backend runs here: every OctiClient call fails loudly except the module
// probe, which answers with the state under test.
let modulesState: ModulesState = { enabled: [], capabilities: {} };
OctiClient.prototype.getModulesState = async () => modulesState;
OctiClient.prototype.request = async (path: string) => {
  throw new Error(`contract capture: no backend for ${path}`);
};

async function listTools(server: { connect: (t: unknown) => Promise<void>; close: () => Promise<void> }): Promise<ToolInfo[]> {
  const client = new Client({ name: 'contract-capture', version: '1' });
  const [clientSide, serverSide] = InMemoryTransport.createLinkedPair();
  await server.connect(serverSide);
  await client.connect(clientSide);
  const tools: ToolInfo[] = [];
  let cursor: string | undefined;
  do {
    const page = await client.listTools(cursor ? { cursor } : undefined);
    tools.push(...page.tools);
    cursor = page.nextCursor;
  } while (cursor);
  await client.close();
  await server.close();
  return tools;
}

/** Tool names visible on a `full` server once the module probe answered `state`. */
async function visibleUnder(state: ModulesState): Promise<Set<string>> {
  modulesState = state;
  const server = createServer('http://127.0.0.1:9', { toolset: 'full' });
  // syncModules runs un-awaited inside createServer; let it settle.
  await new Promise((r) => setTimeout(r, 50));
  return new Set((await listTools(server)).map((t) => t.name));
}

// Full schemas: every gate open.
const moduleIds = MODULES.map((m: { id: string }) => m.id).sort();
const allCaps = Object.fromEntries(CAPABILITIES.map((c: string) => [c, true]));
modulesState = { enabled: moduleIds, capabilities: allCaps };
const fullServer = createServer('http://127.0.0.1:9', { toolset: 'full' });
await new Promise((r) => setTimeout(r, 50));
const tools = await listTools(fullServer);

// Groups: each register function alone.
const groupOf = new Map<string, string>();
for (const file of readdirSync(join(MCP, 'src/tools')).filter((f) => f.endsWith('.ts') && !f.endsWith('.test.ts')).sort()) {
  const mod = await import(join(MCP, 'src/tools', file));
  for (const [name, fn] of Object.entries(mod)) {
    if (!/^register\w+Tools$/.test(name) || typeof fn !== 'function') continue;
    const server = new McpServer({ name: 'group-probe', version: '1' });
    (fn as (s: unknown, c: unknown) => void)(server, new OctiClient('http://127.0.0.1:9'));
    for (const t of await listTools(server)) {
      if (groupOf.has(t.name)) throw new Error(`Tool ${t.name} registered by two groups`);
      groupOf.set(t.name, file.replace(/\.ts$/, ''));
    }
  }
}

// Gating.
const ungated = await visibleUnder({ enabled: [], capabilities: {} });
const modulesOnCapsOn = await visibleUnder({ enabled: [], capabilities: null });
const moduleOf = new Map<string, string[]>();
for (const id of moduleIds) {
  for (const name of await visibleUnder({ enabled: [id], capabilities: null })) {
    if (!modulesOnCapsOn.has(name)) moduleOf.set(name, [...(moduleOf.get(name) ?? []), id]);
  }
}
const allModulesNoCaps = await visibleUnder({ enabled: moduleIds, capabilities: {} });
const capabilityOf = new Map<string, string[]>();
for (const cap of [...CAPABILITIES].sort()) {
  for (const name of await visibleUnder({ enabled: moduleIds, capabilities: { [cap]: true } })) {
    if (!allModulesNoCaps.has(name)) capabilityOf.set(name, [...(capabilityOf.get(name) ?? []), cap]);
  }
}

modulesState = { enabled: moduleIds, capabilities: allCaps };
const compactTools = await listTools(createServer('http://127.0.0.1:9', { toolset: 'compact' }));

const entries = tools
  .map((t) => ({
    name: t.name,
    title: t.title,
    group: groupOf.get(t.name) ?? null,
    description: t.description,
    inputSchema: t.inputSchema,
    outputSchema: t.outputSchema,
    annotations: t.annotations,
    gating: ungated.has(t.name) ? null : { modules: moduleOf.get(t.name) ?? [], capabilities: capabilityOf.get(t.name) ?? [] },
    toolsets: { full: true, compact: 'via octipus_call_tool' },
  }))
  .sort((a, b) => byName(a.name, b.name));

const ungrouped = entries.filter((e) => e.group === null).map((e) => e.name);
if (ungrouped.length) throw new Error(`Tools without a group: ${ungrouped.join(', ')}`);

const groups = [...new Set(entries.map((e) => e.group as string))].sort();
writeStable('mcp-tools.json', {
  description: 'Generated by contract/scripts/mcp.ts from tools/list of mcp-server createServer(). Do not edit by hand.',
  serverName: 'octipus',
  counts: { tools: entries.length, groups: groups.length, gated: entries.filter((e) => e.gating).length, compact: compactTools.length },
  groups: Object.fromEntries(groups.map((g) => [g, entries.filter((e) => e.group === g).map((e) => e.name)])),
  toolsets: {
    full: entries.map((e) => e.name),
    compact: compactTools.map((t) => ({ name: t.name, description: t.description, inputSchema: t.inputSchema })).sort((a, b) => byName(a.name, b.name)),
  },
  tools: entries,
});

report('mcp', { tools: entries.length, groups: groups.length, gated: entries.filter((e) => e.gating).length, compact: compactTools.length });
process.exit(0);
