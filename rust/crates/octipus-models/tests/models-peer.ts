/**
 * Node side of tests/models_parity.rs: runs tests/fixtures/models-parity.json
 * through Node's token counter, circuit breaker, cost tracker and capability
 * table, and prints one JSON object of results on the last stdout line.
 *
 *   - `tokens`: `estimateTokens` and `truncateToTokens` per budget (an
 *     exception is reported as `{ error }`);
 *   - `lines`: `truncateLinesToTokens`;
 *   - `breaker`: one output per scripted event, with `Date.now` pinned;
 *   - `cost`: the row `CostTracker.logUsageWithCost` inserts, its database
 *     replaced by one that returns the case's `model_config` rows;
 *   - `families`: `inferInputsFromFamily`.
 *
 * Deleted with src/ in phase 6.
 */
import { readFileSync } from 'node:fs';
import { inferInputsFromFamily } from '@/models/capability-detect';
import { CircuitBreakerRegistry } from '@/models/circuit-breaker';
import { CostTracker } from '@/models/cost-tracker';
import { estimateTokens, truncateLinesToTokens, truncateToTokens } from '@/utils/token-count';

type Part = string | [string, number];
const build = (parts: Part[]) => parts.map(p => typeof p === 'string' ? p : p[0].repeat(p[1])).join('');

interface Fixture {
  budgets: number[];
  tokens: { name: string; parts: Part[] }[];
  lines: { name: string; lines: Part[][]; budget: number }[];
  breaker: { name: string; events: { t: number; op: string; provider?: string }[] }[];
  cost: { name: string; rows: unknown[]; args: { userId: string; modelName: string; inputTokens: number; outputTokens: number; options?: Record<string, unknown> } }[];
  families: string[];
}

const fixture = JSON.parse(readFileSync(process.argv[2], 'utf8')) as Fixture;
const attempt = <T>(f: () => T) => {
  try {
    return f();
  } catch (err) {
    return { error: (err as Error).message };
  }
};

const tokens = fixture.tokens.map(c => {
  const text = build(c.parts);
  return { count: estimateTokens(text), truncated: fixture.budgets.map(b => attempt(() => truncateToTokens(text, b))) };
});

const lines = fixture.lines.map(c => truncateLinesToTokens(c.lines.map(build), c.budget));

const realNow = Date.now;
const breaker = fixture.breaker.map(c => {
  const reg = new CircuitBreakerRegistry();
  return c.events.map(e => {
    Date.now = () => e.t;
    const p = e.provider ?? 'p';
    switch (e.op) {
      case 'check': return attempt(() => { reg.checkAllowed(p); return { ok: true }; });
      case 'success': reg.recordSuccess(p); return null;
      case 'failure': reg.recordFailure(p); return null;
      case 'status': return reg.getStatus(p);
      case 'all': return reg.getAllStatuses();
      case 'reset': reg.reset(p); return null;
      case 'resetAll': reg.resetAll(); return null;
      default: throw new Error(`unknown op ${e.op}`);
    }
  });
});
Date.now = realNow;

const cost = [];
for (const c of fixture.cost) {
  const tracker = new CostTracker();
  let inserted: Record<string, unknown> | undefined;
  const db = {
    select: () => ({ from: () => ({ where: async () => c.rows }) }),
    insert: () => ({ values: (v: Record<string, unknown>) => ({ returning: async () => { inserted = v; return [v]; } }) }),
  };
  Object.defineProperty(tracker, 'db', { get: () => db });
  const a = c.args;
  await tracker.logUsageWithCost(a.userId, a.modelName, a.inputTokens, a.outputTokens, a.options as never);
  const row = JSON.parse(JSON.stringify(inserted)) as Record<string, unknown>;
  for (const k of ['sessionId', 'agentId', 'requestType']) row[k] ??= null;
  cost.push(row);
}

const families = fixture.families.map(id => inferInputsFromFamily(id) ?? null);

console.log(JSON.stringify({ tokens, lines, breaker, cost, families }));
