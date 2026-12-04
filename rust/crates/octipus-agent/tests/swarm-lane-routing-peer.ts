/**
 * Node side of tests/swarm_lane_routing_pg.rs: on the seeded database in
 * DATABASE_URL, runs the real `resolveModel` (topic and name shapes),
 * `SwarmSpawner.resolveChildModel` (its routing answer) with the spawn's two
 * refusals after it (`routePolicy.primaryModel` mismatch, unavailable lane,
 * as `spawnChild` words them), and `routeAroundUnavailable` on the ops in
 * the file argv[2], and prints one JSON object: `{ host, answers }`.
 *
 * `host` is what the Rust test host must mirror: each CLI model id's binary
 * and whether its adapter has a space mode. Breaker states are the op's own
 * (`getAllStatuses` replaced); CLI binary lookups are primed per op.
 *
 *   swarm-lane-routing-peer.ts <file with the json ops>
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readFileSync } from 'node:fs';
import { CLI_SPACE_MODES } from '@/core/cli-adapters';
import { getCLIToolConfig } from '@/core/cli-agent-factory';
import { routeAroundUnavailable, routeMismatchMessage } from '@/core/swarm/lane-availability';
import { SwarmSpawner } from '@/core/swarm/spawner';
import { getCircuitBreakerRegistry } from '@/models/circuit-breaker';
import { addExtensionModels } from '@/models/extension-models';
import { __resetCliToolAvailabilityForTests, cliToolAvailable } from '@/models/providers/cli-provider';
import { resolveModel } from '@/models/resolve-model';
import { loadTopicConfigs } from '@/models/topic-config';

type Who = { user?: string | null; inSpace?: boolean; role?: string; sponsor?: { userId: string; models: string[] } };
type Op = Record<string, any> & { fn: string; who?: Who };

const CLI_IDS = ['cli/claude', 'cli/codex'];

const attempt = async <T>(f: () => Promise<T>) => {
  try {
    return await f();
  } catch (err) {
    return { error: (err as Error).message };
  }
};

async function prime(op: Op) {
  const statuses = (op.breakers ?? []) as unknown[];
  (getCircuitBreakerRegistry() as unknown as { getAllStatuses: () => unknown[] }).getAllStatuses = () => statuses;
  __resetCliToolAvailabilityForTests();
  for (const id of CLI_IDS) {
    const tool = getCLIToolConfig(id);
    if (tool) await cliToolAvailable(tool, () => !(op.cliMissing ?? []).includes(id));
  }
}

const scope = (w: Who = {}) => ({
  userId: w.user ?? undefined,
  inSpace: !!w.inSpace,
  spaceRole: w.role as never,
  sponsor: w.sponsor ?? null,
});

const row = (r: { name: string; modelId: string } | null) => (r ? `${r.name} (${r.modelId})` : null);

async function run(op: Op): Promise<unknown> {
  await prime(op);
  const s = scope(op.who);
  switch (op.fn) {
    case 'topic':
      return attempt(async () => row(await resolveModel({ ...s, topic: op.topic, backup: !!op.backup })));
    case 'name':
      return attempt(async () => row(await resolveModel({ ...s, userId: s.userId as string, name: op.name })));
    case 'route':
      return routeAroundUnavailable({
        lane: op.lane,
        primary: op.primary,
        allowBackup: op.allowBackup,
        resolveBackup: async () => {
          if (op.backup === 'throw') throw new Error('registry down');
          return op.backup;
        },
      });
    case 'child':
      return attempt(async () => {
        const spawner = new SwarmSpawner({} as never) as unknown as { resolveChildModel: (...a: unknown[]) => Promise<any> };
        const r = await spawner.resolveChildModel(
          'parent-model', op.role, 'do the work', false, !!op.plan, op.lane, s.userId, s.inSpace, s.spaceRole, s.sponsor,
          { allowBackup: op.allowBackup !== false, skip: !!op.skip },
        );
        // spawnChild's two refusals after routing, in its order and words.
        let refusal: string | null = null;
        if (op.primaryModel && ![r.routed.modelId, r.routed.name].includes(op.primaryModel)) {
          const primary = r.routed.viaExecutor
            ? await resolveModel({ ...s, topic: r.lane }).catch(() => null)
            : null;
          refusal = routeMismatchMessage({
            requested: op.primaryModel, lane: r.lane, resolved: r.routed,
            ...(r.routed.viaExecutor ? { executorOf: { primary } } : {}),
          });
        } else if (r.unavailable) {
          refusal = `${r.unavailable}. No child was started; ask the user to fix or rebind the lane.`;
        }
        return {
          model: r.model, modelName: r.modelName, lane: r.lane, routed: r.routed,
          fallbackReason: r.fallbackReason ?? null, unavailable: r.unavailable ?? null, refusal,
        };
      });
    default:
      throw new Error(`unknown op ${op.fn}`);
  }
}

async function main() {
  const { initializeDb, closeDb } = await import('@/db/postgres');
  const { initializeStorage } = await import('@/db/storage');
  await initializeDb();
  initializeStorage({ mode: 'embedded' });
  await loadTopicConfigs();
  addExtensionModels([{
    row: {
      name: 'ext/demo:fast', modelId: 'ext/demo:fast', provider: 'openai', isEnabled: true, ownerUserId: null,
      orgId: null, metadata: {},
    } as never,
    upstreamModelId: 'fast',
    providerKey: 'ext:demo:fast',
  }]);
  const host = Object.fromEntries(CLI_IDS.map((id) => {
    const tool = getCLIToolConfig(id);
    return [id, { binary: tool?.binaryPath ?? null, spaceMode: !!tool && !!CLI_SPACE_MODES[tool.adapter ?? tool.name] }];
  }));
  const ops = JSON.parse(readFileSync(process.argv[2], 'utf8')) as Op[];
  const answers: unknown[] = [];
  for (const op of ops) answers.push(await run(op));
  await closeDb();
  // Exit only once the (large) answer is flushed to the pipe.
  process.stdout.write(`${JSON.stringify({ host, answers })}\n`, () => process.exit(0));
}

void main();
