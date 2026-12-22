/**
 * Node side of tests/swarm_policy_parity.rs: runs the swarm spawn policy —
 * call graph and fingerprints (src/core/swarm/call-graph.ts), runtime role
 * rules and limits (role-registry.ts), the global concurrency and per-user
 * fan-out refusals (spawn-validator.ts, fan-out-budget.ts) and the child's
 * tool scope (resolveChildTools, stripMutatingTools, withoutPersonalOnlyTools,
 * writesWithheld, personalOnlyReason) — on the ops in argv[2] and prints one
 * JSON array of answers.
 *
 *   swarm-policy-peer.ts '<json ops>'
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import type { ToolHandler } from '@/core/agent-base';
import { writesWithheld } from '@/core/agent/context';
import { stripMutatingTools } from '@/core/agent/plan-mode';
import { clampToRoleLimits, ROLE_CONFIGS, spawnRefusal } from '@/core/agent/role-registry';
import type { AgentRole, RoleConfig } from '@/core/agent/types';
import { __resetCallGraphsForTests, getCallGraph, releaseCallGraph, taskFingerprint } from '@/core/swarm/call-graph';
import { DuplicateSpawnError } from '@/core/swarm/errors';
import { checkUserFanOutBudget } from '@/core/swarm/fan-out-budget';
import { swarmNodeRepository } from '@/core/swarm/node-repository';
import { lookupCacheHit } from '@/core/swarm/spawn-cache';
import { resolveChildTools, SwarmSpawner } from '@/core/swarm/spawner';
import { checkConcurrency } from '@/core/swarm/spawn-validator';
import type { AgentNode, TaskBrief } from '@/core/swarm/types';
import { getRateLimiter } from '@/security/rate-limiter';
import type { SpaceRole } from '@/security/space-access';
import { commenterMayRun, isReadCall, personalOnlyReason, withoutPersonalOnlyTools } from '@/security/space-tools';

type Brief = { topicPath: string; taskBrief: string; inputArtifacts?: string[]; fork?: boolean };
type Tool = { name: string; toolId?: string; action?: string | 'dynamic'; readOnly?: boolean };

function brief(b: Brief): TaskBrief {
  return {
    topicPath: b.topicPath,
    taskBrief: b.taskBrief,
    inputArtifacts: (b.inputArtifacts ?? []).map((ref) => ({ ref })),
    ...(b.fork ? { fork: true } : {}),
  } as unknown as TaskBrief;
}

function handler(t: Tool): ToolHandler {
  return {
    name: t.name,
    ...(t.toolId ? { toolId: t.toolId } : {}),
    ...(t.action === 'dynamic' ? { permissionAction: () => 'x' } : t.action ? { permissionAction: t.action } : {}),
    ...(t.readOnly ? { replaySafety: 'read_only' } : {}),
  } as unknown as ToolHandler;
}

const names = (hs: ToolHandler[]) => hs.map((h) => h.name);
const buildTopicPath = (SwarmSpawner.prototype as unknown as { buildTopicPath: (a: string, b: string, c: string) => string }).buildTopicPath;

const ops = JSON.parse(process.argv[2]) as Array<Record<string, unknown>>;
const out: unknown[] = [];
for (const op of ops) {
  switch (op.fn) {
    case 'fingerprint':
      out.push(taskFingerprint(brief(op.brief as Brief)));
      break;
    case 'topicPath': {
      const [a, b, c] = op.parts as [string, string, string];
      out.push(buildTopicPath(a, b, c));
      break;
    }
    case 'graph': {
      __resetCallGraphsForTests();
      const steps = (op.steps as Array<Record<string, unknown>>).map((s) => {
        const g = getCallGraph(s.session as string);
        switch (s.op) {
          case 'root':
            g.registerRoot({ id: s.id as string, topicPath: s.topic as string, role: s.role as AgentRole });
            return null;
          case 'check':
            try {
              return { fingerprint: g.checkSpawn(s.parent as string, brief(s.brief as Brief)).fingerprint };
            } catch (err) {
              if (!(err instanceof DuplicateSpawnError)) throw err;
              return { existing: err.existingNodeId ?? null, notice: err.parentNotice };
            }
          case 'register': {
            const b = s.brief as Brief | undefined;
            g.register({
              id: s.id as string, parentNodeId: s.parent as string, topicPath: s.topic as string,
              role: s.role as AgentRole, briefHash: b ? taskFingerprint(brief(b)) : '', escalationUsed: false,
            });
            return null;
          }
          case 'release':
            g.releaseFingerprint(taskFingerprint(brief(s.brief as Brief)));
            return null;
          case 'unregister':
            g.unregisterFingerprint(s.id as string);
            return null;
          case 'escalate':
            return { marked: g.markEscalated(s.id as string), escalated: g.hasEscalated(s.id as string) };
          case 'ancestors':
            return [...g.walkAncestors(s.id as string)].map((n) => n.id);
          case 'counts': {
            const snap = g.snapshot();
            return [snap.nodeCount, snap.fingerprintCount];
          }
          case 'releaseGraph':
            releaseCallGraph(s.session as string);
            return null;
          default:
            throw new Error(`unknown graph step ${String(s.op)}`);
        }
      });
      out.push(steps);
      break;
    }
    case 'roles': {
      const builtins = op.builtins as string[];
      const defs = op.roles as Record<string, { spawns?: string[]; spawnedBy?: string[]; limits?: { maxTokens?: number; maxWallClockMs?: number } }>;
      const saved = new Map<string, RoleConfig | undefined>();
      for (const [id, def] of Object.entries(defs)) {
        saved.set(id, ROLE_CONFIGS[id as AgentRole]);
        ROLE_CONFIGS[id as AgentRole] = { ...ROLE_CONFIGS.general, role: id, ...def } as RoleConfig;
      }
      const builtinRules = builtins.map((id) => {
        const c = ROLE_CONFIGS[id as AgentRole];
        return { id, registered: !!c, spawns: c?.spawns ?? null, spawnedBy: c?.spawnedBy ?? null, limits: c?.limits ?? null };
      });
      const refusals = (op.checks as Array<[string, string]>).map(([p, c]) => spawnRefusal(p, c));
      const clamps = (op.clamps as Array<[string, number, number]>).map(([r, tokens, wallClockMs]) => clampToRoleLimits(r, { tokens, wallClockMs }));
      for (const [id, prev] of saved) {
        if (prev) ROLE_CONFIGS[id as AgentRole] = prev;
        else delete ROLE_CONFIGS[id as AgentRole];
      }
      out.push({ builtinRules, refusals, clamps });
      break;
    }
    case 'concurrency': {
      const r = checkConcurrency({ id: 'p', depth: 0 } as AgentNode, op.kind as 'agent' | 'subagent', op.running as number, op.max as number);
      out.push(r && { status: r.status, kind: r.kind, notes: r.notes });
      break;
    }
    case 'userFanOut': {
      const limiter = getRateLimiter() as unknown as { check: (...a: unknown[]) => Promise<unknown> };
      const decision = op.decision as { allowed: boolean; remaining: number; retryAfter: number } | 'throw';
      limiter.check = async () => {
        if (decision === 'throw') throw new Error('kv unavailable');
        return decision;
      };
      const r = await checkUserFanOutBudget({ userId: op.userId as string, parentNodeId: 'p', topicPath: 't' });
      out.push(r.rejection ? { status: r.rejection.status, kind: r.rejection.kind, notes: r.rejection.notes } : null);
      break;
    }
    case 'cache': {
      const queries: unknown[] = [];
      const savedFind = swarmNodeRepository.findCacheHit;
      const savedIncrement = swarmNodeRepository.incrementCacheHits;
      let increments = 0;
      swarmNodeRepository.findCacheHit = async (session, hash) => {
        queries.push([session, hash]);
        if (op.mode === 'error') throw new Error('cache unavailable');
        if (op.mode === 'miss') return null;
        return { id: 'cached-node', result: {
          nodeId: 'cached-node', kind: 'subagent', status: 'ok',
          output: 'stored answer', usedTokens: 1234, durationMs: 9, notes: 'original note',
        } } as unknown as NonNullable<Awaited<ReturnType<typeof savedFind>>>;
      };
      swarmNodeRepository.incrementCacheHits = async () => { increments += 1; };
      try {
        const hit = await lookupCacheHit(
          { id: 'p', rootSessionId: op.session as string } as AgentNode,
          taskFingerprint(brief({ topicPath: 'root / cached', taskBrief: 'cached work' })),
          'root / cached', 'agent', 1, 'research',
        );
        if (increments !== (hit ? 1 : 0)) throw new Error('wrong cache-hit increment');
        out.push({ queries, result: hit?.result ?? null, error: null });
      } catch (error) {
        out.push({ queries, result: null, error: error instanceof Error ? error.message : String(error) });
      } finally {
        swarmNodeRepository.findCacheHit = savedFind;
        swarmNodeRepository.incrementCacheHits = savedIncrement;
      }
      break;
    }
    case 'space': {
      const call = op.call as { toolId: string; action: string; toolName?: string };
      out.push({ reason: personalOnlyReason(call) ?? null, read: isReadCall(call), commenter: commenterMayRun(call) });
      break;
    }
    case 'tools': {
      const allowed = new Set(op.parentAllowed as string[]);
      const role = (op.roleTools as Tool[]).map(handler);
      const space = op.space as SpaceRole | null;
      const trigger = op.trigger as 'listen' | 'user' | undefined;
      // The composition `spawnChildInner` runs, in its order.
      let child = resolveChildTools(allowed, role);
      const resolved = names(child);
      if (op.planMode) child = stripMutatingTools(child);
      let withheld: boolean | null = null;
      if (space) {
        child = withoutPersonalOnlyTools(child);
        withheld = writesWithheld({ role: space }, trigger);
        if (withheld) child = stripMutatingTools(child);
      }
      out.push({ resolved, personal: names(withoutPersonalOnlyTools(role)), withheld, child: names(child) });
      break;
    }
    default:
      throw new Error(`unknown op ${String(op.fn)}`);
  }
}
console.log(JSON.stringify(out));
