/**
 * Regenerate every contract artifact: `npm run contract:capture`
 * (= `npx tsx contract/scripts/capture.ts`).
 *
 * Each step runs in its own process: the fixture step replaces the crypto
 * RNG, and the HTTP and MCP steps build whole servers, so none may leak into
 * another. Needs Docker for the database step. Pass step names to run a
 * subset: `npx tsx contract/scripts/capture.ts openapi ws`.
 */
import { spawnSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { applyContractEnv, CONTRACT_DIR, REPO_ROOT, writeStable, writeText } from './lib';

const STEPS: Record<string, string> = {
  openapi: 'http.ts',
  ws: 'ws.ts',
  mcp: 'mcp.ts',
  db: 'db.ts',
  fixtures: 'fixtures.ts',
  seeds: 'seeds.ts',
  settings: 'settings.ts',
  persona: 'persona.ts',
};

const wanted = process.argv.slice(2);
for (const name of wanted) if (!Object.hasOwn(STEPS, name)) throw new Error(`Unknown step "${name}"; steps: ${Object.keys(STEPS).join(', ')}`);
const steps = wanted.length ? wanted : Object.keys(STEPS);

// Steps inherit the pinned environment; NODE_OPTIONS and the like never reach them.
applyContractEnv();

const counts: Record<string, unknown> = {};
for (const step of steps) {
  const run = spawnSync('npx', ['tsx', '--import', './scripts/md-loader.mjs', join(CONTRACT_DIR, 'scripts', STEPS[step])], {
    cwd: REPO_ROOT,
    encoding: 'utf-8',
    maxBuffer: 64 * 1024 * 1024,
  });
  const line = run.stdout.split('\n').find((l) => l.startsWith('CONTRACT '));
  if (run.status !== 0 || !line) {
    process.stderr.write(run.stdout + run.stderr);
    throw new Error(`Contract step "${step}" failed (exit ${run.status})`);
  }
  counts[step] = JSON.parse(line.slice('CONTRACT '.length)).counts;
  console.log(`${step}: ${JSON.stringify(counts[step])}`);
}

type Counts = Record<string, Record<string, number | string>>;

/** The README count block, rendered from the counts of a full run so the two cannot drift. */
function countsBlock(c: Counts): string {
  const { openapi: h, ws, mcp, db, fixtures } = c;
  return [
    `- **HTTP:** ${h.operations} operations on ${h.paths} paths. ${h.validated} operations have a validator and ${h.unvalidated} are marked \`x-unvalidated: true\`. By auth: ${h.session} need a session, ${h.public} are public and ${h.unguarded} are outside the \`/api\`/\`/v1\` guard (\`x-auth: unguarded\`). ${h.adminHeuristic} operations carry the \`x-admin-check\` heuristic. ${h.fileFields} fields are file uploads.`,
    `- **WebSocket (\`/gateway\`):** ${ws.clientToServer} client→server message types, ${ws.serverToClient} server→client message types, ${ws.gatewayEventTypes} gateway event types and ${ws.defs} shared definitions, with ${ws.unrepresentable} types that could not be represented. **Federation (\`/federation\`):** ${ws.federationSchemas} exported schemas or schema maps.`,
    `- **MCP:** ${mcp.tools} tools in ${mcp.groups} groups (one group per \`mcp-server/src/tools/*.ts\` file). ${mcp.gated} tools are gated by a module or capability. The compact toolset exposes ${mcp.compact} tools.`,
    `- **Database:** ${db.migrationsInJournal} migrations in the journal. In \`public\`: tables ${db.tables}, views ${db.views}, indexes ${db.indexes}, functions ${db.functions} (the functions include pgvector's). Extensions: ${String(db.extensions).split(',').map((e) => `\`${e}\``).join(', ')}. Postgres ${db.postgres}.`,
    `- **Fixtures:** ${fixtures.files} files.`,
  ].join('\n');
}

// Counts of a full run, for the README and for diffing between captures.
if (!wanted.length) {
  writeStable('counts.json', counts);
  const readme = readFileSync(join(CONTRACT_DIR, 'README.md'), 'utf-8');
  const block = /(<!-- counts:start -->\n)[\s\S]*?(<!-- counts:end -->)/;
  if (!block.test(readme)) throw new Error('README.md has no <!-- counts:start --> … <!-- counts:end --> block');
  writeText('README.md', readme.replace(block, (_m, open: string, close: string) => `${open}${countsBlock(counts as Counts)}\n${close}`));
}
