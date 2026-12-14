/**
 * Records `src/service/root_tools.json`: the tool definitions a personal root
 * turn registers in Node (`runRootAgent`'s lazy path: the general role's
 * tools, the tool-discovery pair, the meta-tools, `capabilities`), the global
 * tools every worker adds (skill loader, test container) and `codemode`, for
 * a lite and a full root. The Rust root (`service::compose`) advertises and
 * measures the same definitions until each tool group's native handler
 * replaces its entry.
 *
 * Builds the handlers in process, as `src/index.ts` and `root-runner.ts` do,
 * under the conformance recording's environment (empty data root, no
 * database). Run from the repository root:
 *
 *   env -i PATH="$PATH" HOME="$HOME" ENV_FILE=/dev/null NODE_ENV=production \
 *     LOG_LEVEL=error STORAGE_MODE=external TZ=UTC \
 *     DATABASE_URL=postgres://x:y@127.0.0.1:1/z DATA_DIR=<empty dir> \
 *     WORKSPACE_PATH=<empty dir> MASTER_KEY=<64 hex> JWT_SECRET=<64 chars> \
 *     SESSION_SECRET=<64 chars> BOOTSTRAP_PROVIDER=custom-openai \
 *     BOOTSTRAP_MODEL=fake-model \
 *     MODULES_ENABLED=artifacts,business,channels,inbox,mail,people,protection,recall,scan-folders,voice \
 *     node_modules/.bin/tsx --tsconfig tsconfig.json \
 *       --import ./scripts/md-loader.mjs \
 *       rust/crates/octipus-agent/tests/root-tools-peer.ts
 *
 * The secrets are throwaway dummies; nothing connects to the database.
 *
 * Every module is on while recording, so the role's tools include each
 * module's; an entry of a module's tool carries `module`, and the Rust root
 * registers it only when that module is on for the turn (`isToolOn`).
 *
 * Re-record only when Node's side changes. Deleted with src/ in phase 6 (the
 * catalog stays).
 */
import { writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';

const HERE = import.meta.dirname;
const REPO = resolve(HERE, '../../../..');
const src = (p: string) => import(join(REPO, 'src', p));

const { registerBuiltinTools } = await src('tools/index.ts');
await registerBuiltinTools();
const { getToolsForRole, getRoleConfig } = await src('core/agent/roles.ts');
const { createMetaTools } = await src('core/agent/meta-tools.ts');
const { buildToolDiscoveryHandlers } = await src('tools/tool-discovery.ts');
const { buildCapabilitiesHandler } = await src('tools/self-report.ts');
const { buildSkillLoaderHandlers } = await src('tools/skill-loader.ts');
const { buildTestContainerHandlers } = await src('tools/test-container.ts');
const { buildCodemodeHandler } = await src('tools/codemode.ts');
const { enabledModules, moduleOfTool } = await src('core/modules/registry.ts');

interface Handler {
  name: string;
  description: string;
  parameters: unknown;
  toolId?: string;
  replaySafety?: string;
  discoverOnly?: boolean;
  final?: boolean;
  requires?: string[];
}

/** What the Rust side needs of a handler: its definition and the flags the advertisement reads. */
const entry = (h: Handler) => ({
  name: h.name,
  description: h.description,
  parameters: h.parameters,
  ...(h.toolId !== undefined ? { toolId: h.toolId } : {}),
  ...(h.replaySafety === 'read_only' ? { readOnly: true } : {}),
  ...(h.discoverOnly ? { discoverOnly: true } : {}),
  ...(h.final ? { final: true } : {}),
  ...(h.requires?.length ? { requires: h.requires } : {}),
  ...(h.toolId !== undefined && moduleOfTool(h.toolId) ? { module: moduleOfTool(h.toolId) } : {}),
});

const roleTools = (getToolsForRole('general') as Handler[]).filter((t) => t.toolId !== 'inline-ui');
const variant = (lite: boolean) => {
  const parentNode = { id: '__pending__', budget: {}, allowedToolIds: new Set<string>() };
  const meta = createMetaTools({} as never, { lite, parentNode: parentNode as never, swarmRefs: { detachHookRef: { current: null }, workerRef: { current: null } } }) as Handler[];
  const discovery = buildToolDiscoveryHandlers([...roleTools, ...meta]) as Handler[];
  // The lazy path's turn tools, in root-runner's order; `capabilities` closes them.
  const lazyCore = [...roleTools, ...discovery, ...meta];
  const selfReport = buildCapabilitiesHandler({ advertised: lazyCore, registered: roleTools, userId: 'u', model: 'm', role: 'general' }) as Handler;
  return { discovery: discovery.map(entry), meta: meta.map(entry), selfReport: entry(selfReport) };
};

const codemode = buildCodemodeHandler({ tools: () => [], routedTools: () => [], call: async () => ({}), signal: new AbortController().signal }) as Handler;
const catalog = {
  note: 'Recorded from Node by tests/root-tools-peer.ts; see its header.',
  coreToolIds: getRoleConfig('general').coreToolIds,
  // The recording install's modules: all of them (see the header).
  modulesOn: [...enabledModules()].sort(),
  roleTools: roleTools.map(entry),
  lite: variant(true),
  full: variant(false),
  globals: [...buildSkillLoaderHandlers(), ...buildTestContainerHandlers()].map(entry),
  codemode: entry(codemode),
};
writeFileSync(join(HERE, '../src/service/root_tools.json'), `${JSON.stringify(catalog, null, 1)}\n`);
process.stdout.write(`${JSON.stringify({ roleTools: catalog.roleTools.length, lite: catalog.lite.meta.length, full: catalog.full.meta.length, globals: catalog.globals.length })}\n`, () => process.exit(0));
