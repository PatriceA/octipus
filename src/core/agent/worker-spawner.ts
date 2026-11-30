import { executionEnvironmentFor } from '@/security/execution-environments';
import { withEgressRoleChain } from '@/security/egress-policy';
import { pluginPromptSections } from '@/plugins/packages/contributions/prompt';
import { createStageDelegation } from './stage-delegation';
import { WorkerInterruptedError, type Interruption } from '@/core/interruption';
import { getExecutionSignal } from '@/core/execution-scope';
import { setTimeout as retryDelay } from 'node:timers/promises';
import { providerRetryDelay } from '@/core/errors/provider-recovery';
import { pipelineRepository } from '@/db/repositories/pipeline-repository';
import { isJobOn, isToolOn } from '@/core/modules/registry';
import { execFile } from 'child_process';
import { resolve } from 'path';
import { promisify } from 'util';
import { getConfig } from '@/config';
import { getAgentManager } from '@/core/agent-manager';
import { isApprovalWaitEnded } from '@/core/approval-wait';
import { getGatewayHub } from '@/core/gateway/hub';
import { getNotificationService } from '@/core/notification-service';
import { premiseNoteFor } from '@/core/premise';
import { getSwarmLedger } from '@/core/swarm/ledger';
import { swarmNodeRepository } from '@/core/swarm/node-repository';
import { mergeCounters, type SideEffectCounters } from '@/core/swarm/receipt';
import { taskFingerprint } from '@/core/swarm/spawner';
import { type AgentNode, getLevelDefault } from '@/core/swarm/types';
import type { AgentContext } from '@/core/types';
import { sessionRepository } from '@/db/repositories/session-repository';
import type { ProfileFact } from '@/db/schema/profiles';
import { getModelRegistry } from '@/models/model-registry';
import { resolveModel } from '@/models/resolve-model';
import { isRealUserId } from '@/security/principal';
import { QuotaExceededError } from '@/security/quota-error';
import { classifyError } from '@/core/errors/classification';
import { SpendBudgetExceededError } from '@/security/spend-budget-error';
import { withUntrustedGuidance } from '@/security/untrusted-envelope';
import { WorkspaceFS } from '@/security/workspace-fs';
import { getToolRegistry } from '@/tools/registry';
import { formatDateTimeContext } from '@/utils/date-context';
import { coreLogger } from '@/utils/logger';
import { truncateToTokens } from '@/utils/token-count';
import { loadAgentsMd } from './agents-md';
import { shouldUseLazyDiscovery } from './lazy-tools';
import type { ModelSelector } from './model-selector';
import { isPlanMode, stripMutatingTools } from './plan-mode';
import { estimateToolSchemaTokens, logPromptComposition } from './prompt-budget';
import { FILE_CHANGES_REFUSED_KEY } from '@/core/tool-executor';
import { asTrailingBlock, PromptBuilder } from './prompt-builder';
import { type DeclaredPurpose, toolsetGaps } from './role-contract';
import { formatCriticalRules, getRoleConfig, getToolsForRole } from './roles';
import { resolveRole } from './role-registry';
import type { TurnEvent } from './service';
import { applyToolCap, isSmallModel } from './small-model';
import { selectCoreToolIds } from './tool-intent';
import type { AgentRole, WorkerResult } from './types';
import { inheritScope, writesWithheld } from './context';
import { sessionAudience } from './audience';
import { withoutPersonalOnlyTools } from '@/security/space-tools';
import { getMCPBridge } from '@/mcp/bridge';

const execFileAsync = promisify(execFile);

/**
 * The `--- Git Status ---` prompt section for `cwd` (short status, diff
 * stat), or '' when there is nothing to show — no changes, not a git repo,
 * or git unavailable. Async, both commands in parallel: a slow repo must not
 * stall the event loop on every spawn of a git-aware role.
 */
export async function gitContextSection(cwd: string): Promise<string> {
  // No shell: `2>/dev/null | head` does not exist in cmd.exe, so on Windows these threw and agents got no git context.
  const runGit = async (args: string[]) => (await execFileAsync('git', args, { cwd, timeout: 5_000, encoding: 'utf-8', windowsHide: true })).stdout.trim().split(/\r?\n/);
  try {
    const [status, diff] = await Promise.all([runGit(['status', '--short']), runGit(['diff', '--stat'])]);
    const gitStatus = status.slice(0, 20).join('\n').trim();
    const gitDiff = diff.slice(-5).join('\n').trim();
    if (!gitStatus && !gitDiff) return '';
    let git = '\n\n--- Git Status ---';
    if (gitStatus) git += `\n${gitStatus}`;
    if (gitDiff) git += `\n\nDiff summary:\n${gitDiff}`;
    return git;
  } catch (err) {
    coreLogger.debug({ err, cwd }, 'git context skipped for spawn');
    return '';
  }
}

// Per-section token budget for the injected AGENTS.md guide (Phase 5 item 2).
// ≈ the existing 8000-char cap in loadAgentsMd, so a normal guide isn't trimmed
// further — this converts that char cap to a correct TOKEN cap, which bites only
// for token-dense guides (code/tables/CJK) that a char cap under-bounds.
const AGENTS_MD_GUIDE_TOKEN_BUDGET = 2000;

/**
 * The caller metadata a spawned stage worker inherits — the two pipeline keys,
 * and nothing else.
 *
 * Only `pipelineId`/`nodeKey` are read downstream (`src/tools/plan`), but
 * `context.metadata` is the ROOT AGENT's, and carries more than that:
 * `isSystemUser` bypasses tool permission checks, `isAdmin` widens gateway
 * authority, and `originalRequest` re-seeds a worker's drift detector with the
 * parent's vocabulary, weakening the very guard that is supposed to notice the
 * worker wandering off its own task. Forwarding the whole object hands every
 * one of those to every stage worker, and would hand over any privilege flag a
 * future caller adds without anybody choosing to.
 *
 * Copied key by key so the escalation is opt-in rather than opt-out.
 */
export function pipelineMetadata(
  metadata: Record<string, unknown> | undefined,
  opts: { planMode?: boolean; userMedia?: import('@/core/types').MediaRef[] } = {},
): Record<string, unknown> | undefined {
  // Images the spawner chose for the child's first message (never the caller's metadata).
  if (opts.userMedia?.length) return { ...(pipelineMetadata(metadata, { planMode: opts.planMode }) ?? {}), userMedia: opts.userMedia };
  // Plan mode's refusal is the worker's own (the session is planning), not
  // anything copied from the caller: the executor then refuses repository
  // writes too, which the file-writer strip cannot see.
  if (opts.planMode) return { ...pipelineMetadata(metadata), [FILE_CHANGES_REFUSED_KEY]: 'plan_mode' };
  if (!metadata) return undefined;
  const { pipelineId, nodeKey, hostServices, resumeKey, attemptId, executionEnvironmentId } = metadata as Record<string, unknown>;
  const sourceFiles=Array.isArray(metadata.companionSourceFiles)?metadata.companionSourceFiles.slice(0,20).filter((file):file is import('@/core/session-files').AttachedFileRef=>!!file&&typeof file==='object'&&typeof (file as {path?:unknown}).path==='string').map(({path,version,protectionLevel})=>({path,version,protectionLevel})):[];
  if (pipelineId === undefined && nodeKey === undefined && !sourceFiles.length && executionEnvironmentId === undefined) return undefined;
  const hasPipelineScope=pipelineId!==undefined||nodeKey!==undefined;
  return { ...(typeof executionEnvironmentId === 'string' ? { executionEnvironmentId } : {}), ...(sourceFiles.length?{companionSourceFiles:sourceFiles}:{}), ...(pipelineId !== undefined && { pipelineId }), ...(nodeKey !== undefined && { nodeKey }), ...(hasPipelineScope && hostServices === true && { hostServices }),
    // The stage attempt's vendor CLI conversation (`cli-agent-worker`) and the
    // attempt its approvals were granted to (`approved-calls.ts`). Not passed
    // on to a stage's own children (`stageChildMetadata`).
    ...(hasPipelineScope && typeof resumeKey === 'string' && { resumeKey }), ...(hasPipelineScope && typeof attemptId === 'string' && { attemptId }) };
}

/**
 * `pipelineMetadata` for a child a stage spawned: the pipeline and stage, not
 * the stage worker's own attempt, and not its `hostServices`. That opt-in gives
 * the stage's own shell the host network and the Docker socket (root on the
 * host) for commands its template author trusted; a child runs whatever brief
 * the stage's model wrote for it, so it gets the default sandbox.
 */
export function stageChildMetadata(metadata: Record<string, unknown> | undefined): Record<string, unknown> | undefined {
  const forwarded = pipelineMetadata(metadata);
  if (!forwarded) return undefined;
  const { resumeKey: _resume, attemptId: _attempt, hostServices: _host, ...rest } = forwarded;
  return rest;
}

/**
 * Optional swarm wiring for `spawnWorker`. When provided, the worker is
 * registered as a depth-1 agent node under the supplied parent (typically
 * the root agent), so it shows up in the swarm tree UI, and is given the
 * `spawn_child` meta-tool so it can fan out to subagents like any other
 * agent in the swarm. Used by pipeline stages — without this, stages run
 * invisibly to the swarm view and cannot delegate further.
 */
export interface WorkerSwarmParent {
  id: string;
  rootSessionId: string;
  topicPath: string;
  subtopic?: string;
  signal?: AbortSignal;
}

type EmitFn = (event: TurnEvent) => void;

export interface WorkerSpawnerDeps {
  modelSelector: ModelSelector;
  emit: EmitFn;
}


/**
 * What a pipeline STAGE did — the worker's own tool counters folded together
 * with every swarm child it spawned.
 *
 * The evidence gate judges a stage, and a stage is a tree. A worker that
 * delegates records `spawn_child` and nothing else: the shell commands and file
 * writes are in its children's receipts. Gating on the parent's counters alone
 * would fail every stage that delegated — the same false positive as the
 * shell-write one, a level up. Measured on the 7-stage run of 2026-08-03, where
 * four subagents did the work of a stage whose own worker ran almost nothing.
 *
 * `nodeId` is null for workers with no swarm node (no children are possible, so
 * there is nothing to fold). A child whose receipt is missing contributes
 * nothing rather than zeroing the total — an unreadable child is unknown, not
 * idle, and the same unknown-is-not-zero rule the gate itself follows.
 */
async function stageCounters(
  worker: { getSideEffectCounters(): SideEffectCounters | null },
  nodeId: string | null,
): Promise<SideEffectCounters | null> {
  const own = worker.getSideEffectCounters();
  if (!nodeId) return own;

  let children: Awaited<ReturnType<typeof swarmNodeRepository.findDescendants>>;
  try {
    children = await swarmNodeRepository.findDescendants(nodeId);
  } catch (err) {
    coreLogger.warn({ err: (err as Error).message, nodeId }, 'Could not read stage children for counter aggregation');
    return own;
  }
  if (children.length === 0) return own;

  let merged = own;
  for (const child of children) {
    const side = (child.result as { receipt?: { sideEffects?: SideEffectCounters } } | null)
      ?.receipt?.sideEffects;
    if (!side) continue;
    // A delegating worker can itself be counter-blind (a CLI worker) while its
    // children are not. Starting from the child's counters keeps that evidence
    // instead of discarding it with the parent's `null`.
    merged = merged ? mergeCounters(merged, side) : side;
  }
  return merged;
}

/**
 * Spawn a single worker agent for a given role and task.
 */
/**
 * Directories a premise check may resolve a named path against: the agent's own
 * sandbox root, plus the dev project when the worker is pinned to one. Pure path
 * computation; a resolution failure disables the check rather than failing a spawn.
 */
function premiseRoots(context: AgentContext, devProjectPath?: string): string[] {
  const roots: string[] = [];
  if (devProjectPath) roots.push(devProjectPath);
  try {
    roots.push(WorkspaceFS.forAgent(context).root);
  } catch {
    /* no sandbox root resolvable — the dev path (if any) still counts */
  }
  return roots;
}

/**
 * A stage's `toolIds` narrow its role's tools. The ids name a tool GROUP
 * (`filesystem`) or one tool (`filesystem__read_file`), the shape
 * `PipelineStepConfig` and the role config use. A declaration that matches
 * nothing is a template bug and fails open, loudly (a toolless worker looks
 * like a model refusing to work); one that names only tools of modules that
 * are off (docs/MODULES.md) gets no tools instead: falling open to the role's
 * whole set would widen it.
 */
export function narrowToStage(roleTools: import('@/core/agent-base').ToolHandler[], toolIds: readonly string[], role: string): import('@/core/agent-base').ToolHandler[] {
  const declared = toolIds.filter((id) => isToolOn(id.split('__')[0]));
  if (declared.length === 0) {
    coreLogger.warn({ role, declared: toolIds }, 'Stage declared only tools of modules that are off — the worker gets none');
    return [];
  }
  const allowed = new Set(declared);
  const narrowed = roleTools.filter((t) => allowed.has(t.name) || allowed.has(t.name.split('__')[0]));
  if (narrowed.length > 0) {
    coreLogger.info({ role, declared: toolIds, from: roleTools.length, to: narrowed.length }, 'Worker tools narrowed to the stage declaration');
    return narrowed;
  }
  coreLogger.warn({ role, declared: toolIds, available: roleTools.map((t) => t.name) }, 'Stage declared toolIds that match none of the role tools — ignoring the declaration');
  return roleTools;
}

/** A worker's context-hook record while it is open: whoever closes it takes it, so it is finished once. */
interface OpenContextTurn { turn: import('@/core/context-hooks').ContextTurnHandle | null }

function closeContextTurn(open: OpenContextTurn, done: Parameters<typeof import('@/core/context-hooks').finishContextTurn>[1]): void {
  const turn = open.turn;
  open.turn = null;
  if (!turn) return;
  void import('@/core/context-hooks').then(({ finishContextTurn }) => finishContextTurn(turn, done))
    .catch((err: unknown) => coreLogger.warn({ err, turnId: turn.id }, 'context hooks: worker turn record not finished (measurement only)'));
}

/**
 * Spawn a worker on its task and run it. The context-hook record its start
 * opens (docs/CONTEXT-HOOKS.md) is closed however the start ends: a throw
 * anywhere after the hooks ran and before the worker's own run (a refused
 * contract, a failed spawn, a stage start that could not be recorded)
 * finishes it as `error`.
 */
export async function spawnWorker(...args: Parameters<typeof spawnWorkerRecorded> extends [OpenContextTurn, ...infer Rest] ? Rest : never): Promise<unknown> {
  const open: OpenContextTurn = { turn: null };
  try {
    return await spawnWorkerRecorded(open, ...args);
  } catch (err) {
    closeContextTurn(open, { outcome: 'error' });
    throw err;
  }
}

async function spawnWorkerRecorded(
  open: OpenContextTurn,
  role: string,
  task: string,
  input: string,
  context: AgentContext,
  deps: WorkerSpawnerDeps,
  overrides?: {
    systemPrompt?: string;
    model?: string;
    /** Row identity of `model` (`model_config.name`) — required with a personal row (spec §8.1). */
    modelName?: string;
    topic?: string;
    swarmParent?: WorkerSwarmParent;
    /**
     * Receives the worker's deterministic side-effect counters once it has run
     * — `null` when the worker keeps no tally (see
     * `BaseAgentWorker.getSideEffectCounters`). A side channel rather than a
     * changed return type so the six existing call sites that just want the
     * output string stay untouched. Fires for the retry/fallback worker too,
     * so the counters always describe the run whose output is returned.
     */
    onCounters?: (counters: import('@/core/swarm/receipt').SideEffectCounters | null) => void;
    /**
     * Tool ids this worker may use, narrowing the role's default set. Pipeline
     * stages pass their DECLARED `toolIds` here.
     *
     * Without it the declaration was dead config: every stage got its role's
     * full tool set, so `Research & Discovery` — declared `browser` +
     * `websearch` — delegated to a child that wrote the entire product before
     * `Implementation` ever ran, and Implementation was then correctly failed
     * by the evidence gate for changing nothing. Stages did each other's jobs
     * because nothing held them to what they said they were.
     *
     * Narrowing only: a stage cannot grant itself a tool its role lacks. Swarm
     * children intersect against the parent's set, so bounding the stage bounds
     * its whole subtree — which is the point.
     */
    toolIds?: string[];
    /**
     * Tool ids the RUNTIME grants on top of the role's set — the one exception
     * to "narrowing only" above, and deliberately not reachable from a template.
     *
     * The pipeline manager uses it for the `plan` container: a planning node has
     * to be able to write the plan, and a loop-body node has to be able to
     * append what it discovers, but adding `plan` to every role's config would
     * put three extra tool schemas in front of every worker in the system for
     * the sake of the few that run inside a pipeline — and tool JSON schema is
     * the dominant term in prompt cost.
     */
    extraToolIds?: string[];
    /**
     * `toolIds` is the whole tool set: nothing is appended after the narrowing
     * (no test-container tools). For work started by a
     * plugin (`agent:run`), whose tool list the host fixes and an admin
     * approved; a role's extras must not widen it.
     */
    exactTools?: boolean;
    /**
     * What the caller says this work IS (a pipeline stage's `producesArtifacts`
     * / `runsCommands` declaration). Checked against the tools the worker is
     * actually about to get, and the spawn is REFUSED when they cannot honor
     * it — see `role-contract.ts`. Absent ⇒ no contract, no check.
     */
    purpose?: DeclaredPurpose,
    /**
     * Per-visit token cap for this worker (`NodeBudget.tokens.cap` for a graph
     * node). Absent ⇒ the global per-agent default.
     */
    maxTokenBudget?: number;
    /**
     * Receives the worker's total token spend once it has run — including the
     * spend of a run that FAILED, which is the number a budget has to be
     * charged for. A side channel like `onCounters`, for the same reason.
     */
    onTokens?: (tokens: number) => void;
    /**
     * Receives the worker's text so far while it runs (every 15 s) and once
     * more when it fails, so a pipeline can keep an interrupted stage's
     * progress. ponytail: the first worker only; a failure respawn's progress
     * is not reported.
     */
    onPartialOutput?: (text: string) => void;
    /** The id of the worker that runs the task, once spawned: its permission requests are the caller's. */
    onWorkerSpawned?: (workerId: string) => void;
    /**
     * Skills loaded IN FULL into this worker's prompt (a pipeline step's
     * `skillIds`), instead of only appearing in the index. One that is not
     * available refuses the spawn — see `src/skills/required-skills.ts`.
     */
    skillIds?: string[];
    /** Also load the discovered skills the decision model is confident this task needs (a step's `autoSkills`). */
    decideSkills?: boolean;
    /** Receives which skills were loaded in full, and why, before the worker runs. */
    onSkills?: (skills: { declared: { id: string; name: string }[]; decided: { id: string; name: string; p: number }[] }) => void;
  },
): Promise<unknown> {
  const agentManager = getAgentManager();
  // Through the registry: a stage or hook that names a role which has since
  // been removed (its plugin disabled) fails here with `UnknownRoleError`,
  // before anything is spent, instead of running as another role.
  const agentRole = resolveRole(role);
  const roleConfig = getRoleConfig(agentRole);
  // A runtime role's token limit only ever lowers the caller's cap.
  const maxTokenBudget = roleConfig.limits?.maxTokens
    ? Math.min(overrides?.maxTokenBudget ?? Number.POSITIVE_INFINITY, roleConfig.limits.maxTokens)
    : overrides?.maxTokenBudget;
  await getMCPBridge().whenInitiallyConnected();
  let roleTools = getToolsForRole(agentRole);

  if (overrides?.toolIds && overrides.toolIds.length > 0) roleTools = narrowToStage(roleTools, overrides.toolIds, agentRole);

  if (overrides?.extraToolIds?.length) {
    const have = new Set(roleTools.map((t) => t.name));
    const granted = getToolRegistry()
      .getToolHandlersForTools(overrides.extraToolIds)
      .filter((t) => !have.has(t.name));
    if (granted.length > 0) {
      coreLogger.info(
        { role: agentRole, granted: overrides.extraToolIds, count: granted.length },
        'Runtime granted extra tools to the worker',
      );
      // PREPENDED, not appended: `applyToolCap` below keeps the first N groups
      // in list order, and a runtime grant is the one tool the stage cannot do
      // its job without (a `producesPlan` stage without `plan` fails its gate).
      roleTools = [...granted, ...roleTools];
    }
  }

  // Plan mode is inherited, and applied HERE — after the stage's declared
  // toolIds and after `extraToolIds` grants — because
  // this is the first point the set is final. Applied at the top instead, it
  // was undone one block later: a runtime grant of `filesystem` re-adds
  // `write_file`, and a planning turn duly edited the file it had been asked
  // to plan. A filter that runs before the additions is not a filter.
  //
  // Read from the session so it holds however deep the delegation went —
  // delegation is exactly where an agent short of a tool looks next.
  let planModeWorker = false;
  // Read once per worker: the plan-mode check here and the session context
  // below used to read the row twice, milliseconds apart.
  let planSession: Awaited<ReturnType<typeof sessionRepository.findById>> = null;
  {
    planSession = await sessionRepository.findById(context.sessionId);
    if (isPlanMode(planSession?.context as import('@/db/schema/sessions').SessionContext | undefined)) {
      const before = roleTools.length;
      roleTools = stripMutatingTools(roleTools);
      // And the executor's plan-mode rule for what the strip cannot see:
      // repository writes (git, GitHub). On the WORKER's metadata:
      // `context` is the caller's.
      planModeWorker = true;
      coreLogger.info(
        { role: agentRole, from: before, to: roleTools.length },
        'Plan mode: file-mutating tools withheld from worker',
      );
    }
  }
  // A space worker: personal-only tools are withheld, and a commenter's
  // children hold no file-changing tools either (§5.6). Applied here for the
  // same reason as plan mode: the set is final only now.
  if (context.space) {
    roleTools = withoutPersonalOnlyTools(roleTools);
    if (writesWithheld(context.space, context.trigger)) roleTools = stripMutatingTools(roleTools);
  }

  coreLogger.info({ role: agentRole, toolCount: roleTools.length, toolNames: roleTools.map(t => t.name) }, 'Worker tools resolved');

  // Fail-loud (house rule #1): a TOOLLESS worker would otherwise spawn
  // silently. The empty set can come from a deliberate customization (PATCH
  // /roles + tool_ids_customized=true so loadRolesFromDb no longer merges code
  // defaults — an intended capability we do NOT auto-restore) OR from every
  // tool being gated out by missing capabilities / unregistered ids. We can't
  // discriminate synchronously here, so the message names all causes rather
  // than blaming customization — surface it so operators can spot the gap.
  if (roleTools.length === 0) {
    coreLogger.warn(
      { role: agentRole },
      `Worker role "${agentRole}" resolved to ZERO tools (deliberate customization, capability gating, or unregistered ids); this worker will spawn toolless`,
    );
  }

  // Model lane: an explicit override (a pipeline stage naming one) beats the
  // role's own default. There used to be a step between: the role's system
  // expert row, whose `topic` column decided the lane. The row is gone and the
  // role canonicalizes to a lane by itself.
  const lane = overrides?.topic || roleConfig.defaultTopic;

  // Resolve the worker's model up front so we know whether it's in the small
  // (router) tier before assembling the prompt. The root agent already
  // shrinks itself for small models (router/lite/full); this is the mirror
  // image for workers — trim the expert scaffold and cap the tool surface so a
  // weak local model isn't handed a 14-tool list and a multi-section prompt it
  // can't drive. Smallness is derived from the *lane* model (what runs in the
  // single-model / router case); an explicit expert modelPreference is a rare
  // override and still benefits from a leaner prompt.
  // The requester's personal lane binding first, then the install's (§8.2).
  const inSpace = !!context.space;
  const routing = await deps.modelSelector.selectForWorker(
    lane,
    roleTools.length > 0,
    { userId: context.userId, inSpace, spaceRole: context.space?.role, sponsor: context.sponsor },
  );
  const agentCfg = getConfig().agent;
  let isSmall = false;
  if (routing.model) {
    try {
      const topicMeta = await getModelRegistry().getModel(routing.name);
      isSmall = isSmallModel({ modelId: routing.model, metadata: topicMeta?.metadata }, agentCfg.smallModelMaxParams);
    } catch (err) {
      coreLogger.debug({ err, model: routing.model }, 'small-model tier check skipped (non-fatal)');
    }
  }
  if (isSmall) {
    coreLogger.info({ role: agentRole, model: routing.model }, 'Worker model is small-tier — trimming prompt + tools');
  }

  // The role's critical rules. This used to be a block assembling an expert
  // row's prompt, deliverable template, success metrics and skill list; only
  // the rules survived the layer — they belong to the role now — so what is
  // left of it is one line and no database read.
  const expertModel: string | undefined = undefined;
  const expertSkillIdsOuter: string[] = [];

  // ── Inject topic-assigned active skills (hybrid discovery) ──
  // Same index-only treatment as expert skills above. Dedupe against
  // the expert's skillIds so an overlap doesn't list the same skill
  // twice — previously the prompt carried two copies of every shared
  // skill, doubling that part of the token cost for no benefit.
  let topicSkillFragment = '';
  let requiredSkillFragment = '';
  // Declared skills resolve OUTSIDE the discovery try below: discovery is
  // best-effort, a declaration is a contract — a missing skill throws here.
  const { resolveDeclaredSkills, decideTaskSkills, buildRequiredSkillsPrompt } = await import('@/skills/required-skills');
  const declaredSkills = overrides?.skillIds?.length ? await resolveDeclaredSkills(overrides.skillIds, context.userId) : [];
  const requiredIds = new Set(declaredSkills.map((skill) => skill.id));
  let decided: Awaited<ReturnType<typeof decideTaskSkills>> = [];
  try {
    const { discoverSkillIds } = await import('@/skills/discovery');
    const { getSkillRegistry } = await import('@/skills/registry');
    // Skill assignments stay ROLE-keyed ('coding', 'research', …) after the
    // topic consolidation — the model lane ('agents') says nothing about which
    // domain skills fit, the role does.
    // The user's learned skills are candidates too, except in a space
    // (docs/plans/learning-notes-and-skill-discovery.md).
    const discoveredIds = await discoverSkillIds({
      topic: agentRole,
      message: task,
      userId: context.userId,
      inSpace: !!context.space,
    });
    if (overrides?.decideSkills) {
      const candidates = (await getSkillRegistry().getByIds(discoveredIds.filter((id) => !requiredIds.has(id)), context.userId))
        .filter((skill) => !skill.archivedAt);
      // `getByIds` does not keep the ranking; discovery's order is the ranking.
      const rank = new Map(discoveredIds.map((id, i) => [id, i]));
      candidates.sort((a, b) => (rank.get(a.id) ?? 0) - (rank.get(b.id) ?? 0));
      decided = await decideTaskSkills(task, agentRole, candidates);
      for (const skill of decided) requiredIds.add(skill.id);
    }
    // A skill loaded in full is not listed again in the index.
    const expertSkillIds = new Set<string>([...expertSkillIdsOuter, ...requiredIds]);
    const noveltopicIds = discoveredIds.filter((id) => !expertSkillIds.has(id));
    if (noveltopicIds.length > 0) {
      topicSkillFragment = await getSkillRegistry().buildPromptSummary(noveltopicIds, context.userId);
    }
    coreLogger.debug(
      {
        topic: agentRole,
        discoveredSkillCount: discoveredIds.length,
        afterDedupe: noveltopicIds.length,
      },
      'Injected topic-assigned skills',
    );
  } catch (err) {
    // Fail loud: topic-skill injection shouldn't throw under normal
    // operation. Previously debug-level — promoted to error so misconfigs
    // (e.g. DB offline, schema drift) surface in logs.
    coreLogger.error(
      { err, topic: agentRole },
      'Topic skill injection failed — worker runs WITHOUT topic skills',
    );
  }
  if (requiredIds.size > 0) {
    requiredSkillFragment = await buildRequiredSkillsPrompt([...requiredIds], context.userId);
    overrides?.onSkills?.({ declared: declaredSkills.map(({ id, name }) => ({ id, name })), decided });
  }

  const finalModel = overrides?.model || expertModel || routing.model;
  if (!finalModel) {
    throw new Error(`No model configured for worker role "${agentRole}" (topic "${lane}"). Bind an enabled model to this topic in the Models page.`);
  }
  const finalModelName = overrides?.model ? overrides.modelName : routing.name;

  // `isSmall` above was derived from the topic model (routing.model), but the
  // worker actually runs on finalModel — an override or expert modelPreference
  // can pin a different-sized model. Re-derive smallness against finalModel so
  // the lite prompt (Phase C) and tool-discovery path both key off the model
  // that will actually run. Reused by the tool block below (avoids a 2nd lookup).
  const finalModelEntry = finalModelName
    ? await getModelRegistry().getModel(finalModelName)
    : await getModelRegistry().getModelByModelId(finalModel, { userId: context.userId });
  const finalIsSmall = isSmallModel(
    { modelId: finalModel, metadata: finalModelEntry?.metadata },
    agentCfg.smallModelMaxParams,
  );

  // Small-tier worker: cap the tool surface. Role tool lists are
  // priority-ordered so the core tools survive; the long tail (and MCP
  // meta-tools appended above) is dropped. Skipped for
  // larger models, which keep the full surface. Keyed off `finalIsSmall` (the
  // model that actually runs), not the topic model — an expert modelPreference
  // or override otherwise capped a big model to 7 tools, or handed a small one
  // the full ~12k-token surface.
  if (finalIsSmall) {
    roleTools = applyToolCap(roleTools, agentCfg.smallModelMaxTools, { role: agentRole, modelId: finalModel });
  }

  // Framework capability: a bounded test environment for QA/review, without
  // granting Docker administration. Advertise it in pipeline worker prompts
  // as well as registering it globally; count it in the execution contract.
  if (['qa', 'review'].includes(agentRole) && !overrides?.exactTools) {
    const { buildTestContainerHandlers } = await import('@/tools/test-container');
    roleTools.push(...buildTestContainerHandlers());
  }

  // ── Capability contract (wave 3) ────────────────────────────────
  // Last point where the toolset is still the one the worker will run with,
  // and the first where every subtraction has happened: stage narrowing,
  // capability gating, the read-only strip, and the small-model cap above.
  // A worker that cannot do what the stage is FOR produces a plausible
  // paragraph instead of the work, which the evidence gate then fails after
  // the tokens are spent — so refuse it here, loudly, for free.
  if (overrides?.purpose) {
    const gaps = toolsetGaps(overrides.purpose, roleTools.map((t) => t.name));
    if (gaps.length > 0) {
      throw new Error(
        `Role "${agentRole}" cannot honor this stage's contract: ${gaps.join('; and ')}. ` +
          `Tools available: ${roleTools.map((t) => t.name).join(', ') || '(none)'}. ` +
          `Either give the role the tool, widen the stage's toolIds, or drop the declaration.`,
      );
    }
  }

  const startTime = Date.now();

  // Stable-prefix assembly (docs/plans/llm-prompt-compression.md Phase 2a).
  // Blocks are bucketed by volatility so the prompt is STATIC → SEMI-STATIC →
  // VOLATILE. Providers with automatic prefix caching (OpenAI, DeepSeek, Grok,
  // Gemini, Ollama KV) then get a stable cacheable prefix instead of one busted
  // every turn by the date/memory/git blocks. SECURITY_PREAMBLE stays first (it
  // heads `base`); all user/session-scoped data lands in `volatile`, after any
  // cache breakpoint (security rule 4).
  // Small models get the dense lite role prompt when one exists (Phase C),
  // keyed off finalModel (the model that actually runs), not the topic model.
  // An explicit override (a pipeline stage's own prompt) wins.
  //
  // The role's critical rules are APPENDED, never substituted. They used to sit
  // in the same slot as the expert row's prompt, which was null on every
  // install here — so the slot was empty and the role template won. Moving the
  // rules into that slot made them always truthy and they replaced the template
  // outright: a pipeline-stage worker got its five rules as its ENTIRE system
  // prompt, losing the role instructions and, because the template is what
  // carries it, the SECURITY_PREAMBLE with them. The swarm path always appended;
  // these two now agree.
  const roleTemplate = (finalIsSmall && roleConfig.liteSystemPromptTemplate) || roleConfig.systemPromptTemplate;
  // A caller's own prompt replaces the role template, and with it the
  // guardrail that explains the untrusted envelope around tool results.
  const base = (overrides?.systemPrompt ? withUntrustedGuidance(overrides.systemPrompt) : roleTemplate) + formatCriticalRules(roleConfig.criticalRules ?? []);
  // The role template and the fixed worker guidance below are the same bytes
  // for every user of this install: the install tier (C3), cached as its own
  // unit. A caller's own prompt is not known to be.
  const baseTier = overrides?.systemPrompt ? 'user' : 'install';
  let armPersonaBlock = '';

  // ── Per-arm persona shadowing (wave 4) ──────────────────────────
  // The host persona has always been root agent-only. An arm the user has
  // bound with `/persona arm <role> <preset>` speaks in that preset's voice
  // instead; every other arm is untouched and carries no persona block at all,
  // so this costs nothing until it is switched on.
  //
  // Placed like the root agent's block (`root-runner.ts`): after the install
  // tier, as the first user-tier block — it is this user's binding, and in
  // front of the role prompt it made every byte behind it per-user. The
  // security preamble still opens the prompt (DESIGN.md rule #6). STATIC — it
  // changes only when the binding does, so it belongs in the cacheable prefix.
  try {
    const { resolvePersonaForArm } = await import('@/core/personas/resolver');
    const armPersona = await resolvePersonaForArm(context.userId, agentRole);
    if (armPersona) {
      armPersonaBlock = asTrailingBlock(armPersona.promptBlock);
      coreLogger.info(
        { role: agentRole, persona: armPersona.presetId },
        'Arm persona applied — this worker speaks in a shadowed voice',
      );
    }
  } catch (err) {
    // A persona is decoration; a worker that cannot resolve one still works.
    coreLogger.warn({ err, role: agentRole }, 'Arm persona resolve failed — worker runs without one');
  }

  const staticParts: string[] = [base];
  const semiStaticParts: string[] = [];
  const volatileParts: string[] = [];

  // Inject current date/time context so agents know "today" (VOLATILE)
  volatileParts.push(`\n\nCURRENT DATE/TIME: ${formatDateTimeContext(new Date())}`);

  // Append topic-assigned skills (e.g. caveman mode). VOLATILE, not static:
  // in hybrid mode discoverSkillIds ranks skills against the per-task MESSAGE,
  // so this fragment changes spawn-to-spawn. Injected into staticParts it sat
  // mid-prefix and silently busted the Phase 2a prefix cache (and shifted the
  // Anthropic breakpoint) for every hybrid-skill worker. It must land after
  // the CURRENT DATE marker (the explicit-cache split point), hence pushed
  // after the date line above.
  if (requiredSkillFragment) volatileParts.push(requiredSkillFragment);
  if (topicSkillFragment) {
    volatileParts.push('\n\n# Topic Skills\n' + topicSkillFragment);
  }
  // Determine if this is a dev mode session
  const session = planSession;
  const sessionCtx = session?.context as import('@/db/schema/sessions').SessionContext | undefined;
  // Personal memories and profile facts never reach a worker of a space,
  // room or group session (D10, I7): the same audience the root turn reads.
  const audience = await sessionAudience(session);
  // No dev-mode project root in a space: its workers work in the space's files.
  const environment = executionEnvironmentFor(context);
  const isDevMode = !context.space && (!!environment || sessionCtx?.devMode === true) && !!(sessionCtx?.projectPath ?? environment?.roots[0]);
  const devProjectPath = isDevMode ? (context.metadata.projectPath as string | undefined) ?? sessionCtx?.projectPath ?? environment?.roots[0] : undefined;

  // Inject the curated AGENTS.md guide and maintenance instruction.
  // AGENTS.md (https://agents.md) is the universal project guide other agent
  // tools also honour, so a single curated file serves every agent.
  const AGENTS_MD_INSTRUCTION = `\n\nPROJECT GUIDE — AGENTS.md:
Each repository carries a curated AGENTS.md at its root (the universal agent guide). Before working in a repo, read its AGENTS.md to understand structure, stack, key files, and commands. In a multi-repo workspace, read the AGENTS.md of EACH repo you touch.
Treat AGENTS.md as a curated guide, not a changelog: keep it concise and durable (structure, entry points, frameworks, key files, build/test/lint/run commands, conventions). Update it ONLY when you learn something structurally important that future agents need — never dump raw task output or per-run history into it (run history is tracked separately).
If a repo has no AGENTS.md and you have mapped it out, you may create one at its root.`;

  // The curated guide applies to dev-mode sessions (explicit project link).
  // Non-dev sessions read per-repo AGENTS.md on demand via the instruction above.
  // Instruction text is static; the loaded AGENTS.md guide is per-project (semi-static).
  staticParts.push(AGENTS_MD_INSTRUCTION);
  if (devProjectPath) {
    context.metadata.projectPath = devProjectPath;
    const agentsGuide = environment?.backend === 'ssh' ? null : await loadAgentsMd(devProjectPath);
    if (agentsGuide) {
      const projectName = sessionCtx?.projectName || devProjectPath.split(/[/\\]/).pop() || 'project';
      // Bound this per-section injection in TOKENS (Phase 5 item 2). Budget ≈
      // the existing 8000-char cap, so prose guides pass through unchanged; only
      // token-dense guides (which a char cap under-bounds) get trimmed.
      const bounded = truncateToTokens(agentsGuide, AGENTS_MD_GUIDE_TOKEN_BUDGET);
      semiStaticParts.push(`\n\n--- AGENTS.md (${projectName}) ---\n${bounded}`);
    }
  }

  // Inject git status/diff for code-aware roles (gives agents awareness of pending changes)
  const GIT_AWARE_ROLES = new Set(['coding', 'review', 'devops', 'security', 'qa']);
  if (GIT_AWARE_ROLES.has(agentRole) && environment?.backend !== 'ssh') {
    const git = await gitContextSection(devProjectPath || getConfig().workspace?.rootPath || process.cwd());
    if (git) volatileParts.push(git);
  }

  // Inject user profile context + related profiles for people-related queries
  // (the `people` module's, docs/MODULES.md).
  if (context.userId && !audience.personalProfileOff && isJobOn('profile-context')) {
    try {
      const { ProfileRepository } = await import('@/db/repositories/profile-repository');
      const profileRepo = new ProfileRepository();

      // Always inject the user's own profile
      const userProfile = await profileRepo.findUserProfile(context.userId);
      if (userProfile && (userProfile.facts as ProfileFact[])?.length > 0) {
        const facts = (userProfile.facts as ProfileFact[]).map(f => `- ${f.key}: ${f.value}`).join('\n');
        volatileParts.push(`\n\nUSER CONTEXT:\nName: ${userProfile.name}\n${facts}`);
      }

      // For people-related queries, search for relevant profiles and inject matches.
      // Seed useful profile context before the first turn; workers can retrieve
      // further details through their registered profile tools.
      const peoplePatterns = /\b(who is|wife|husband|partner|mother|father|mom|dad|boss|friend|brother|sister|family|birthday|address|phone|email of|tell me about|remember|my dog|my cat|my pet|company|organization)\b/i;
      if (peoplePatterns.test(task)) {
        // Extract search terms — strip common question words to get the relevant noun
        const searchTerms = task
          .replace(/\b(who is|what is|tell me about|what's|do you know about|my)\b/gi, '')
          .trim()
          .split(/\s+/)
          .filter(w => w.length > 2 && !/^(the|and|for|with)$/i.test(w));

        const matchedProfiles = new Map<string, Awaited<ReturnType<typeof profileRepo.search>>[0]>();
        // Search for each meaningful term, and for relationship keywords
        // directly (wife, husband, etc.) — independent lookups, run together.
        // Merged in the same order as before, so a later term still wins.
        const relationshipMatch = task.match(/\b(wife|husband|partner|mother|father|mom|dad|boss|brother|sister|son|daughter)\b/i);
        const terms = [...searchTerms.slice(0, 3), ...(relationshipMatch ? [relationshipMatch[1]] : [])];
        const searches = await Promise.all(terms.map((term) => profileRepo.search(context.userId, term)));
        for (const results of searches) {
          for (const p of results) matchedProfiles.set(p.id, p);
        }

        const relevant = [...matchedProfiles.values()].filter(p => p.id !== userProfile?.id).slice(0, 5);
        if (relevant.length > 0) {
          const profileTexts = relevant.map(p => {
            const facts = (p.facts as ProfileFact[]) || [];
            const factsStr = facts.map(f => `  - ${f.key}: ${f.value}`).join('\n');
            return `**${p.name}** (${p.category || 'person'})${p.relationship ? ` — ${p.relationship}` : ''}\n${factsStr}`;
          });
          volatileParts.push(`\n\nRELEVANT PROFILES:\n${profileTexts.join('\n\n')}`);
        }
      }
    } catch (err) { coreLogger.error({ err }, 'silent failure in worker-spawner'); }
  }

  // Prior swarm activity this session — so a freshly-spawned worker sees what
  // its siblings already completed (which calls/messages/actions ran and how
  // they ended) and doesn't blindly repeat them or re-notify the user about the
  // same thing. Terminal siblings only (self is still 'running'); best-effort.
  try {
    const { swarmNodeRepository } = await import('@/core/swarm/node-repository');
    const priorNodes = await swarmNodeRepository.findByRootSession(context.sessionId);
    // Sessions are reused per (user, channel) with NO TTL, so findByRootSession
    // spans every past turn in this channel. Keep only the current turn's
    // siblings via a recency window — otherwise a stale action from an earlier,
    // unrelated request could make this worker wrongly skip a genuinely new one.
    const RECENT_WINDOW_MS = 15 * 60_000;
    const now = Date.now();
    const done = priorNodes
      .filter(n => n.taskBriefPreview && n.status !== 'running'
        && now - new Date(n.createdAt).getTime() < RECENT_WINDOW_MS)
      .slice(0, 8); // newest-first from the repo
    if (done.length > 0) {
      const lines = done.map(n => {
        const brief = String(n.taskBriefPreview).replace(/\s+/g, ' ').slice(0, 200);
        const out = n.result && typeof n.result === 'object'
          ? String((n.result as { output?: unknown }).output ?? '')
          : '';
        const outStr = out ? ` → ${out.replace(/\s+/g, ' ').slice(0, 200)}` : '';
        return `- [${n.role}, ${n.status}] ${brief}${outStr}`;
      });
      volatileParts.push(`\n\nPRIOR ACTIONS THIS SESSION (sibling agents already ran these — do NOT repeat completed work, re-send the same message, or re-notify the user about the same thing):\n${lines.join('\n')}`);
    }
  } catch (err) { coreLogger.warn({ err }, 'prior-actions context injection failed'); }

  // Inject workspace context
  if (isDevMode && devProjectPath) {
    // Dev mode: workspace is the specific project
    let workspaceHint = `\n\nWORKSPACE CONSTRAINT: You are working in the project at ${devProjectPath}.`;
    workspaceHint += ` Focus your work within this directory. Do not browse parent directories or unrelated projects unless the task explicitly requires it.`;
    const octiRoot = resolve(process.cwd());
    if (devProjectPath !== octiRoot) {
      workspaceHint += `\nOCTIPUS PROJECT: ${octiRoot}`;
    }
    workspaceHint += `\nPLUGINS: a plugin you write is a plugin package in your workspace (e.g. my-plugins/<name>/, docs/PLUGIN-PACKAGES.md), never inside the Octipus project at ${octiRoot}.`;
    if (/\s/.test(octiRoot) || /\s/.test(devProjectPath)) {
      workspaceHint += `\nIMPORTANT: Paths contain spaces — ALWAYS wrap them in double quotes in shell commands (e.g. \`chmod +x "${devProjectPath}/file.sh"\`). Unquoted, the shell splits on spaces and the command fails.`;
    }
    semiStaticParts.push(workspaceHint);
  } else {
    // Normal mode: global workspace.
    // Advertise the SAME root the filesystem sandbox enforces. `WorkspaceFS.forAgent`
    // nests every workspace under `<rootPath>/users/<uid>/workspaces/<workspace>/files`;
    // advertising the flat `config.workspace.rootPath` here pointed agents at a path
    // outside their own sandbox ("outside allowed workspace directories" on absolute
    // calls). `.root` is a pure path computation — no filesystem side effects.
    const config = getConfig();
    const workspaceRoot = WorkspaceFS.forAgent(context).root;
    // A space allows no extra paths (`WorkspaceFS.forSpace`).
    const additionalPaths = context.space ? [] : config.workspace.additionalPaths?.map((p: string) => resolve(p)).filter(Boolean) || [];
    let workspaceHint = `\n\nWORKSPACE CONSTRAINT: You are working in the project at ${workspaceRoot}.`;
    if (additionalPaths.length > 0) {
      workspaceHint += ` Additional allowed paths: ${additionalPaths.join(', ')}.`;
    }
    workspaceHint += ` Focus your work within these directories. Do not browse parent directories or unrelated projects unless the task explicitly requires it.`;
    const octiRoot = resolve(process.cwd());
    if (workspaceRoot !== octiRoot) {
      workspaceHint += `\nOCTIPUS PROJECT: ${octiRoot}`;
    }
    workspaceHint += `\nPLUGINS: a plugin you write is a plugin package in your workspace (e.g. my-plugins/<name>/, docs/PLUGIN-PACKAGES.md), never inside the Octipus project at ${octiRoot}.`;
    if (/\s/.test(workspaceRoot) || /\s/.test(octiRoot)) {
      workspaceHint += `\nIMPORTANT: Paths contain spaces — ALWAYS wrap them in double quotes in shell commands (e.g. \`chmod +x "${workspaceRoot}/project/file.sh"\`). Unquoted, the shell splits on spaces and the command fails.`;
    }
    semiStaticParts.push(workspaceHint);
  }

  // Memory-redesign Phase D — surface role-scoped long-term memory.
  // Filter is OR(NULL, role) so this also picks up globally-scoped
  // facts. Auto-no-op when the memories table is empty or memory
  // extraction has not been wired by the operator. Never in a space, room or
  // group session (`sessionAudience`).
  if (context.userId && !audience.personalMemoryOff) {
    try {
      const { retrieveForContext, renderMemoriesBlock } = await import('@/core/memory');
      const memRows = await retrieveForContext({
        userId: context.userId,
        agentScope: agentRole,
        workspaceId: context.workspaceId ?? null,
        // Coarse candidate cap; renderMemoriesBlock trims to a token budget.
        limit: 20,
        // The worker's own brief, so a large corpus is ranked against the job
        // this specialist was actually spawned to do.
        query: `${task}\n${input}`,
      });
      const memBlock = renderMemoriesBlock(memRows);
      if (memBlock) volatileParts.push(memBlock);
    } catch (err) {
      coreLogger.debug({ err, role: agentRole }, 'specialist memory injection skipped (non-fatal)');
    }
  }

  // Context hooks (docs/CONTEXT-HOOKS.md), against the worker's own brief: a
  // specialist or role agent gets the knowledge base and notes nearest its
  // job without having to think of searching. Same audience rule as the root
  // (`contextForAgentStart`).
  const { contextForAgentStart } = await import('@/core/context-hooks');
  const hooks = await contextForAgentStart({
    event: 'worker_start', userId: context.userId, workspaceId: context.workspaceId ?? null,
    sessionId: context.sessionId, space: context.space, query: input ? `${task}\n${input}` : task, role: agentRole, audience,
    // The spawn below can still refuse: the passages count as read once the worker exists (`bindTurnToAgent`).
    accessOnStart: true,
  });
  if (hooks.text) volatileParts.push(hooks.text);
  const contextTurn = hooks.turn;
  open.turn = contextTurn;
  // Turn context of plugin packages (docs/PLUGIN-PACKAGES.md#context), against the same brief and audience rule.
  if (isRealUserId(context.userId) && !audience.shared && !audience.contentStorageOff) {
    const { runPluginContexts } = await import('@/plugins/packages/contributions/context');
    const { inheritScope } = await import('./context');
    const plugins = await runPluginContexts({
      userId: context.userId, sessionId: context.sessionId, role: agentRole,
      query: input ? `${task}\n${input}` : task, scope: inheritScope(context),
    });
    if (plugins.text) volatileParts.push(plugins.text);
  }

  // Workers must return results to the root agent, not message the user directly (STATIC)
  staticParts.push(`\n\nIMPORTANT: You are a worker agent. Return your findings and results as plain text in your final response — the rootAgent handles all user communication. Just do your task and respond with the result.\nDo NOT use messaging tools (send_to_user, send_channel_message) to contact the user. <!-- module:channels -->`);
  // Worker guidance, kept out of SECURITY_PREAMBLE (DESIGN.md rule #6): its
  // rule 8 is about the answer, and a stage that read it as "stop at the first
  // failed probe" reported a stop as its work (#16).
  staticParts.push(`\n\nVISIBLE PLAN: get_work_plan/update_work_plan belong to the root coordinator. Record decisions and verification evidence in your handoff and contract; the pipeline synchronizes its items to the visible plan. Do not call unavailable visible-plan tools. Reuse toolchain versions and availability checks recorded by earlier stages of this run unless code or dependencies changed, or the earlier evidence failed.\n\nRECOVERING FROM YOUR OWN PROBES: a guessed path that does not exist, a helper binary that is not installed, or an exploratory command that exits non-zero is something to recover from — list or search for the real path, use an available alternative, re-run — and keep working. Report something as unavailable only when what the task needs truly is; never invent the result of a call that failed.`);

  // Knowledge-tool roles: point them at on-demand local product help so
  // "how do I set up / configure / connect X" questions are answered from
  // the shipped manual instead of a guess. Small models get the leaner
  // surface (they tend to misfire on extra tool guidance).
  if (!finalIsSmall && roleTools.some((t) => t.toolId === 'knowledge')) {
    staticParts.push(`\n\nPRODUCT DOCS: Octipus's bundled manual is available locally without embeddings or a model. For questions about setting up, configuring or using Octipus, call search_product_docs, then read_product_doc for the relevant file and lines. Answer from those sources and cite the file.\nsearch_knowledge is for the user's knowledge, not product help. <!-- cap:embedding -->`);
  }

  // Prompt sections of enabled plugin packages for this role
  // (docs/PLUGIN-PACKAGES.md#prompt-sections): static, the same for every user.
  for (const section of pluginPromptSections(agentRole)) staticParts.push(section.text);

  // CLI workers advertise their actual run-scoped handlers at launch. Do not
  // promise the standalone admin MCP catalog or invented octipus_* aliases.

  // Assemble the stable prefix: STATIC (cacheable) → SEMI-STATIC → VOLATILE.
  // Ordering within a tier is unchanged; only cross-tier position moves. The
  // last static index is the natural cache breakpoint for explicit-cache
  // providers (Phase 2b).
  //
  // Through the typed builder (prompt-builder.ts): it refuses a static block
  // that carries the date marker. The pipeline run-scope block used to be
  // appended AFTER the volatile tail, so it rode in the per-turn part instead
  // of the cacheable prefix every stage of the run shares; it is session tier.
  const pipelineScope = typeof context.metadata?.pipelineId === 'string'
    ? '\n\nRun profile scope: always pass an explicit absolute cwd to shell__run; the actual directory must remain in an approved repository. Read pipelineApproval.executionScope from get_cli_run_context. With executionScope=run, the owner approved shell work, new scripts, remote deployment, cleanup, verification and network/credential use for this run: no command list or new per-command consent is needed. Do not infer missing approval from an empty or absent commands list. Only executionScope=commands uses the legacy pipelineApproval.commands allowlist. Existing DENY rules, filesystem and shared-workspace restrictions remain authoritative. Historical refusals are not fresh decisions after a profile repair: use the current permission check and actual execution result. A policy refusal is not a process failure or missing environment.\n\nPipeline approval gates: request_user_approval and coordinator plan updates are not stage tools. If the item asks for user approval, return a handoff with blockedOnDecision: {itemId, question, options?}, using the current item id or a pending decision item. Include the tested change and evidence. The coordinator presents the approval and parks the stage; do not probe unavailable tools or call this an environment block. For a future date, return deferredUntil (ISO timestamp) and deferredReason instead of manufacturing edits.'
    : '';
  const prompt = new PromptBuilder();
  // The base and the fixed guidance are one tier (install, unless a caller
  // supplied the prompt); the arm persona follows them as the user tier.
  for (const part of staticParts) prompt.add(baseTier, 'worker-static', part);
  prompt.add('user', 'arm-persona', armPersonaBlock);
  for (const part of semiStaticParts) prompt.add('session', 'worker-semi-static', part);
  prompt.add('session', 'pipeline-scope', pipelineScope);
  for (const part of volatileParts) prompt.add('turn', 'worker-volatile', part);
  const systemPrompt = prompt.build();

  // What did we just build? Measured per section so an over-long prompt names
  // its own biggest contributor instead of just reporting a total.
  logPromptComposition(
    {
      role: agentRole,
      model: finalModel,
      isSmall: finalIsSmall,
      toolCount: roleTools.length,
      toolSchemaTokens: estimateToolSchemaTokens(roleTools),
    },
    { static: staticParts, semiStatic: [...semiStaticParts, ...(pipelineScope ? [pipelineScope] : [])], volatile: volatileParts },
  );

  // ── Swarm wiring (pipeline stages) ──────────────────────────────
  // When a parent swarm node is supplied (currently only by pipeline
  // stages), register this worker in the swarm tree and hand it the
  // `spawn_child` meta-tool so it can fan out to subagents. The stage's
  // own AgentNode carries a placeholder id that is mutated to the real
  // worker id once `agentManager.spawn` returns; `createSpawnChildTool`
  // closes over the node by reference, so the tool sees the real id by
  // the time it can be invoked.
  let stageNode: AgentNode | null = null;
  let stageDelegation: ReturnType<typeof createStageDelegation> | undefined;
  if (overrides?.swarmParent) {
    const lvl = getLevelDefault(1);
    stageNode = {
      id: '__pending__',
      rootSessionId: overrides.swarmParent.rootSessionId,
      userId: context.userId,
      parentNodeId: overrides.swarmParent.id,
      kind: 'agent',
      depth: 1,
      role: agentRole,
      topicPath: overrides.swarmParent.topicPath,
      subtopic: overrides.swarmParent.subtopic,
      model: finalModel,
      budget: {
        tokens: { cap: Math.min(lvl.tokens,maxTokenBudget??Infinity), used: 0 },
        wallClockMs: { cap: Math.min(lvl.wallMs, roleConfig.limits?.maxWallClockMs ?? Number.POSITIVE_INFINITY), startedAt: Date.now() },
        fanOut: { cap: lvl.fanOut, used: 0 },
        depth: 1,
      },
      allowedToolIds: new Set(roleTools.map((t) => t.toolId ?? t.name)),
      signal: overrides.swarmParent.signal ?? agentManager.get(overrides.swarmParent.id)?.getAbortSignal() ?? new AbortController().signal,
    };
    stageNode.allowedToolIds.add('spawn_child');
    try {
      // `weakModel`, not `lite`: the tier gates the role-fit rewrite without
      // switching this worker to the flat spawn schema.
      //
      // `finalIsSmall`, not `isSmall` — the same distinction the lite prompt and
      // tool-discovery path already make above. `isSmall` came from the TOPIC
      // model; this worker runs on `finalModel`, which an override or an
      // expert's `modelPreference` can pin to a different size. Keying off the
      // topic would hand the keyword table a capable model's deliberate role
      // choice, which is precisely the inversion being removed elsewhere.
      stageDelegation = createStageDelegation(stageNode, finalIsSmall);
      roleTools.push(...stageDelegation.tools);
    } catch (err) {
      coreLogger.error({ err, role: agentRole }, 'Failed to inject spawn_child for pipeline stage — stage runs without subagent spawning');
    }
  }

  // Lazy tool discovery (docs/plans/lazy-tool-discovery.md). Decided here, after
  // roleTools is fully assembled (spawn_child injected
  // above), where model + size are known — agent-worker never re-derives it.
  // The per-request tool-schema payload only hurts local Ollama (each request
  // re-prefills the schemas on the iGPU; no cross-request server-side prompt
  // caching). Remote providers prefix-cache the tool block cheaply and tool-call
  // more reliably, so they stay on the proven full-schema path. Small models
  // chain multi-step discovery poorly and already get the heaviest trims, so
  // they keep the capped full-schema path above.
  let toolAdvertisement: import('@/core/agent-base').ToolAdvertisement = { mode: 'full' };
  let workerTools = roleTools;
  // Smallness is judged on finalModel (line 932) only — gating on the topic
  // model here as well skipped lazy discovery for a big Ollama worker whose
  // topic tier happened to be small, handing it the full ~12k schema.
  // Same per-message selection the root does, against the child's brief: a qa
  // child sent to check one file has no more use for the notes toolbox than the
  // root did. Shrinks the role's list only, fails open, and everything dropped
  // stays registered and discoverable. See tool-intent.ts.
  const workerCoreToolIds = roleConfig.coreToolIds === undefined
    ? undefined
    : selectCoreToolIds(task, roleConfig.coreToolIds);
  if (roleConfig.coreToolIds !== undefined) {
    try {
      // finalIsSmall / finalModelEntry hoisted above (re-derived against the
      // actual finalModel, which an expert modelPreference can pin small).
      if (
        shouldUseLazyDiscovery({
          hasCoreToolIds: roleConfig.coreToolIds !== undefined,
          isSmallModel: finalIsSmall,
          supportsTools: finalModelEntry?.supportsTools === true,
          enabled: getConfig().agent.lazyToolDiscovery,
        })
      ) {
        const { splitRoleTools } = await import('./tool-split');
        const { buildToolDiscoveryHandlers } = await import('@/tools/tool-discovery');
        const { longTail } = splitRoleTools(roleTools, workerCoreToolIds ?? roleConfig.coreToolIds);
        const discoveryHandlers = buildToolDiscoveryHandlers(roleTools);
        if (discoveryHandlers.length > 0) {
          // Register ALL role tools + the discovery meta-tools (dispatch must
          // keep working); only advertisement shrinks (filtered in agent-worker).
          workerTools = [...roleTools, ...discoveryHandlers];
          toolAdvertisement = { mode: 'lazy', coreToolIds: workerCoreToolIds ?? roleConfig.coreToolIds };
          // Keep the meta-tools grantable to any children this stage spawns
          // (child tools = parent.allowedToolIds ∩ childRoleTools).
          stageNode?.allowedToolIds.add('tool_discovery');
          coreLogger.info(
            {
              role: agentRole,
              model: finalModel,
              coreCount: roleTools.length - longTail.length,
              longTailCount: longTail.length,
              coreToolIds: workerCoreToolIds,
              roleCoreToolIds: roleConfig.coreToolIds,
            },
            'Lazy tool discovery enabled for worker',
          );
        }
      }
    } catch (err) {
      coreLogger.warn({ err, model: finalModel, role: agentRole }, 'Lazy tool discovery gate skipped (non-fatal) — using full schema');
    }
  }

  // Images the task names (an attachment, a screenshot, a generated image) go
  // to a child whose model reads images as images; a blind child gets the
  // paths in its task and vision__view_image (docs/MEDIA.md).
  const childMedia = await mediaNamedIn(`${task}\n${input}`, context, finalModelEntry);
  const { bindTurnToAgent } = await import('@/core/context-hooks');
  const worker = await agentManager.spawn({
    attended: context.attended ?? false,
    sessionId: context.sessionId,
    userId: context.userId,
    // A parallel pipeline lane's stage never takes the last slot (kept for chat).
    ...(typeof context.metadata?.pipelineLane === 'string' ? { keepChatSlot: true } : {}),
    // Workspace, space, trigger and funding: the parent's, unchanged.
    ...inheritScope(context),
    topic: lane,
    model: finalModel,
    modelName: finalModelEntry?.name,
    role: agentRole,
    systemPrompt,
    sharedPrefix: prompt.installPrefix(),
    tools: workerTools,
    toolAdvertisement,
    parentAgentId: overrides?.swarmParent?.id,
    parentSignal: overrides?.swarmParent ? overrides.swarmParent.signal ?? agentManager.get(overrides.swarmParent.id)?.getAbortSignal() : undefined,
    maxTokenBudget,
    // The pipeline puts `pipelineId`/`nodeKey` on the stage context; without
    // forwarding them the agent's own metadata is empty and the `plan` tool
    // answers "Not running inside a pipeline" — which silently disables every
    // `producesPlan`/`loopOverPlan` (foreach) stage.
    // The caller's role chain rides along: the egress policy judges the worker under every ancestor's role too.
    contextMetadata: withEgressRoleChain(pipelineMetadata(context.metadata, { planMode: planModeWorker, userMedia: childMedia }), context),
  });

  const workerId = worker.getContext().id;
  overrides?.onWorkerSpawned?.(workerId);
  bindTurnToAgent(contextTurn, workerId);

  // ── Register stage in swarm_nodes + announce on hub ──
  if (stageNode && overrides?.swarmParent) {
    stageDelegation?.bind(worker);
    stageNode.id = workerId;
    stageNode.signal = worker.getAbortSignal();
    stageNode.ownTokenUsage = () => worker.getBillableTokens();
    const brief = `${task}\n${input}`.slice(0, 4000);
    const briefHash = taskFingerprint({
      originalUserRequest: task,
      topicPath: stageNode.topicPath,
      parentSummary: input,
      taskBrief: task,
      constraints: [],
      inputArtifacts: [],
      expectedOutput: { shape: 'summary', maxTokens: 2000 },
      forbidden: [],
    });
    try {
      await swarmNodeRepository.create({
        id: workerId,
        rootSessionId: overrides.swarmParent.rootSessionId,
        userId: context.userId,
        workspaceId: context.workspaceId ?? null,
        parentNodeId: overrides.swarmParent.id,
        depth: 1,
        kind: 'agent',
        role: agentRole,
        expertId: null,
        topicPath: stageNode.topicPath,
        subtopic: stageNode.subtopic ?? null,
        model: finalModel,
        status: 'running',
        tokenCap: stageNode.budget.tokens.cap,
        wallClockCapMs: stageNode.budget.wallClockMs.cap,
        fanOutCap: stageNode.budget.fanOut.cap,
        briefHash,
        taskBriefPreview: brief,
        spawnMode: 'await',
      });
      // Same durable start bracket a swarm child gets: the node row is what the
      // orphan reaper and cascade-cancel resolve this worker through, the
      // ledger `spawn` event is what replay and the boot reconcile key off.
      // Neither is best-effort — a stage worker nothing can account for is
      // worse than a stage that fails here.
      await getSwarmLedger().recordSpawn({
        rootSessionId: overrides.swarmParent.rootSessionId,
        nodeId: workerId,
        parentNodeId: overrides.swarmParent.id,
        topicPath: stageNode.topicPath,
        role: agentRole,
        depth: 1,
      });
    } catch (err) {
      coreLogger.error(
        { err, workerId },
        'Could not record the stage worker start — failing the stage rather than running it unrecorded',
      );
      agentManager.stop(workerId, { cascade: true });
      // If the node row landed and the ledger event did not, the row would sit
      // `running` with nothing to close it but the age-based reaper.
      await swarmNodeRepository
        .cancelIfRunning(workerId, 'spawn_not_recorded')
        .catch((cancelErr: unknown) =>
          coreLogger.error({ err: cancelErr, workerId }, 'Failed to cancel the unrecorded stage node row'),
        );
      throw err instanceof Error ? err : new Error(String(err));
    }

    // Announcement and mirroring, OUTSIDE the durable bracket. Both are
    // best-effort by nature, and a throwing event subscriber inside the bracket
    // would cancel a node row that WAS recorded and fail the stage over
    // telemetry. Matches SwarmSpawner, which brackets only create + recordSpawn.
    getGatewayHub().publishEvent({
      type: 'swarm.node_spawned',
      source: `swarm:${overrides.swarmParent.id}`,
      userId: context.userId,
      sessionId: overrides.swarmParent.rootSessionId,
      payload: {
        rootSessionId: overrides.swarmParent.rootSessionId,
        nodeId: workerId,
        parentNodeId: overrides.swarmParent.id,
        kind: 'agent',
        depth: 1,
        topicPath: stageNode.topicPath,
        subtopic: stageNode.subtopic,
        role: agentRole,
        model: finalModel,
        budget: stageNode.budget,
        taskBriefPreview: brief.slice(0, 200),
        retryAttempt: 0,
      },
    });
    // Backfill agents.parentAgentId + swarmNodeId so the agents table
    // mirrors the link (same as SwarmSpawner.backfillAgentLink).
    try {
      const { agentRepository } = await import('@/db/repositories/agent-repository');
      const { getDb } = await import('@/db/postgres');
      const { agents } = await import('@/db/schema/agents');
      const { eq } = await import('drizzle-orm');
      // Small delay so the agent row exists before we update it.
      setTimeout(async () => {
        try {
          const existing = await agentRepository.findById(workerId);
          if (!existing) return;
          await getDb()
            .update(agents)
            .set({ parentAgentId: overrides.swarmParent!.id, swarmNodeId: workerId })
            .where(eq(agents.id, workerId));
        } catch (err) {
          coreLogger.debug({ err, workerId }, 'pipeline stage backfillAgentLink skipped');
        }
      }, 25);
    } catch (err) {
      coreLogger.debug({ err }, 'pipeline stage backfillAgentLink import failed');
    }
  }

  deps.emit({
    type: 'worker_spawned',
    sessionId: context.sessionId,
    userId: context.userId,
    data: { workerId, role: agentRole, model: finalModel, parentAgentId: overrides?.swarmParent?.id ?? context.id, stageName: (context as any).stageName },
    timestamp: new Date(),
  });

  try {
    const baseMessage = input
      ? `${task}\n\n--- Context from previous steps ---\n${input}`
      : task;

    // Does the task's subject exist? A pipeline stage handed prose about a file
    // that is not in the workspace created the file and worked on that instead,
    // and the QA stage downstream certified the fabrication (see
    // `core/premise.ts`). Cheap, stated as fact, never blocking.
    const premise = environment?.backend === 'ssh' ? undefined : premiseNoteFor(baseMessage, premiseRoots(context, isDevMode ? devProjectPath : undefined));
    const workerMessage = premise ? `${baseMessage}\n\n${premise}` : baseMessage;

    const onPartial = overrides?.onPartialOutput;
    const progress = onPartial ? setInterval(() => { const text = worker.getPartialOutput(); if (text) onPartial(text); }, 15_000) : undefined;
    const result = await worker.run(workerMessage).finally(() => clearInterval(progress));
    const durationMs = Date.now() - startTime;
    overrides?.onCounters?.(await stageCounters(worker, overrides?.swarmParent ? workerId : null));
    // Spend, not context volume — onTokens feeds pipeline budget pools.
    // A pipeline stage's report IS the next stage's input, so a fragment of a
    // cut-off turn cannot be allowed to stand in for one. Measured: a Testing
    // stage "reported" 95 characters ending mid-sentence, and the pipeline
    // carried on to Code Review with that as the account of the test run.
    //
    // Scoped to swarm-parented workers (i.e. pipeline stages) on purpose — in
    // chat, a truncated answer is still worth showing the user, who can see it
    // is cut off and ask again. Nobody is reading a stage handoff.
    if (overrides?.swarmParent && worker.wasTruncated()) {
      throw new Error(
        `Worker output was truncated mid-turn (${String(result ?? '').length} chars). ` +
          `The model hit its token limit before finishing, so this report is a fragment, ` +
          `not an account of what happened.`,
      );
    }

    coreLogger.info({
      workerId, role: agentRole, model: finalModel,
      durationMs, iterations: worker.getIteration(),
      totalTokens: worker.getTotalTokens(),
      resultLength: result?.length || 0,
      parentAgentId: context.id,
    }, 'Worker completed');

    const workerResult: WorkerResult = {
      workerId,
      role: agentRole,
      result,
      model: finalModel,
      iterations: worker.getIteration(),
      durationMs,
      totalTokens: worker.getTotalTokens(),
    };

    deps.emit({
      type: 'worker_completed',
      sessionId: context.sessionId,
      userId: context.userId,
      data: workerResult,
      timestamp: new Date(),
    });

    // ── Close out the swarm node for pipeline stages ───
    if (stageNode && overrides?.swarmParent) {
      try {
        await swarmNodeRepository.updateStatus(workerId, {
          status: 'completed',
          tokensUsed: worker.getTotalTokens(),
          result: {
            nodeId: workerId,
            kind: 'agent',
            status: 'ok',
            output: result,
            usedTokens: worker.getTotalTokens(),
            durationMs,
            spawnedChildren: [],
          },
        });
        getGatewayHub().publishEvent({
          type: 'swarm.node_completed',
          source: `swarm:${overrides.swarmParent.id}`,
          userId: context.userId,
          sessionId: overrides.swarmParent.rootSessionId,
          payload: {
            rootSessionId: overrides.swarmParent.rootSessionId,
            nodeId: workerId,
            parentNodeId: overrides.swarmParent.id,
            kind: 'agent',
            depth: 1,
            topicPath: stageNode.topicPath,
            role: agentRole,
            status: 'completed',
            usedTokens: worker.getTotalTokens(),
            durationMs,
          },
        });
        // Closes the bracket. Best-effort on purpose: a dropped terminal
        // leaves the node in-flight, which the next reconcile cancels — the
        // cheap direction to be wrong in.
        await getSwarmLedger().recordTerminal({
          rootSessionId: overrides.swarmParent.rootSessionId,
          nodeId: workerId,
          parentNodeId: overrides.swarmParent.id,
          status: 'completed',
        });
      } catch (err) {
        coreLogger.error({ err, workerId }, 'Failed to update swarm_node on completion');
      }
    }

    closeContextTurn(open, { agentId: workerId, response: result, outcome: 'success' });

    getNotificationService().notify(
      context.userId,
      'agent_complete',
      `Agent "${agentRole}" completed`,
      result.slice(0, 200),
      { workerId, role: agentRole, durationMs },
    ).catch((err: unknown) => coreLogger.error({ err }, 'background task failed in worker-spawner'));

    overrides?.onTokens?.(worker.getBillableTokens());
    return result;
  } catch (error) {
    closeContextTurn(open, { agentId: workerId, outcome: 'error' });
    const partial = worker.getPartialOutput();
    if (partial) overrides?.onPartialOutput?.(partial);
    // Mark the swarm node as failed before delegating to the retry/fallback
    // path. handleWorkerFailure spawns new workers with new IDs — those
    // aren't tied to this swarm_node row, so the row's terminal state must
    // be set here from the original failure.
    if (stageNode && overrides?.swarmParent) {
      const errMsg = (error as Error).message || '';
      try {
        await swarmNodeRepository.updateStatus(workerId, {
          status: errMsg.includes('Permission denied') ? 'denied' : 'tool_error',
          tokensUsed: worker.getTotalTokens(),
          error: errMsg.slice(0, 1000),
        });
        getGatewayHub().publishEvent({
          type: 'swarm.node_completed',
          source: `swarm:${overrides.swarmParent.id}`,
          userId: context.userId,
          sessionId: overrides.swarmParent.rootSessionId,
          payload: {
            rootSessionId: overrides.swarmParent.rootSessionId,
            nodeId: workerId,
            parentNodeId: overrides.swarmParent.id,
            kind: 'agent',
            depth: 1,
            topicPath: stageNode.topicPath,
            role: agentRole,
            status: errMsg.includes('Permission denied') ? 'denied' : 'tool_error',
            error: errMsg.slice(0, 200),
          },
        });
        await getSwarmLedger().recordTerminal({
          rootSessionId: overrides.swarmParent.rootSessionId,
          nodeId: workerId,
          parentNodeId: overrides.swarmParent.id,
          status: errMsg.includes('Permission denied') ? 'denied' : 'tool_error',
        });
      } catch (updateErr) {
        coreLogger.error({ err: updateErr, workerId }, 'Failed to update swarm_node on error');
      }
    }
    return handleWorkerFailure(error as Error, worker, workerId, finalModel, agentRole, roleConfig, lane, task, input, context, startTime, deps, {
      modelName: finalModelEntry?.name,
      systemPrompt,
      sharedPrefix: prompt.installPrefix(),
      tools: workerTools,
      toolAdvertisement,
      planMode: planModeWorker,
      onCounters: overrides?.onCounters,
      onTokens: overrides?.onTokens,
      maxTokenBudget: overrides?.maxTokenBudget,
      signal: overrides?.swarmParent?.signal,
      onWorkerSpawned: overrides?.onWorkerSpawned,
      hasSwarmParent: !!overrides?.swarmParent,
      onWorkerReady: next => {
        stageDelegation?.bind(next);
        if (stageNode) {
          stageNode.id = next.getContext().id; stageNode.signal = next.getAbortSignal();
          stageNode.ownTokenUsage = () => next.getBillableTokens();
        }
      },
      onPartialOutput: overrides?.onPartialOutput,
    });
  }
}

/**
 * What a failure respawn needs to recreate the ORIGINAL worker faithfully:
 * the fully assembled system prompt (expert identity, skills, workspace,
 * memories — not the bare role template) plus the exact tool surface. Without
 * this, retried/fallback workers silently ran as a different, weaker persona.
 */
interface WorkerRespawnContext {
  /** Pipeline retry workers can own detached children under their new agent id. */
  hasSwarmParent?: boolean;
  onWorkerReady?: (worker: Awaited<ReturnType<ReturnType<typeof getAgentManager>['spawn']>>) => void;
  signal?: AbortSignal;
  onWorkerSpawned?: (id: string) => void;
  onPartialOutput?: (text: string) => void;
  /** Row identity of the failed model — the transient retry reruns that exact row. */
  modelName?: string;
  systemPrompt: string;
  /** The install tier of `systemPrompt` (`SpawnOptions.sharedPrefix`). */
  sharedPrefix?: string;
  tools: import('@/core/agent-base').ToolHandler[];
  toolAdvertisement: import('@/core/agent-base').ToolAdvertisement;
  /** The failed worker ran in plan mode; its replacement does too. */
  planMode?: boolean;
  /** Caller's side-effect sink — the respawned worker reports through it too. */
  onCounters?: (counters: import('@/core/swarm/receipt').SideEffectCounters | null) => void;
  /** Caller's token sink. Called once per worker that ran, so a failed attempt
   *  and the retry that followed it are both charged. */
  onTokens?: (tokens: number) => void;
  /** Per-visit cap, re-applied to the respawn — a retry is not a fresh budget. */
  maxTokenBudget?: number;
}

/**
 * Handle worker failure: transient retry (same model) → topic backup model
 * (Topics page "Backup" binding). No implicit CLI-to-API fallback.
 * Exported for tests.
 */
export async function handleWorkerFailure(
  error: Error,
  worker: import('@/core/agent-base').BaseAgentWorker,
  workerId: string,
  failedModel: string,
  agentRole: AgentRole,
  roleConfig: import('./types').RoleConfig,
  /** Model lane the failed worker resolved from (expert topic or role default). */
  lane: string,
  task: string,
  input: string,
  context: AgentContext,
  startTime: number,
  deps: WorkerSpawnerDeps,
  respawnCtx: WorkerRespawnContext,
): Promise<unknown> {
  coreLogger.error({ error, workerId, role: agentRole }, 'Worker agent failed');

  const failedTokens = worker.getTotalTokens();
  // Session token_count is a spend/compaction trigger, not a context meter —
  // credit the billable figure (see AgentWorker.accountedBillableTokens).
  const failedBillable = worker.getBillableTokens();
  // A run that failed still cost what it cost. Charging it is the difference
  // between a budget and a bill for successes only.
  respawnCtx.onTokens?.(failedBillable);
  if (failedBillable > 0) {
    sessionRepository.incrementMessageCount(context.sessionId, failedBillable).catch((err: unknown) => coreLogger.error({ err }, 'background task failed in worker-spawner'));
  }

  const errorMsg = error.message || '';

  // Permission denied → don't retry, don't fallback. Propagate cleanly.
  if (errorMsg.includes('Permission denied')) {
    coreLogger.info({ workerId, role: agentRole }, 'Worker stopped due to permission denial');
    deps.emit({
      type: 'worker_completed',
      sessionId: context.sessionId,
      userId: context.userId,
      data: { workerId, role: agentRole, status: 'denied', totalTokens: failedTokens, durationMs: Date.now() - startTime },
      timestamp: new Date(),
    });
    throw error; // Propagate to caller (handleExpertMessage or rootAgent)
  }

  // Quota exhaustion aborts like a stop but is NOT one, and it must never be
  // reported as one. Checked BEFORE `wasUserStopped`, which is a substring match
  // that a quota abort otherwise satisfies (the worker's status is 'stopped' by
  // then). A real run died at "QA Validation" with `Agent was stopped by user`
  // when what actually happened was `tokensPerDay: 10118911/10000000` — the
  // operator is sent looking for a person who cancelled, and the one line that
  // would have told them where to raise the cap is thrown away.
  //
  // `instanceof` is deliberate: the structured error exists precisely so callers
  // do not re-parse the message (`security/quota-error.ts`). A paused dollar
  // spend budget (`security/spend-budget-error.ts`) is the same case.
  if (error instanceof QuotaExceededError || error instanceof SpendBudgetExceededError) {
    coreLogger.warn(
      { workerId, role: agentRole, reason: error.reason },
      'Worker hit a user quota or spend budget, not retrying',
    );
    deps.emit({
      type: 'worker_completed',
      sessionId: context.sessionId,
      userId: context.userId,
      data: { workerId, role: agentRole, status: 'failed', totalTokens: failedTokens, durationMs: Date.now() - startTime },
      timestamp: new Date(),
    });
    // Propagate the original — its message names the cap, the current usage and
    // where to change it. Wrapping it would lose all three.
    throw error;
  }

  // An abandoned approval wait is neither a stop nor a crash: the CLI worker
  // stops itself to end it, which the `wasUserStopped` test below would rewrite
  // as "stopped by user", and a backup-model retry would only ask again. The
  // original reason goes up so a pipeline can park the stage (#12/#20).
  if (isApprovalWaitEnded(errorMsg)) {
    deps.emit({
      type: 'worker_completed',
      sessionId: context.sessionId,
      userId: context.userId,
      data: { workerId, role: agentRole, status: 'failed', error: errorMsg, totalTokens: failedTokens, durationMs: Date.now() - startTime },
      timestamp: new Date(),
    });
    throw error;
  }

  const wasUserStopped = errorMsg.includes('aborted') || errorMsg.includes('stopped')
    || worker.getStatus() === 'stopped';
  if (wasUserStopped) {
    coreLogger.info({ workerId, role: agentRole, error: errorMsg }, 'Worker interrupted, not retrying');
    deps.emit({
      type: 'worker_completed',
      sessionId: context.sessionId,
      userId: context.userId,
      data: { workerId, role: agentRole, status: 'stopped', totalTokens: failedTokens, durationMs: Date.now() - startTime },
      timestamp: new Date(),
    });
    // Re-throw so the root agent aborts the pipeline instead of proceeding to the next stage
    throw new WorkerInterruptedError((worker.getContext?.()?.metadata?.interruption ?? context.metadata?.interruption) as Interruption ?? { reason: errorMsg || 'worker_stopped', actor: 'system_or_unknown', at: new Date().toISOString() });
  }

  // Respawn the ORIGINAL worker (same assembled prompt + tool surface) on a
  // given model and run the task. Shared by the transient retry and explicit
  // topic backup below.
  const recoverySignal = respawnCtx.signal ?? getExecutionSignal(context);
  const respawnAndRun = async (model: string, modelName: string | undefined, provider?: string): Promise<string> => {
    recoverySignal?.throwIfAborted();
    const agentManager = getAgentManager();
    const retryWorker = await agentManager.spawn({
      sessionId: context.sessionId,
      userId: context.userId,
      ...inheritScope(context),
      topic: lane,
      model,
      modelName,
      role: agentRole,
      systemPrompt: respawnCtx.systemPrompt,
      sharedPrefix: respawnCtx.sharedPrefix,
      tools: respawnCtx.tools,
      toolAdvertisement: respawnCtx.toolAdvertisement,
      maxTokenBudget: respawnCtx.maxTokenBudget,
      contextMetadata: withEgressRoleChain(pipelineMetadata(context.metadata, { planMode: respawnCtx.planMode === true }), context),
      parentSignal: recoverySignal,
    });
    respawnCtx.onWorkerReady?.(retryWorker);
    respawnCtx.onWorkerSpawned?.(retryWorker.getContext().id);
    const progress = respawnCtx.onPartialOutput ? setInterval(() => { const text = retryWorker.getPartialOutput(); if (text) respawnCtx.onPartialOutput?.(text); }, 15_000) : undefined;
    const workerMessage = input
      ? `${task}\n\n--- Context from previous steps ---\n${input}`
      : task;
    let result: string;
    let providerError: unknown;
    try { result = await retryWorker.run(workerMessage); }
    catch (error) { providerError = error; throw error; }
    finally {
      clearInterval(progress);
      const partial = retryWorker.getPartialOutput();
      if (partial && providerError) respawnCtx.onPartialOutput?.(partial);
      respawnCtx.onTokens?.(retryWorker.getBillableTokens());
      try {
      if (context.metadata?.pipelineId && context.metadata?.nodeKey) {
        const row = await pipelineRepository.findById(String(context.metadata.pipelineId));
        if (!row || row.userId !== context.userId || row.sessionId !== context.sessionId) throw new Error('Provider status pipeline scope mismatch');
        await pipelineRepository.updatePipeline(String(context.metadata.pipelineId), { metadata: { ...row?.metadata,
          stageProviders: { ...(row?.metadata?.stageProviders as Record<string, unknown> ?? {}),
            [String(context.metadata.nodeKey)]: { ...((row?.metadata?.stageProviders as Record<string, Record<string, unknown>> | undefined)?.[String(context.metadata.nodeKey)]), model, modelName, ...(provider ? { provider } : {}), quota: providerError ? classifyError(providerError).reason : 'available', error: providerError ? String(providerError) : null, updatedAt: new Date().toISOString() } } } });
      }
      } catch (error) { coreLogger.error({ error, workerId }, 'Could not persist provider retry status; preserving the worker result'); }
    }
    // Rebound delegation registers children under the replacement worker id.
    // Include their receipts even though the retry has no swarm row of its own.
    respawnCtx.onCounters?.(await stageCounters(retryWorker, respawnCtx.hasSwarmParent ? retryWorker.getContext().id : null));
    deps.emit({
      type: 'worker_completed',
      sessionId: context.sessionId,
      userId: context.userId,
      data: {
        workerId: retryWorker.getContext().id,
        role: agentRole,
        result,
        model,
        iterations: retryWorker.getIteration(),
        durationMs: Date.now() - startTime,
        totalTokens: retryWorker.getTotalTokens(),
        retryOf: workerId,
      } as WorkerResult,
      timestamp: new Date(),
    });
    return result;
  };

  let lastError: unknown = error;
  for (let retry = 0; ; retry++) {
    const delay = providerRetryDelay(lastError, retry);
    if (delay === null) break;
    coreLogger.info({ workerId, role: agentRole, retry, delay }, 'Retrying provider failure within the stage attempt');
    await retryDelay(delay, undefined, { signal: recoverySignal });
    try { return await respawnAndRun(failedModel, respawnCtx.modelName); }
    catch (retryError) {
      if (retryError instanceof QuotaExceededError || retryError instanceof SpendBudgetExceededError || retryError instanceof WorkerInterruptedError
        || classifyError(retryError).reason === 'permission_denied' || isApprovalWaitEnded(String(retryError))) throw retryError;
      lastError = retryError;
      coreLogger.warn({ error: retryError, workerId, retry }, 'Provider retry failed');
    }
  }

  // Topic backup model — the "Backup" binding from the Topics page. One
  // attempt on the configured fallback. Skipped when unbound or when it
  // would rerun the failed model.
  try {
    // Personal bindings have no backup: this is the install lane's (§8.2).
    recoverySignal?.throwIfAborted();
    const inSpace = !!context.space;
    const backup = await resolveModel({ userId: context.userId, topic: lane, backup: true, inSpace, spaceRole: context.space?.role, sponsor: context.sponsor });
    if (backup && backup.modelId !== failedModel) {
      coreLogger.info(
        { failedModel, backupModel: backup.modelId, topic: lane, role: agentRole },
        'Worker failed on primary model, retrying with topic backup model',
      );
      const backupResult = await respawnAndRun(backup.modelId, backup.name, backup.provider);
      return backupResult;
    }
  } catch (backupError) {
    if (backupError instanceof WorkerInterruptedError || classifyError(backupError).reason === 'permission_denied' || isApprovalWaitEnded(String(backupError))) throw backupError;
    lastError = backupError;
    coreLogger.error({ error: backupError, role: agentRole }, 'Backup-model worker also failed');
  }

  // No implicit CLI → default/API fallback: selecting a subscription-backed
  // CLI must not silently create a separately billed model invocation. Explicit
  // topic backup bindings above remain an operator-configured choice.

  deps.emit({
    type: 'worker_completed',
    sessionId: context.sessionId,
    userId: context.userId,
    data: {
      workerId,
      role: agentRole,
      status: 'failed',
      error: error.message,
      totalTokens: failedTokens,
      durationMs: Date.now() - startTime,
    },
    timestamp: new Date(),
  });

  getNotificationService().notify(
    context.userId,
    'agent_error',
    `Agent "${agentRole}" failed`,
    error.message,
    { workerId, role: agentRole },
  ).catch((err: unknown) => coreLogger.error({ err }, 'background task failed in worker-spawner'));

  throw classifyError(lastError);
}

/** At most this many images go with a child's task. */
const MAX_CHILD_IMAGES = 4;
const MEDIA_PATH_RE = /(?:^|[\s"'`(\[])((?:\/[^\s"'`)\]]*)?\.octipus\/(?:attachments|media)\/[^\s"'`)\]]+\.(?:png|jpe?g|gif|webp))/gi;

/**
 * The workspace images a child's task names, as media for its first message,
 * when the child's model is shown images (not a CLI agent, which opens files
 * itself). Missing or unreadable files are left out: the path is still in
 * the task text.
 */
export async function mediaNamedIn(
  text: string,
  context: AgentContext,
  row: { supportsVision?: boolean | null; provider: string } | null | undefined,
): Promise<import('@/core/types').MediaRef[]> {
  if (!row?.supportsVision || row.provider === 'cli') return [];
  const paths = [...new Set([...text.matchAll(MEDIA_PATH_RE)].map((m) => m[1]))].slice(0, MAX_CHILD_IMAGES);
  if (!paths.length) return [];
  const { WorkspaceFS } = await import('@/security/workspace-fs');
  const { MEDIA_CACHE_DIR, normalizeImage } = await import('@/core/media/normalize');
  let fs: import('@/security/workspace-fs').WorkspaceFS;
  try { fs = WorkspaceFS.forAgent(context); } catch { return []; }
  const refs: import('@/core/types').MediaRef[] = [];
  for (const path of paths) {
    try {
      refs.push({ ...(await normalizeImage(fs.resolve(path), fs.resolve(MEDIA_CACHE_DIR))), source: 'user' });
    } catch {
      // not an image of this workspace: the path stays in the task
    }
  }
  return refs;
}
