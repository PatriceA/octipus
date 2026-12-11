/**
 * Node side of tests/rate_limit_parity.rs: runs each case of
 * tests/fixtures/rate-limiter-parity.json against a fresh RateLimitManager
 * with `Date.now` pinned to the op's `t`, settling promises after every op,
 * and prints one JSON array (one log per case) on the last stdout line.
 *
 * Deleted with src/ in phase 6.
 */
import { readFileSync } from 'node:fs';
import { RateLimitManager, type RateLimitToken, requestPriority } from '@/models/rate-limiter';

interface Op {
  t: number;
  op: string;
  id?: string;
  provider?: string;
  priority?: 'interactive' | 'background';
  requestType?: string;
  config?: Record<string, unknown>;
  latency?: number;
  tokens?: number;
  rateLimit?: boolean;
  n?: number;
  globalMaxConcurrency?: number;
  queueTimeout?: number;
}

const fixture = JSON.parse(readFileSync(process.argv[2], 'utf8')) as {
  cases: { name: string; global?: { globalMaxConcurrency?: number; queueTimeout?: number }; ops: Op[] }[];
};
const settle = () => new Promise(resolve => setImmediate(resolve));

const out: unknown[][] = [];
for (const c of fixture.cases) {
  const m = new RateLimitManager(c.global);
  const tokens = new Map<string, RateLimitToken>();
  const log: unknown[] = [];
  for (const op of c.ops) {
    Date.now = () => op.t;
    const id = op.id ?? '';
    const token = tokens.get(id);
    switch (op.op) {
      case 'acquire':
        m.acquire(op.provider!, requestPriority({ priority: op.priority, requestType: op.requestType })).then(
          t => { tokens.set(id, t); log.push({ acquired: id }); },
          (e: Error) => log.push({ refused: id, error: e.message }),
        );
        break;
      case 'release': token?.release(); break;
      case 'success': token?.reportSuccess(op.latency!, op.tokens); break;
      case 'error': token?.reportError(op.rateLimit!); break;
      case 'tokens': token?.reportTokens(op.n!); break;
      case 'budget': log.push({ budget: op.n, ok: m.hasTokenBudget(op.provider!, op.n!) }); break;
      case 'window': log.push({ window: m.tokenWindowSize(op.provider!) }); break;
      case 'stats': log.push(m.getProviderStats(op.provider!)); break;
      case 'config': m.updateProviderConfig(op.provider!, op.config!); break;
      case 'global': m.updateGlobalConfig({ globalMaxConcurrency: op.globalMaxConcurrency, queueTimeout: op.queueTimeout }); break;
      default: throw new Error(`unknown op ${op.op}`);
    }
    await settle();
  }
  out.push(log);
}

console.log(JSON.stringify(out));
// Queued acquires still hold their timeout timers.
// Exit once stdout has drained: under load a pipe holds as little as 8 KiB.
process.stdout.write('', () => process.exit(0));
