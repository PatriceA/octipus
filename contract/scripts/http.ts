/**
 * contract/openapi.json — every HTTP route the Node backend mounts.
 *
 * Read off the live route table of `createServer()` (src/api/server.ts), not
 * off the source text: the same table the router compiles, with the TypeBox
 * schemas each route validates against. TypeBox schemas are JSON Schema
 * already; the only non-JSON kind in use is the upload field `t.File()`,
 * mapped to `{ type: string, format: binary }`.
 *
 * Authentication is decided the way the auth guard decides it
 * (src/api/middleware/auth-guard.ts), on a sample path with every parameter
 * filled. Admin and capability checks live inside handlers or scoped hooks, so
 * those are read off the function source: a heuristic, flagged as such.
 */
import { applyContractEnv, report, writeStable } from './lib';

applyContractEnv();

const { Kind, OptionalKind } = await import('@sinclair/typebox');
const { createServer } = await import('@/api/server');
const { isPublicPath, isPublicRoute } = await import('@/api/middleware/auth-guard');
const { moduleOfPath } = await import('@/core/modules/registry');
const { PROTOCOL_VERSION } = await import('@/core/gateway/protocol');

type Json = Record<string, unknown>;
interface RouteDef {
  method: string;
  path: string;
  handler: (...args: unknown[]) => unknown;
  options?: { body?: Json; params?: Json; query?: Json; detail?: Json; type?: string; parse?: unknown };
}
interface Scoped { fn: (...args: unknown[]) => unknown; prefixes: string[] }

const app = createServer() as unknown as {
  routes: RouteDef[];
  hooks: { before: Scoped[] };
};

let fileFields = 0;
/** TypeBox schema → plain JSON Schema (string keys only; symbols dropped). */
function toJsonSchema(schema: unknown): unknown {
  if (Array.isArray(schema)) return schema.map(toJsonSchema);
  if (!schema || typeof schema !== 'object') return schema;
  const s = schema as Record<string | symbol, unknown>;
  if (s[Kind] === 'OctipusFile') {
    fileFields++;
    return { type: 'string', format: 'binary' };
  }
  const out: Json = {};
  for (const key of Object.keys(s)) out[key] = toJsonSchema(s[key]);
  return out;
}

function containsFile(schema: unknown): boolean {
  if (!schema || typeof schema !== 'object') return false;
  if ((schema as Record<symbol, unknown>)[Kind] === 'OctipusFile') return true;
  return Object.values(schema).some(containsFile);
}

const SAMPLE = 'a'.repeat(32);
function samplePath(path: string): string {
  return path.split('/').map((seg) => (seg.startsWith(':') || seg === '*' ? SAMPLE : seg)).join('/');
}

function authOf(method: string, path: string): 'public' | 'session' | 'unguarded' {
  const p = samplePath(path);
  if (!p.startsWith('/api/') && !p.startsWith('/v1/')) return 'unguarded';
  return isPublicPath(p) || isPublicRoute(method, p) ? 'public' : 'session';
}

function inScope(prefixes: string[], pathname: string): boolean {
  return prefixes.some((p) => pathname === p || pathname.startsWith(`${p}/`));
}

/** Scoped (non-global) before-hooks covering this route, as source text. */
function scopedHookSource(path: string): string {
  const p = samplePath(path);
  return app.hooks.before
    .filter((h) => h.prefixes.every((x) => x !== '' && x !== '/') && inScope(h.prefixes, p))
    .map((h) => h.fn.toString())
    .join('\n');
}

// A refusal, not a branch: the shared guard helpers, or a single negation of
// isAdmin (`!isAdmin(p)`, `!user?.isAdmin`). `!!user.isAdmin` (a boolean
// passed on) and `user.isAdmin && …` (a wider listing) are not refusals.
const ADMIN_RE = /\b(?:adminDenied|pluginAdminDenied|requireAdmin|requireAdminGuard)\(|(?<!!)!\s*(?:isAdmin\(|[\w.?]*\.isAdmin\b)/;
const CAPABILITY_RE = /capabilityRefused\(\s*\w+\s*,\s*['"](\w+)['"]/g;

function openApiPath(path: string): { path: string; names: string[] } {
  const names: string[] = [];
  const out = path.split('/').map((seg) => {
    if (seg.startsWith(':')) { names.push(seg.slice(1)); return `{${seg.slice(1)}}`; }
    if (seg === '*') { names.push('*'); return '{*}'; }
    return seg;
  }).join('/');
  return { path: out, names };
}

function objectParams(schema: Json | undefined, where: 'path' | 'query'): Json[] {
  if (!schema) return [];
  const json = toJsonSchema(schema) as Json;
  const props = (json.properties ?? {}) as Record<string, Json>;
  const required = new Set((json.required as string[] | undefined) ?? []);
  return Object.keys(props).sort().map((name) => ({
    in: where,
    name,
    required: where === 'path' ? true : required.has(name),
    schema: props[name],
  }));
}

const ERROR_BODY = { type: 'object', properties: { error: { type: 'string' } }, required: ['error'] };
const paths: Record<string, Json> = {};
const counts = { operations: 0, validated: 0, unvalidated: 0, public: 0, session: 0, unguarded: 0, adminHeuristic: 0 };

for (const route of app.routes) {
  const opts = route.options ?? {};
  const { path, names } = openApiPath(route.path);
  const auth = authOf(route.method, route.path);
  counts[auth]++;
  const validated = Boolean(opts.body || opts.params || opts.query);
  counts[validated ? 'validated' : 'unvalidated']++;

  const declaredPath = objectParams(opts.params, 'path');
  const declaredNames = new Set(declaredPath.map((p) => p.name));
  const parameters = [
    ...declaredPath,
    ...names.filter((n) => !declaredNames.has(n)).map((name) => ({
      in: 'path', name, required: true, schema: { type: 'string' }, 'x-unvalidated': true,
    })),
    ...objectParams(opts.query, 'query'),
  ];

  const source = `${route.handler.toString()}\n${scopedHookSource(route.path)}`;
  const admin = ADMIN_RE.test(source);
  if (admin) counts.adminHeuristic++;
  const capabilities = [...new Set([...source.matchAll(CAPABILITY_RE)].map((m) => m[1]))].sort();
  const module = moduleOfPath(samplePath(route.path));

  const responses: Json = {
    default: { description: 'Response body not declared by the route; the conformance baseline records it.' },
  };
  if (validated) responses['422'] = { description: 'Validation failed', content: { 'application/json': { schema: { ...ERROR_BODY, properties: { error: { const: 'Invalid request data' } } } } } };
  if (auth === 'session') responses['401'] = { description: 'Authentication required', content: { 'application/json': { schema: ERROR_BODY } } };
  if (admin) responses['403'] = { description: 'Admin access required (heuristic, see x-admin-check)', content: { 'application/json': { schema: ERROR_BODY } } };
  if (module) responses['404'] = { description: `Module "${module}" is off`, content: { 'application/json': { schema: ERROR_BODY } } };

  const op: Json = {
    operationId: `${route.method.toLowerCase()} ${route.path}`,
    tags: (opts.detail?.tags as string[] | undefined) ?? [route.path.split('/')[route.path.startsWith('/api/') || route.path.startsWith('/v1/') ? 2 : 1] || 'root'],
    summary: opts.detail?.summary,
    description: opts.detail?.description,
    parameters: parameters.length ? parameters : undefined,
    responses,
    security: auth === 'session' ? [{ sessionCookie: [] }, { bearerToken: [] }] : [],
    'x-auth': auth,
    'x-admin-check': admin || undefined,
    'x-capabilities': capabilities.length ? capabilities : undefined,
    'x-module': module,
    'x-unvalidated': validated ? undefined : true,
    'x-custom-body-parser': opts.parse ? true : undefined,
  };
  if (opts.body) {
    const mediaType = containsFile(opts.body) ? 'multipart/form-data' : opts.type === 'text' ? 'text/plain' : 'application/json';
    // `body: t.Optional(…)` lets Elysia accept a request without a body.
    const required = (opts.body as Record<symbol, unknown>)[OptionalKind] !== 'Optional';
    op.requestBody = { required, content: { [mediaType]: { schema: toJsonSchema(opts.body) } } };
  } else if (opts.type === 'text' || opts.parse) {
    op.requestBody = { required: false, content: { '*/*': { schema: {} } }, 'x-unvalidated': true };
  }
  (paths[path] ??= {})[route.method.toLowerCase()] = op;
  counts.operations++;
}

writeStable('openapi.json', {
  openapi: '3.1.0',
  info: {
    title: 'Octipus backend HTTP API (captured from the Node/TS backend)',
    version: PROTOCOL_VERSION,
    description: 'Generated by contract/scripts/http.ts from the live route table of createServer(). Do not edit by hand.',
  },
  servers: [{ url: 'http://localhost:3005' }],
  components: {
    securitySchemes: {
      sessionCookie: { type: 'apiKey', in: 'cookie', name: 'session_token' },
      bearerToken: { type: 'http', scheme: 'bearer', description: 'Session token or octi_ API token' },
    },
  },
  paths,
});

report('openapi', { ...counts, paths: Object.keys(paths).length, fileFields });
process.exit(0);
