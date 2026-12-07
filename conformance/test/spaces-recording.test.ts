import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { describe, it } from 'node:test';
import { computeCoverage, groupCoverage, nativeGateFailures, observedFrom } from '../src/coverage.ts';

type Row = Record<string, unknown>;
interface Http { method: string; path: string; status: number; response: Row }
interface Recording { scenario: string; crash: unknown; unmatched: unknown[]; provider: unknown[]; tests: { passed: boolean; error: unknown }[]; http: Http[] }

const GROUPS = { spaces: 47, rooms: 15, workspace: 9, workspaces: 6, orgs: 1, companion: 19 } as const;
/** Item 4f-3: `orgs`, `workspaces`, `workspace` and `companion` native; `spaces` and `rooms` stay proxied until 4f-3b (docs/handoffs/8e0fd770.md). */
const NATIVE = ['orgs', 'workspaces', 'workspace', 'companion'];
const read = (file: string): unknown => JSON.parse(readFileSync(new URL(file, import.meta.url), 'utf8'));
const recording = () => read('../baseline/50-spaces-recording.json') as Recording;
const contract = () => read('../../contract/openapi.json') as Parameters<typeof computeCoverage>[0];
/** Over the whole baseline, as `npm run coverage` counts it: four `spaces` operations are recorded by gateway-native and remote-link. */
const coverage = () => computeCoverage(contract(), {}, {}, observedFrom(new URL('../baseline', import.meta.url).pathname));

describe('spaces record-only evidence', () => {
  it('all 97 operations of the six groups covered; the recording has no failures and no provider call', () => {
    const b = recording();
    assert.equal(b.scenario, 'spaces-recording');
    assert.equal(b.crash, null);
    assert.deepEqual(b.unmatched, []);
    assert.deepEqual(b.provider, []);
    assert.deepEqual(b.tests.filter((t) => !t.passed || t.error !== null), []);
    const groups = groupCoverage(contract(), coverage());
    for (const [group, total] of Object.entries(GROUPS)) assert.deepEqual(groups[group], { total, covered: total }, group);
    assert.deepEqual(nativeGateFailures(contract(), {}, coverage(), { groups: Object.keys(GROUPS), routes: [] }), []);
  });

  it('registry: orgs, workspaces, workspace and companion native; spaces and rooms still proxied', () => {
    const native = read('../../rust/crates/octipus-api/native-routes.json') as { groups: string[]; routes: { group: string | null }[] };
    for (const group of Object.keys(GROUPS)) {
      const want = NATIVE.includes(group);
      assert.equal(native.groups.includes(group), want, group);
      assert.equal(native.routes.some((r) => r.group === group), want, group);
    }
  });

  it('/me/orgs is pinned on a real membership, not only an empty list', () => {
    const orgs = recording().http.filter((h) => h.method === 'GET' && h.path === '/api/me/orgs').map((h) => [h.status, (h.response.orgs as unknown[] | undefined)?.length]);
    assert.deepEqual(orgs, [[401, undefined], [200, 0], [200, 0], [200, 1], [200, 1]]);
  });
});
