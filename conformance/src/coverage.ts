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
 *
 * Native-group gate: every group listed in the native registry
 * (rust/crates/octipus-api/native-routes.json, generated from the Rust route
 * table; override with CONFORMANCE_NATIVE_ROUTES=<file>) must be fully
 * covered, otherwise the command exits 1. A group is an OpenAPI tag (its HTTP
 * operations), `ws` (every WS message type) or `mcp:*` / `mcp:<group>` (the MCP
 * tools of contract/mcp-tools.json, all or one group). `mcp` alone is the
 * OpenAPI tag of /api/mcp/*. `<tag>:<path>` (path starting with `/`) is the
 * part of a tag at or below that path, for a single sub-feature of a large tag
 * (`admin:/api/admin/audit`). Every native route that is a contract operation
 * must carry one of its tags (or a sub-group of one, containing the route's
 * operation) as group; routes outside the contract may carry no group or a
 * non-tag group (`ws`, `mcp:*`).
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

/**
 * OpenAPI path template → regex over recorded paths (with or without the /api prefix; ids are normalised labels).
 * `{*}` (Elysia's `/*`) matches one or more segments.
 */
export const templateRe = (template: string) => new RegExp(`^(/api)?${template.replace(/[.*+?^$()|[\]\\]/g, '\\$&').replace(/\{\\\*\}/g, '.+').replace(/\\?\{[^}]+\\?\}/g, '[^/]+').replace(/:[A-Za-z_]\w*/g, '[^/]+')}/?$`);

export function httpOperations(openapi: Json): string[] {
  return Object.entries((openapi.paths ?? {}) as Record<string, Json>)
    .flatMap(([template, item]) => Object.keys(item).filter((m) => HTTP_METHODS.test(m)).map((m) => `${m.toUpperCase()} ${template}`));
}

/** `decodeURI`, or the raw path when a recorded request carried a malformed escape (sent on purpose to probe it). */
function safeDecode(path: string): string {
  try {
    return decodeURI(path);
  } catch {
    return path;
  }
}

export function uncoveredHttp(openapi: Json, obs: Observed): string[] {
  return httpOperations(openapi).filter((op) => {
    const [method, template] = op.split(' ');
    const re = templateRe(template);
    return !(obs.covers.has(op) || obs.http.some((h) => h.method === method && re.test(safeDecode(h.path))));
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

/** HTTP operations (`METHOD /template`) per OpenAPI tag. */
export function httpOpsByTag(openapi: Json): Map<string, string[]> {
  const out = new Map<string, string[]>();
  for (const [template, item] of Object.entries((openapi.paths ?? {}) as Record<string, Record<string, Json>>)) {
    for (const [m, op] of Object.entries(item)) {
      if (!HTTP_METHODS.test(m)) continue;
      for (const tag of (op?.tags ?? []) as string[]) out.set(tag, [...(out.get(tag) ?? []), `${m.toUpperCase()} ${template}`]);
    }
  }
  return out;
}

/** Per-tag HTTP coverage, written to coverage.json as `groups`. */
export function groupCoverage(openapi: Json, cov: Coverage): Record<string, { total: number; covered: number }> {
  const covered = new Set(cov.http.coveredItems);
  return Object.fromEntries([...httpOpsByTag(openapi)].sort(([a], [b]) => a.localeCompare(b))
    .map(([tag, ops]) => [tag, { total: ops.length, covered: ops.filter((o) => covered.has(o)).length }]));
}

/** `METHOD /template` with parameter names erased (`{id}`, `{x}` and axum `:id` all become `{}`). */
const opShape = (op: string) => op.replace(/\{\*[^}]*\}/g, '{*}').replace(/\{[^*}][^}]*\}|\{\}|:[A-Za-z_]\w*/g, '{}').replace(/(.)\/$/, '$1');

/**
 * Whether a request could match both shapes (same method; segments equal or either one `{}`;
 * a trailing `{*}` takes one or more segments). Native routes take any request they match,
 * so a parameter route captures literal contract operations and vice versa.
 */
const shapesOverlap = (a: string, b: string): boolean => {
  const [am, ap] = a.split(' ', 2);
  const [bm, bp] = b.split(' ', 2);
  if (am !== bm) return false;
  const x = ap.split('/');
  const y = bp.split('/');
  const [tx, ty] = [x.at(-1) === '{*}', y.at(-1) === '{*}'];
  if (tx === ty ? !tx && x.length !== y.length : (tx ? y.length < x.length : x.length < y.length)) return false;
  const n = Math.min(x.length, y.length) - (tx || ty ? 1 : 0);
  for (let i = 0; i < n; i++) if (x[i] !== y[i] && x[i] !== '{}' && y[i] !== '{}') return false;
  return true;
};

/**
 * Whether a static-first router (Elysia in Node, matchit in Rust) sends every request both
 * shapes match to the operation they were written for: at the first differing segment one
 * side is a literal and the other a parameter, so the literal side wins the shared requests.
 * `routeIsOp` tells whether the route is itself a contract operation of its own tag and
 * `opMounted` whether the captured operation has its own native route.
 */
const staticFirstSplit = (route: string, op: string, routeIsOp: boolean, opMounted: boolean): boolean => {
  const x = route.split(' ', 2)[1].split('/');
  const y = op.split(' ', 2)[1].split('/');
  if (x.length !== y.length || x.includes('{*}') || y.includes('{*}')) return false;
  const i = x.findIndex((seg, k) => seg !== y[k]);
  if (i < 0) return false;
  // Literal op segment: the op's own route takes the shared requests, if it is mounted.
  if (x[i] === '{}' && y[i] !== '{}') return opMounted;
  // Literal route segment: Node's router gives the shared requests to this route's operation too.
  return x[i] !== '{}' && y[i] === '{}' && routeIsOp;
};

export interface NativeRegistry { groups: string[]; routes: Array<{ method: string; path: string; group: string | null }> }

/** `<tag>:<path>` → `[tag, path]`; `null` for a whole tag, `ws` or an `mcp:` group. */
const subGroup = (g: string): [string, string] | null => {
  const i = g.indexOf(':/');
  return i > 0 ? [g.slice(0, i), g.slice(i + 1)] : null;
};

/** Whether `op` (`METHOD /template`) is at or below `path`. */
const under = (op: string, path: string) => {
  const template = op.slice(op.indexOf(' ') + 1);
  return template === path || template.startsWith(`${path}/`);
};

/** Why the native registry fails the gate: unknown groups, routes outside their group, uncovered items of native groups. */
export function nativeGateFailures(openapi: Json, mcp: unknown, cov: Coverage, reg: NativeRegistry): string[] {
  const byTag = httpOpsByTag(openapi);
  const opTags = new Map<string, string[]>();
  // Keyed by shape so a route cannot dodge its tag by renaming a path parameter.
  const opName = new Map<string, string>();
  for (const [tag, ops] of byTag) for (const op of ops) {
    opTags.set(opShape(op), [...(opTags.get(opShape(op)) ?? []), tag]);
    opName.set(opShape(op), op);
  }
  const mcpGroups = ((mcp as Json | null)?.groups ?? {}) as Record<string, string[]>;
  const uncovered = (section: Section, items: string[]) => items.filter((x) => section.uncovered.includes(x));
  const failures: string[] = [];
  for (const g of reg.groups) {
    const special = g === 'ws' || g === 'mcp:*' || (g.startsWith('mcp:') && Object.hasOwn(mcpGroups, g.slice(4)));
    if (special && byTag.has(g)) {
      failures.push(`${g}: ambiguous, both an OpenAPI tag and a ws/mcp group`);
      continue;
    }
    let missing: string[];
    const sub = subGroup(g);
    if (sub) {
      const ops = (byTag.get(sub[0]) ?? []).filter((op) => under(op, sub[1]));
      if (!ops.length) {
        failures.push(`${g}: no operation of tag ${sub[0]} at or below ${sub[1]}`);
        continue;
      }
      missing = uncovered(cov.http, ops);
    } else if (g === 'ws') missing = [...cov.wsClientToServer.uncovered, ...cov.wsServerToClient.uncovered].map((t) => `ws:${t}`);
    else if (g === 'mcp:*') missing = cov.mcp.uncovered.map((t) => `mcp:${t}`);
    else if (special) missing = uncovered(cov.mcp, mcpGroups[g.slice(4)]).map((t) => `mcp:${t}`);
    else if (byTag.has(g)) missing = uncovered(cov.http, byTag.get(g) ?? []);
    else {
      failures.push(`${g}: not an OpenAPI tag, ws, mcp:* or mcp:<group> of the contract`);
      continue;
    }
    failures.push(...missing.map((m) => `${g}: uncovered ${m}`));
  }
  const listed = new Set(reg.groups);
  const mounted = new Set(reg.routes.map((r) => opShape(`${r.method.toUpperCase()} ${r.path}`)));
  for (const r of reg.routes) {
    const op = `${r.method.toUpperCase()} ${r.path}`;
    const shape = opShape(op);
    const g = r.group ?? 'null';
    // A contract catch-all (`{*}`) served under its own tag is attributable: it is that operation.
    const ownCatchAll = r.group !== null && opName.get(shape) === `${r.method.toUpperCase()} ${r.path}` && (opTags.get(shape) ?? []).includes(r.group);
    if (/\{\*|\*/.test(r.path) && !ownCatchAll) failures.push(`${g}: native route ${op} is a wildcard; it could serve contract operations the gate cannot attribute`);
    if (r.group !== null && !listed.has(r.group)) failures.push(`${g}: native route ${op} carries a group missing from the registry groups`);
    // Both directions: GET /notes/export steals GET /notes/{id}, GET /{x}/{y} steals GET /notes/export.
    const hits = [...opTags].filter(([s]) => shapesOverlap(shape, s));
    const sub = r.group === null ? null : subGroup(r.group);
    for (const [s, tags] of hits) {
      if (r.group !== null && tags.includes(r.group)) continue;
      if (s !== shape && staticFirstSplit(shape, s, r.group !== null && (opTags.get(shape) ?? []).includes(r.group), mounted.has(s))) continue;
      if (sub && tags.includes(sub[0]) && under(opName.get(s) ?? '', sub[1])) continue;
      const what = s === shape ? 'is not an operation of this tag' : `captures contract operation ${opName.get(s)} outside this tag`;
      failures.push(`${g}: native route ${op} ${what} (contract tags: ${tags.join(', ')})`);
    }
    if (!hits.length && r.group !== null && (byTag.has(r.group) || sub)) failures.push(`${g}: native route ${op} is not an operation of this tag`);
  }
  return failures;
}

async function main(): Promise<number> {
  const strict = process.argv.includes('--strict');
  const { SCENARIOS } = await import('./scenarios.ts');
  const baseline = join(HERE, 'baseline');
  if (!existsSync(join(baseline, 'index.json'))) throw new Error('no baseline recorded; run `npm run baseline` first');
  if (!readdirSync(baseline).some((x) => x.endsWith('.json') && x !== 'index.json')) throw new Error(`baseline ${baseline} has no recordings`);
  const obs = observedFrom(baseline, SCENARIOS.flatMap((s) => s.covers ?? []));
  const read = (name: string): Json => {
    const p = join(CONTRACT, name);
    if (!existsSync(p)) throw new Error(`contract file ${p} is missing; run \`npm run contract:capture\` in the repository root`);
    return JSON.parse(readFileSync(p, 'utf8')) as Json;
  };
  const openapi = read('openapi.json');
  const mcp = read('mcp-tools.json');
  const cov = computeCoverage(openapi, read('ws-messages.schema.json'), mcp, obs);
  // Fail closed: an empty contract section would make every gate pass vacuously.
  const empty = Object.entries(cov).filter(([, s]) => s.total === 0).map(([k]) => k);
  if (empty.length) throw new Error(`contract has no items for: ${empty.join(', ')}; recapture with \`npm run contract:capture\``);
  for (const [k, s] of Object.entries(cov)) console.log(`- ${k}: ${s.covered}/${s.total} covered (${((100 * s.covered) / (s.total || 1)).toFixed(1)} %)`);

  const file = join(HERE, 'coverage.json');
  if (!existsSync(file)) throw new Error(`${file} is missing; the ratchet needs the committed report (start a new one with \`{}\`)`);
  const lost = regressions(JSON.parse(readFileSync(file, 'utf8')) as Partial<Coverage>, cov);
  if (lost.length) {
    console.error(`\nCoverage dropped below the committed coverage.json (left unchanged):\n${lost.map((l) => `  ${l}`).join('\n')}`);
    return 1;
  }
  writeFileSync(file, `${JSON.stringify({ ...cov, groups: groupCoverage(openapi, cov) }, null, 1)}\n`);
  console.log(`\nWrote ${file}`);

  const regFile = process.env.CONFORMANCE_NATIVE_ROUTES ?? resolve(HERE, '../rust/crates/octipus-api/native-routes.json');
  const reg = JSON.parse(readFileSync(regFile, 'utf8')) as NativeRegistry;
  const failed = nativeGateFailures(openapi, mcp, cov, reg);
  console.log(`Native groups (${regFile}): ${reg.groups.join(', ') || 'none'}`);
  if (failed.length) {
    console.error(`Native-group gate failed:\n${failed.map((f) => `  ${f}`).join('\n')}`);
    return 1;
  }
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
