/**
 * Stub drift check (plan §6 layer 2): the `/api/**` stubs in tests/web/fixtures/api-stubs.ts are recorded
 * contract examples. Each stub's GET answer is compared with the real backend's answer for the same path on
 * a fresh, seeded stack: status and JSON shape (keys and value types, recursively; array elements by their
 * first item). Stubs whose pattern holds a path wildcard need ids the fresh database does not have; they are
 * listed as not checkable. Report only — web/ and the stubs are not edited here.
 */

export type Shape = string | { [key: string]: Shape } | [Shape] | [];

export function shapeOf(value: unknown): Shape {
  if (value === null) return 'null';
  if (Array.isArray(value)) return value.length ? [shapeOf(value[0])] : [];
  if (typeof value === 'object') return Object.fromEntries(Object.entries(value as object).map(([k, v]) => [k, shapeOf(v)]));
  return typeof value;
}

/**
 * Differences that make the stub lie about the API: a field the stub sends that the API does not, or a field
 * both send with a different type. Fields only the API sends are not drift (stubs are minimal by design);
 * `null` on either side and empty arrays match anything, since a fresh database leaves most values empty.
 */
export function shapeDrift(stub: Shape, real: Shape, path = '$'): string[] {
  if (stub === 'null' || real === 'null') return [];
  if (Array.isArray(stub) && Array.isArray(real)) {
    return stub.length && real.length ? shapeDrift(stub[0] as Shape, real[0] as Shape, `${path}[0]`) : [];
  }
  const kind = (s: Shape) => (Array.isArray(s) ? 'array' : typeof s === 'object' ? 'object' : s);
  if (kind(stub) !== kind(real)) return [`${path}: stub ${kind(stub)}, API ${kind(real)}`];
  if (typeof stub !== 'object' || Array.isArray(stub)) return [];
  const realObj = real as Record<string, Shape>;
  return Object.entries(stub).flatMap(([k, v]) =>
    k in realObj ? shapeDrift(v, realObj[k], `${path}.${k}`) : [`${path}.${k}: only in the stub`]);
}

export interface StubCheck {
  stub: string;
  pattern: string;
  path: string | null;
  verdict: 'match' | 'drift' | 'not checkable';
  detail: string;
}

type Handler = (route: unknown) => unknown;

/** Concrete API path of a stub pattern, or null when it needs an id or matches a whole subtree. */
export function concretePath(pattern: string): string | null {
  const path = pattern.replace(/^\*\*/, '').replace(/\*\*$/, '').replace(/\/$/, '');
  return path.startsWith('/api/') && !path.includes('*') ? path : null;
}

/** Install every exported `stub*` function on a recording page and return its route registrations. */
async function registrations(stubs: Record<string, unknown>): Promise<Array<{ stub: string; pattern: string; handler: Handler }>> {
  const out: Array<{ stub: string; pattern: string; handler: Handler }> = [];
  for (const [name, fn] of Object.entries(stubs)) {
    if (!name.startsWith('stub') || name === 'stubAllDefaults' || typeof fn !== 'function') continue;
    const page = { route: async (pattern: unknown, handler: Handler) => { out.push({ stub: name, pattern: String(pattern), handler }); } };
    await (fn as (p: unknown) => Promise<void>)(page);
  }
  // stubAllDefaults' own inline routes (the rest are the stub functions above).
  const page = { route: async (pattern: unknown, handler: Handler) => {
    if (!out.some((r) => r.pattern === String(pattern))) out.push({ stub: 'stubAllDefaults', pattern: String(pattern), handler });
  } };
  await (stubs.stubAllDefaults as (p: unknown) => Promise<void>)(page);
  return out;
}

/** What the stub answers to a GET of `url`. */
async function stubAnswer(handler: Handler, url: string): Promise<{ status: number; body: unknown }> {
  let answer: { status: number; body: unknown } | undefined;
  await handler({
    request: () => ({ method: () => 'GET', url: () => url, postDataJSON: () => null, postData: () => null, headers: () => ({}) }),
    fulfill: async (o: { status?: number; body?: string; json?: unknown }) => {
      answer = { status: o.status ?? 200, body: o.json ?? (o.body ? JSON.parse(o.body) : null) };
    },
    continue: async () => {},
    fallback: async () => {},
  });
  if (!answer) throw new Error('stub did not fulfil a GET');
  return answer;
}

/** Whether `path` is an instance of the OpenAPI path template `template` (`{x}` = one segment). */
export function matchesTemplate(template: string, path: string): boolean {
  const t = template.split('/');
  const p = path.split('/');
  return t.length === p.length && t.every((seg, i) => /^\{[^}]+\}$/.test(seg) || seg === p[i]);
}

/**
 * `contractPaths` maps each contract/openapi.json path to its methods. A stubbed path the contract does not
 * have at all is drift (the stub serves a route the API lacks); one without GET is a write-only route the stub
 * answers for every method, so its GET answer says nothing.
 */
export async function checkStubs(origin: string, token: string, stubs: Record<string, unknown>, contractPaths: Record<string, object>): Promise<StubCheck[]> {
  const out: StubCheck[] = [];
  for (const { stub, pattern, handler } of await registrations(stubs)) {
    const path = concretePath(pattern);
    if (!path) {
      out.push({ stub, pattern, path, verdict: 'not checkable', detail: 'pattern needs an id or matches a subtree' });
      continue;
    }
    const methods = contractPaths[path];
    if (!methods) {
      const template = Object.keys(contractPaths).find((t) => matchesTemplate(t, path));
      out.push(template
        ? { stub, pattern, path, verdict: 'not checkable', detail: `fixture id in ${template}` }
        : { stub, pattern, path, verdict: 'drift', detail: 'route not in contract/openapi.json' });
      continue;
    }
    if (!('get' in methods)) {
      out.push({ stub, pattern, path, verdict: 'not checkable', detail: `no GET in the contract (${Object.keys(methods).join(', ').toUpperCase()})` });
      continue;
    }
    let expected: { status: number; body: unknown };
    try { expected = await stubAnswer(handler, `${origin}${path}`); } catch (err) {
      out.push({ stub, pattern, path, verdict: 'not checkable', detail: (err as Error).message });
      continue;
    }
    const res = await fetch(`${origin}${path}`, { headers: { Authorization: `Bearer ${token}` } });
    let real: unknown;
    try {
      real = await res.json();
    } catch {
      out.push({ stub, pattern, path, verdict: 'drift', detail: `API response is not valid JSON (status ${res.status})` });
      continue;
    }
    const problems = res.status === expected.status ? shapeDrift(shapeOf(expected.body), shapeOf(real)) : [`status: stub ${expected.status}, API ${res.status}`];
    out.push({ stub, pattern, path, verdict: problems.length ? 'drift' : 'match', detail: problems.join('; ') });
  }
  return out;
}

export function renderReport(checks: StubCheck[], backendLabel: string): string {
  const count = (v: StubCheck['verdict']) => checks.filter((c) => c.verdict === v).length;
  const cell = (s: string) => s.replace(/\\/g, '\\\\').replace(/\|/g, '\\|');
  return [
    '# Web E2E stub drift report',
    '',
    `Generated by \`npm run fullstack -- --drift\` (conformance/src/stub-drift.ts) against the ${backendLabel} backend on a fresh, seeded`,
    'database. Each GET stub in `tests/web/fixtures/api-stubs.ts` is compared with the real answer for the same path:',
    'status, then JSON shape. "Drift" means the stub serves a route missing from `contract/openapi.json`, answers with',
    'another status, or sends a field the API does not or with another type; fields only the API sends, `null` and empty',
    'arrays are not drift. Write-only routes and patterns with ids are not checkable. Report only: `web/` and the stubs',
    'are unchanged.',
    '',
    `Totals: ${checks.length} stub routes, ${count('match')} match, ${count('drift')} drift, ${count('not checkable')} not checkable.`,
    '',
    '| Stub | Pattern | Verdict | Detail |',
    '|---|---|---|---|',
    ...checks.map((c) => `| \`${c.stub}\` | \`${cell(c.pattern)}\` | ${c.verdict} | ${cell(c.detail)} |`),
    '',
  ].join('\n');
}
