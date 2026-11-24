/**
 * Coverage of the contract by the recorded baseline.
 *
 *   tsx src/coverage.ts            report, write coverage.json, exit 1 if coverage dropped (ratchet)
 *   tsx src/coverage.ts --strict   additionally exit 1 on any uncovered item (the later-phase 100 % gate)
 *
 * Covered means: an HTTP operation of contract/openapi.json was called in a
 * baseline recording (method + path template), a WS message type of
 * contract/ws-messages.schema.json was sent (client → server) or received
 * (server → client), an MCP tool of contract/mcp-tools.json was called by the
 * `mcp-tools` scenario (test name `mcp:<tool>`), or a scenario's `covers` names it.
 *
 * Phase 0 gate (plan section 6): coverage may only grow. Every item listed as
 * covered in the committed coverage.json must still be covered; otherwise the
 * file is left unchanged and the command exits 1.
 */
import { existsSync, readdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';

const HERE = resolve(import.meta.dirname, '..');
const CONTRACT = resolve(HERE, '../contract');
const HTTP_METHODS = /^(get|put|post|patch|delete|head|options)$/i;

type Json = Record<string, unknown>;

export interface Observed { http: Array<{ method: string; path: string }>; wsOut: Set<string>; wsIn: Set<string>; covers: Set<string> }

interface Recording {
  http?: Array<{ method: string; path: string }>;
  ws?: Array<{ frames: Array<{ dir: string; data: unknown }> }>;
  tests?: Array<{ name: string }>;
}

export function observedFrom(dir: string, covers: string[] = []): Observed {
  const out: Observed = { http: [], wsOut: new Set(), wsIn: new Set(), covers: new Set(covers) };
  if (!existsSync(dir)) return out;
  for (const f of readdirSync(dir).filter((x) => x.endsWith('.json') && x !== 'index.json')) {
    const rec = JSON.parse(readFileSync(join(dir, f), 'utf8')) as Recording;
    for (const p of rec.http ?? []) out.http.push({ method: p.method, path: p.path.split('?')[0] });
    for (const s of rec.ws ?? []) {
      for (const fr of s.frames) {
        const t = (fr.data as { type?: unknown } | null)?.type;
        if (typeof t !== 'string') continue;
        if (fr.dir === 'out') out.wsOut.add(t);
        else if (fr.dir === 'in') out.wsIn.add(t);
      }
    }
    for (const t of rec.tests ?? []) if (t.name.startsWith('mcp:')) out.covers.add(t.name);
  }
  return out;
}

/** OpenAPI path template → regex over recorded paths (with or without the /api prefix; ids are normalised labels). */
const templateRe = (template: string) => new RegExp(`^(/api)?${template.replace(/[.*+?^$()|[\]\\]/g, '\\$&').replace(/\\?\{[^}]+\\?\}/g, '[^/]+').replace(/:[A-Za-z_]\w*/g, '[^/]+')}/?$`);

export function httpOperations(openapi: Json): string[] {
  return Object.entries((openapi.paths ?? {}) as Record<string, Json>)
    .flatMap(([template, item]) => Object.keys(item).filter((m) => HTTP_METHODS.test(m)).map((m) => `${m.toUpperCase()} ${template}`));
}

export function uncoveredHttp(openapi: Json, obs: Observed): string[] {
  return httpOperations(openapi).filter((op) => {
    const [method, template] = op.split(' ');
    const re = templateRe(template);
    return !(obs.covers.has(op) || obs.http.some((h) => h.method === method && re.test(decodeURI(h.path))));
  });
}

/** Message type names by direction, from the `x-messages` catalogue of contract/ws-messages.schema.json. */
export function wsCatalogue(schema: Json): { clientToServer: string[]; serverToClient: string[] } {
  const x = (schema['x-messages'] ?? {}) as Record<string, Json | undefined>;
  return { clientToServer: Object.keys(x.clientToServer ?? {}).sort(), serverToClient: Object.keys(x.serverToClient ?? {}).sort() };
}

export function mcpToolNames(doc: unknown): string[] {
  if (Array.isArray(doc)) return doc.map((t) => String((t as Json).name ?? '')).filter(Boolean);
  const tools = (doc as Json | null)?.tools;
  if (Array.isArray(tools)) return mcpToolNames(tools);
  // contract/mcp-tools.json: `groups` maps each tool group to its tool names.
  const groups = (doc as Json | null)?.groups as Record<string, string[]> | undefined;
  return groups ? Object.values(groups).flat().sort() : [];
}

export interface Section { total: number; covered: number; uncovered: string[]; coveredItems: string[] }
export type Coverage = Record<'http' | 'wsClientToServer' | 'wsServerToClient' | 'mcp', Section>;

const section = (all: string[], missing: string[]): Section => {
  const miss = new Set(missing);
  return { total: all.length, covered: all.length - miss.size, uncovered: [...miss].sort(), coveredItems: all.filter((x) => !miss.has(x)).sort() };
};

export function computeCoverage(openapi: Json, ws: Json, mcp: unknown, obs: Observed): Coverage {
  const { clientToServer, serverToClient } = wsCatalogue(ws);
  const tools = mcpToolNames(mcp);
  return {
    http: section(httpOperations(openapi), uncoveredHttp(openapi, obs)),
    wsClientToServer: section(clientToServer, clientToServer.filter((t) => !obs.wsOut.has(t) && !obs.covers.has(`ws:${t}`))),
    wsServerToClient: section(serverToClient, serverToClient.filter((t) => !obs.wsIn.has(t) && !obs.covers.has(`ws:${t}`))),
    mcp: section(tools, tools.filter((n) => !obs.covers.has(`mcp:${n}`))),
  };
}

/** Items covered in `previous` that `current` no longer covers: the ratchet. */
export function regressions(previous: Partial<Coverage>, current: Coverage): string[] {
  return (Object.keys(current) as Array<keyof Coverage>).flatMap((k) => {
    const now = new Set(current[k].coveredItems);
    return (previous[k]?.coveredItems ?? []).filter((x) => !now.has(x)).map((x) => `${k}: ${x}`);
  });
}

async function main(): Promise<number> {
  const strict = process.argv.includes('--strict');
  const { SCENARIOS } = await import('./scenarios.ts');
  const baseline = join(HERE, 'baseline');
  if (!existsSync(join(baseline, 'index.json'))) throw new Error('no baseline recorded; run `npm run baseline` first');
  const obs = observedFrom(baseline, SCENARIOS.flatMap((s) => s.covers ?? []));
  const read = (name: string): Json => {
    const p = join(CONTRACT, name);
    if (!existsSync(p)) throw new Error(`contract file ${p} is missing; run \`npm run contract:capture\` in the repository root`);
    return JSON.parse(readFileSync(p, 'utf8')) as Json;
  };
  const cov = computeCoverage(read('openapi.json'), read('ws-messages.schema.json'), read('mcp-tools.json'), obs);
  for (const [k, s] of Object.entries(cov)) console.log(`- ${k}: ${s.covered}/${s.total} covered (${((100 * s.covered) / (s.total || 1)).toFixed(1)} %)`);

  const file = join(HERE, 'coverage.json');
  const lost = existsSync(file) ? regressions(JSON.parse(readFileSync(file, 'utf8')) as Partial<Coverage>, cov) : [];
  if (lost.length) {
    console.error(`\nCoverage dropped below the committed coverage.json (left unchanged):\n${lost.map((l) => `  ${l}`).join('\n')}`);
    return 1;
  }
  writeFileSync(file, `${JSON.stringify(cov, null, 1)}\n`);
  console.log(`\nWrote ${file}`);
  const uncovered = Object.values(cov).reduce((n, s) => n + s.uncovered.length, 0);
  if (strict && uncovered) {
    console.error(`--strict: ${uncovered} contract item(s) uncovered`);
    return 1;
  }
  return 0;
}

if (import.meta.main) {
  main().then((c) => process.exit(c), (err) => {
    console.error((err as Error).message);
    process.exit(1);
  });
}
