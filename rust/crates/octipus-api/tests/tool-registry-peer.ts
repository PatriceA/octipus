/**
 * Records `src/routes/tool_registry.json`: Node's tool registry as the
 * `/api/tools*` and `/api/roles` routes read it (src/api/routes/tools.ts,
 * roles.ts): every registered manifest in registration order with its
 * handlers (`getToolHandlers`), which manifests override
 * `checkAvailability`, the module that owns each tool (`MODULES`), and the
 * path suffix of Playwright's Chromium under the browsers directory.
 *
 * Built in process as `src/index.ts` does (`registerBuiltinTools`), under
 * the conformance recording's environment, no database. Run from the
 * repository root:
 *
 *   env -i PATH="$PATH" HOME="$HOME" ENV_FILE=/dev/null NODE_ENV=production \
 *     LOG_LEVEL=error STORAGE_MODE=external TZ=UTC \
 *     DATABASE_URL=postgres://x:y@127.0.0.1:1/z DATA_DIR=<empty dir> \
 *     WORKSPACE_PATH=<empty dir> MASTER_KEY=<64 hex> JWT_SECRET=<64 chars> \
 *     SESSION_SECRET=<64 chars> BOOTSTRAP_PROVIDER=custom-openai \
 *     BOOTSTRAP_MODEL=fake-model \
 *     node_modules/.bin/tsx --tsconfig tsconfig.json \
 *       --import ./scripts/md-loader.mjs \
 *       rust/crates/octipus-api/tests/tool-registry-peer.ts
 *
 * Re-record only when Node's side changes. Deleted with src/ in phase 6 (the
 * registry snapshot stays).
 */
import { writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { join, relative, resolve } from 'node:path';

const HERE = import.meta.dirname;
const REPO = resolve(HERE, '../../../..');
const src = (p: string) => import(join(REPO, 'src', p));

const { registerBuiltinTools } = await src('tools/index.ts');
await registerBuiltinTools();
const { getToolRegistry } = await src('tools/registry.ts');
const { BaseTool } = await src('tools/base-tool.ts');
const { MODULES } = await src('modules/index.ts');

interface Handler { name: string; description: string; parameters: unknown }

const registry = getToolRegistry();
const manifests = registry.getAll().map((tool: { id: string; getManifest(): unknown; getToolHandlers(): Handler[]; checkAvailability: unknown }) => ({
  manifest: tool.getManifest(),
  initialized: registry.isInitialized(tool.id),
  // `getAllToolHandlers` order; `toolId` is the manifest id.
  handlers: tool.getToolHandlers().map((h) => ({ name: h.name, description: h.description, parameters: h.parameters })),
  // The default (`BaseTool`) answers available; the rest are ported by id.
  checksAvailability: tool.checkAvailability !== BaseTool.prototype.checkAvailability,
}));

const pw = createRequire(join(REPO, 'package.json'))('playwright') as { chromium: { executablePath(): string } };
const exe = pw.chromium.executablePath();
const browsers = process.env.PLAYWRIGHT_BROWSERS_PATH || join(process.env.HOME ?? '', '.cache/ms-playwright');

writeFileSync(
  join(HERE, '../src/routes/tool_registry.json'),
  `${JSON.stringify({
    note: 'Recorded from Node by tests/tool-registry-peer.ts; see its header.',
    chromium: relative(browsers, exe),
    modules: (MODULES as Array<{ id: string; dependsOn: string[]; tools: string[] }>).map((m) => ({ id: m.id, dependsOn: m.dependsOn, tools: m.tools })),
    manifests,
  }, null, 1)}\n`,
);
console.log(`recorded ${manifests.length} manifests`);
