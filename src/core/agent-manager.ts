import { getSettingsService } from '@/config/settings-service';
import { sweepTemporaryDirectories } from './temporary-directory';
import { withLiveCapabilitiesInventory } from '@/tools/self-report';
import { executionEnvironmentFor, executionEnvironmentDescription } from '@/security/execution-environments';
import { getConfig } from '@/config';
import { ConcurrencyLimitError } from '@/core/errors/concurrency-limit';
import { withoutOffModules } from '@/core/modules/prompt';
import { bindStagedRootPrompt, promptPart, stageAgentPrompt } from './agent/prompt-composition';
import { splitSharedPrefix } from './agent/prompt-builder';
import { getAmbientOrigin, resolveAgentOrigin } from './agent-origin';
import { getRunContext } from './run-context';
import { assertCliSpaceMode } from './cli-adapters';
import { can, SpaceError } from '@/security/space-access';
import { buildSelectedSkillPrompt } from '@/skills/selection';
import { type AgentCompletionReason, readAgentCompletionReason } from '@/shared/agent-completion';
import { agentEventRepository } from '@/db/repositories/agent-event-repository';
import { agentRepository } from '@/db/repositories/agent-repository';
import { auditRepository } from '@/db/repositories/audit-repository';
import { sessionRepository } from '@/db/repositories/session-repository';
import { getModelRegistry } from '@/models/model-registry';
import { VOLATILE_MARKER } from '@/models/providers/prompt-cache';
import { generateId } from '@/utils/crypto';
import { usableContextWindow } from '@/utils/context-compaction';
import { agentLogger, coreLogger } from '@/utils/logger';
import { type AgentEvent, AgentWorker, type AgentWorkerConfig, type ToolHandler } from './agent-worker';
import { getCLIToolConfig, isCLIProvider, isResumableCliModel } from './cli-agent-factory';
import { CLIAgentWorker } from './cli-agent-worker';
import { getPermissionManager } from '@/security/permissions';
import { isRealUserId } from '@/security/principal';
import { isSharedWorkspaceId } from '@/security/workspace-fs';
import { withoutPersonalOnlyTools } from '@/security/space-tools';
import { getRouter } from './router';
import type { AgentFunding, AgentSpace, AgentSponsor, AgentStatus, AgentTrigger } from './types';
import { buildAgentContext, recheckSponsor, recheckSpace, writesWithheld } from './agent/context';
import { contentStorageOffFor } from './agent/audience';
import { stripMutatingTools } from './agent/plan-mode';
import { isSmallModel } from './agent/small-model';
import { getMCPBridge } from '@/mcp/bridge';
import { modelCandidates } from './agent/model-selector';
import { localOnlyLevel, localRowInstead, PSEUDONYMIZED, runsLocally } from './protection/routing';
import { isReadOnlyTurn } from '@/security/read-only-turn';

/**
 * Put `section` at the end of the prompt's static (cacheable) part, before the
 * volatile tier that starts at VOLATILE_MARKER; appended when there is none.
 */
export function withStaticSection(prompt: string, section: string): string {
  if (!prompt) return section;
  const index = prompt.match(VOLATILE_MARKER)?.index;
  return index === undefined
    ? `${prompt}\n\n${section}`
    : `${prompt.slice(0, index)}\n\n${section}${prompt.slice(index)}`;
}

/**
 * A worker that can reach MCP tools (it holds `mcp_list_tools`) is told which
 * servers exist and how it reaches them (src/mcp/servers-section.ts), at the
 * end of the cacheable prefix. Anyone else gets the prompt unchanged.
 */
export function withMcpServersSection(systemPrompt: string | undefined, tools: ToolHandler[] | undefined, codemode: boolean): string | undefined {
  const section = mcpServersSectionFor(tools, codemode);
  return section ? withStaticSection(systemPrompt ?? '', section) : systemPrompt;
}

/** The MCP servers section a worker holding these tools is given, or ''. */
function mcpServersSectionFor(tools: ToolHandler[] | undefined, codemode: boolean): string {
  if (!tools?.some((t) => t.name === 'mcp_list_tools')) return '';
  return getMCPBridge().serversSection({ codemode }) || '';
}

/** Union type for all agent worker implementations */
export type AnyAgentWorker = AgentWorker | CLIAgentWorker;

export interface SpawnOptions {
  sessionId: string;
  userId: string;
  /** Workspace UUID for multi-tenant scoping (memory-redesign Phase B). */
  workspaceId: string | null;
  /**
   * The space the agent works in, what started it and who pays
   * (`resolveAgentScope` for a turn, `inheritScope(parent)` for a child —
   * children inherit all three). See src/core/agent/context.ts.
   */
  space: AgentSpace | null;
  trigger: AgentTrigger;
  funding: AgentFunding;
  /** Who pays when `funding` is `sponsor` (inherited like the rest of the scope). */
  sponsor?: AgentSponsor | null;
  /** Members of other installs read the run (`AgentContext.audienceFederated`; inherited like the rest of the scope). */
  audienceFederated?: boolean;
  topic?: string;
  model?: string;
  /** Row identity of `model` (`model_config.name`) when the caller resolved one — see `AgentContext.modelName`. */
  modelName?: string;
  role?: string;
  /** Mark this agent as the turn's root (see `AgentContext.root`). */
  root?: boolean;
  /** A person is waiting on this turn (see `AgentContext.attended`). */
  attended?: boolean;
  systemPrompt?: string;
  /**
   * The install tier of `systemPrompt` (`PromptBuilder.installPrefix()`): a
   * prefix identical for every user of this install. Sent as its own cached
   * system block (`splitSharedPrefix`), so their requests share it.
   */
  sharedPrefix?: string;
  tools?: ToolHandler[];
  timeout?: number;
  maxIterations?: number;
  maxTokenBudget?: number;
  /** Parent AbortSignal — the spawned worker aborts when this does (Swarm Phase 2). */
  parentSignal?: AbortSignal;
  /** Parent agent id (Swarm Phase 2). Used by `stop(id,{cascade:true})` to walk descendants. */
  parentAgentId?: string;
  /** Seed metadata on the agent context (e.g. `originalRequest`). */
  contextMetadata?: Record<string, unknown>;
  /** Lazy tool discovery mode; decided by the spawner. Defaults to full. */
  toolAdvertisement?: import('./agent-base').ToolAdvertisement;
  /** Start from this parent conversation instead of `systemPrompt` (swarm/fork.ts). */
  fork?: import('./swarm/fork').ForkSeed;
  /**
   * Refuse unless one agent slot stays free after this one: a pipeline lane's
   * stage worker never takes the last slot, which is kept for interactive chat.
   */
  keepChatSlot?: boolean;
}

export interface AgentInfo {
  completionReason?: AgentCompletionReason;
  id: string;
  sessionId: string;
  userId: string;
  topic: string;
  model: string;
  role: string;
  /** The turn's root agent (see `AgentContext.root`). */
  root?: boolean;
  status: AgentStatus;
  createdAt: Date;
  /** Set once the agent reached a terminal state. Undefined while running. */
  completedAt?: Date;
  /** Frozen at terminal-state transition; for running agents this is the live elapsed time. */
  durationMs?: number;
  totalTokens?: number;
  iteration: number;
}

/** Buffered event with sequential ID for polling cursor */
export interface BufferedEvent {
  seq: number;
  event: AgentEvent;
}

export class AgentManager {
  private agents: Map<string, AnyAgentWorker> = new Map();
  private retiring = new Set<AnyAgentWorker>();

  /** Bounded like stopAll(): a tool that ignores cancellation must not pin a worker in memory forever. */
  private retainUntilSettled(agent: AnyAgentWorker, maxMs = 120_000): void {
    if (!agent.isSettling() || this.retiring.has(agent)) return;
    this.retiring.add(agent);
    const deadline = Date.now() + maxMs;
    const check = () => {
      if (!agent.isSettling()) { this.retiring.delete(agent); return; }
      if (Date.now() > deadline) {
        agentLogger.warn({ agentId: agent.getContext().id }, 'Worker still executing after removal deadline; releasing it unsettled');
        this.retiring.delete(agent);
        return;
      }
      setTimeout(check, 25).unref();
    };
    check();
  }
  private eventHandlers: Set<(event: AgentEvent) => void> = new Set();
  private globalTools: Map<string, ToolHandler> = new Map();

  /** Names of the tools every worker registers (`registerGlobalTool`). */
  globalToolNames(): string[] {
    return [...this.globalTools.keys()];
  }
  /** Per-agent event ring buffer for polling (max 200 events per agent) */
  private eventBuffers: Map<string, BufferedEvent[]> = new Map();
  private eventSeqCounter: number = 0;
  private static MAX_BUFFERED_EVENTS = 200;
  /** How long a finished worker stays in memory (`cleanup`). */
  static readonly FINISHED_RETENTION_MS = 10 * 60_000;
  /**
   * Swarm Phase 2: parent → children index for cascade cancellation.
   * Populated by `spawn()` when `parentAgentId` is provided.
   * `stop(id, {cascade:true})` walks this to abort descendants transitively.
   */
  private childrenByParent: Map<string, Set<string>> = new Map();

  /**
   * Register a global tool available to all agents
   */
  registerGlobalTool(tool: ToolHandler): void {
    this.globalTools.set(tool.name, tool);
    agentLogger.info({ tool: tool.name }, 'Global tool registered');
  }

  /**
   * Spawn a new agent
   */
  async spawn(options: SpawnOptions): Promise<AnyAgentWorker> {
    if (getConfig().security.executionEnvironments?.length || options.contextMetadata?.executionEnvironmentId) {
      const { withEnvironmentSessionLock } = await import('@/security/environment-session');
      return withEnvironmentSessionLock(options.sessionId, () => this.spawnInEnvironment(options));
    }
    return this.spawnInEnvironment(options);
  }

  /**
   * Slots taken by spawns past the cap check that have not registered their
   * worker yet. Counted with the running agents, and taken in the same
   * synchronous step as the check, so concurrent spawns (parallel pipeline
   * lanes) cannot all pass a check that only one of them fits.
   */
  private reservedSlots = 0;

  /** Agent slots a new pipeline lane may use: the cap minus running and reserved agents, minus one kept for chat. */
  freeLaneSlots(): number {
    const running = Array.from(this.agents.values()).filter((a) => a.getStatus() === 'running').length;
    return Math.max(0, getConfig().agent.maxConcurrentAgents - running - this.reservedSlots - 1);
  }

  private async spawnInEnvironment(options: SpawnOptions): Promise<AnyAgentWorker> {
    // Check concurrency limit and reserve the slot in one synchronous step.
    const runningAgents = Array.from(this.agents.values()).filter(
      (a) => a.getStatus() === 'running'
    );

    const maxConcurrent = getConfig().agent.maxConcurrentAgents;
    if (runningAgents.length + this.reservedSlots + (options.keepChatSlot ? 1 : 0) >= maxConcurrent) {
      throw new ConcurrencyLimitError(maxConcurrent);
    }
    this.reservedSlots++;
    try {
      return await this.spawnReserved(options);
    } finally {
      this.reservedSlots--;
    }
  }

  private async spawnReserved(options: SpawnOptions): Promise<AnyAgentWorker> {

    // Per-user concurrency quota for real users (system jobs rely on the
    // global cap above). Throws QuotaExceededError (distinct from the
    // global cap's plain Error) so callers can distinguish.
    if (isRealUserId(options.userId)) {
      const { getQuotaManager } = await import('@/security/quotas');
      const check = await getQuotaManager().willExceed(options.userId, 'concurrentAgents', 1);
      if (!check.allowed) {
        const { QuotaExceededError } = await import('@/security/quota-error');
        throw new QuotaExceededError({ ...check.reason, userId: options.userId });
      }
      // Dollar spend budgets: a paused budget refuses the spawn with
      // SpendBudgetExceededError before any worker exists. Any other failure
      // of the check (DB hiccup, table not migrated yet) does not block.
      try {
        const { checkSpend } = await import('@/security/spend-budgets');
        await checkSpend({
          userId: options.userId, role: options.role || 'general', workspaceId: options.workspaceId, sessionId: options.sessionId,
          funding: options.funding, spaceId: options.space?.workspaceId ?? null,
        });
      } catch (err) {
        if (err instanceof Error && err.name === 'SpendBudgetExceededError') throw err;
        agentLogger.warn({ err, userId: options.userId }, 'spend budget check unavailable (not blocking)');
      }
    }

    // A space agent starts only while its requester may still run the agent
    // there (D5, I5): the membership is re-read at every spawn, children
    // included, so a removed member's next turn fails and a running turn
    // cannot grow new workers. The current role replaces the snapshot.
    const space = options.space ? await recheckSpace(options.userId, options.space) : null;
    if (!space && await isSharedWorkspaceId(options.workspaceId)) {
      throw new Error('An agent in a space needs its space scope (resolveAgentScope / inheritScope)');
    }
    // A sponsored agent starts only while the space still pays for it, under
    // the same sponsor (§9.1): the funding is re-read here, as the
    // membership is, so a turn that resolved its scope before the sponsor
    // left (routing, compaction, model choice in between) does not start —
    // in this process or another. The sponsor models are the current list.
    const sponsor = options.funding === 'sponsor' ? await recheckSponsor({ space, trigger: options.trigger, funding: options.funding, sponsor: options.sponsor }) : null;

    const config = getConfig();

    // Resolve before creating a worker: unavailable required skills must fail visibly.
    // Every spawn path (root, worker, swarm, native and CLI) passes through here.
    const selectedSkills = await buildSelectedSkillPrompt(options.userId, options.sessionId);

    // If both topic and model are already specified, skip re-routing
    // (the caller has already routed, e.g. SwarmSpawner or internal spawnWorker)
    let routedTopic = options.topic || 'general';
    let routedModel = options.model || '';
    let routedModelName = options.modelName;

    if (!options.model) {
      // Only route if model isn't pre-determined
      const router = getRouter();
      const routing = await router.route(options.topic || '', undefined, { userId: options.userId, inSpace: !!space, spaceRole: space?.role, sponsor });
      routedTopic = routing.topic;
      routedModel = routing.model;
      routedModelName = routing.modelName;
    }

    // The row this agent runs on. A caller that resolved a row passes its name;
    // otherwise the modelId resolves to an install row first, then the
    // requester's own — never another user's personal row (§8.1).
    const registry = getModelRegistry();
    let modelEntry = routedModelName
      ? await registry.getModel(routedModelName)
      : await registry.getModelByModelId(routedModel, { userId: options.userId });
    if (routedModelName && !modelEntry) {
      throw new Error(`Model '${routedModelName}' is not registered or is disabled`);
    }
    if (routedModelName && modelEntry && modelEntry.modelId !== routedModel) {
      throw new Error(`Model row '${modelEntry.name}' runs '${modelEntry.modelId}', not '${routedModel}'`);
    }
    // A personal row runs only for its owner — or, in a sponsored agent, when
    // it is one of the sponsor models (§9.1). A requester's own row never
    // runs sponsored: its key is theirs, the bill the sponsor's.
    if (modelEntry?.ownerUserId) {
      const { personalRowAllowed } = await import('@/models/resolve-model');
      if (!personalRowAllowed(modelEntry, options.userId, sponsor)) {
        throw new Error(`Model '${modelEntry.name}' is another user's personal model`);
      }
    }

    // A session holding level 3-4 content runs on a local model, or not at
    // all (core/protection/routing.ts): the row is swapped here, before the
    // worker kind is chosen, so a CLI agent is never started for it.
    const local = await localRowInstead(modelEntry, options.sessionId, 'tools',
      () => modelCandidates({ userId: options.userId, inSpace: !!space, spaceRole: space?.role, sponsor }), PSEUDONYMIZED);
    if (local && local !== modelEntry) {
      agentLogger.info({ sessionId: options.sessionId, from: modelEntry?.name ?? routedModel, to: local.name }, 'Confidential session: agent runs on a local model');
      modelEntry = local;
      routedModel = local.modelId;
      routedModelName = local.name;
    }

    const agentId = generateId();

    const context = buildAgentContext({
      id: agentId,
      sessionId: options.sessionId,
      userId: options.userId,
      scope: { workspaceId: options.workspaceId ?? null, space, trigger: options.trigger, funding: options.funding, sponsor, audienceFederated: options.audienceFederated === true },
      topic: routedTopic,
      model: routedModel,
      modelName: modelEntry?.name,
      role: options.role || 'general',
      root: options.root === true,
      attended: options.attended,
      metadata: options.contextMetadata,
    });

    const environment = executionEnvironmentFor(context);
    if (environment) {
      context.metadata.executionEnvironmentId = environment.id;
      context.metadata.projectPath ??= environment.roots[0];
      await (await import('@/security/environment-session')).bindDefaultEnvironment(context, environment.id);
    }

    // The window belongs to the MODEL, not to the install. `agent.contextWindowSize`
    // is one number for every agent (32k by default), and every compaction
    // threshold is a fraction of it: on a model with a 1M window the aggressive
    // path started rewriting history at 25.6k tokens — 2% of the room it had —
    // and a rewritten history is a lost prompt-cache prefix. Use what the model
    // declares, and keep the setting as the floor for a model that declares
    // nothing (an unregistered CLI tool, a row written before the column).
    const workerConfig: AgentWorkerConfig = {
      maxIterations: (options.maxIterations ?? config.agent.maxIterations) || Infinity, // 0 = unlimited
      contextWindowSize: usableContextWindow(modelEntry?.contextWindow, config.agent.contextWindowSize),
      timeout: options.timeout ?? config.agent.defaultTimeout,
      maxTokenBudget: options.maxTokenBudget ?? config.agent.maxTokenBudget,
      toolAdvertisement: options.toolAdvertisement,
    };
    // A `cli/...` model without a registry row used to fall through to the
    // native worker and hit the provider router with a nonsense model name.
    const isCLI = modelEntry ? isCLIProvider(modelEntry.provider) : !!getCLIToolConfig(routedModel);

    // CLI models in a space (§5.6, D14): only an install CLI model marked
    // `sharedUse`, only an adapter that declares a space mode, and never for
    // a commenter's turn (commenters use API models only).
    if (isCLI && environment && (environment.backend !== 'host' || !environment.hostIdentity)) {
      throw new Error('This environment requires an API or local model. CLI-backed models include native host tools and are supported only in a trusted This computer environment with host account access. Choose a compatible model or environment in Settings.');
    }
    const environmentSection = environment ? `EXECUTION ENVIRONMENT: ${JSON.stringify(executionEnvironmentDescription(context))}\nUse the selected environment for project commands, files and Git. API integrations use their configured service targets. If an integration does not support an operation, an authorized registered shell/Git operation in this environment is a valid route. An explicit denial still applies. Historical refusals describe the old attempt; re-read the current environment policy before deciding what is blocked.` : undefined;
    if (isCLI && space) {
      if (!can(space.role, 'run_agent_write')) {
        throw new SpaceError('forbidden_role', `Your role (${space.role}) runs the agent in this space with API models only; ${routedModel} is a CLI model`);
      }
      // The requester's own personal CLI row is their subscription, used for
      // their own turn (§8.5): D14 governs install rows only.
      const ownRow = !!modelEntry?.ownerUserId && modelEntry.ownerUserId === options.userId;
      if (!ownRow && modelEntry?.metadata?.cliAgent?.sharedUse !== true) {
        throw new SpaceError('forbidden_role', `${routedModel} is a personal CLI subscription and is not available in a shared space (an operator can mark it for shared use)`);
      }
      const tool = getCLIToolConfig(routedModel);
      assertCliSpaceMode(tool?.adapter ?? tool?.name ?? routedModel);
    }

    // A room of a space on another install (federation §9) holds the remote
    // space tools and web reads only; a CLI agent brings its own tools.
    if (isCLI && options.contextMetadata?.remoteRoom) {
      throw new Error(`${routedModel} is a CLI agent, which brings its own tools: your agent in a space on another install runs on API models only`);
    }

    // A read-only turn (security/read-only-turn.ts) holds only reads and the
    // notify step; a vendor CLI may run its own tools without asking, which
    // Octipus could not refuse.
    if (isCLI && (isReadOnlyTurn(options.sessionId)||options.contextMetadata?.companionBriefing===true)) {
      throw new Error(`${routedModel} is a CLI agent, which can run its own tools without asking: a read-only hook turn runs on API models only. Bind this hook's topic to an API model.`);
    }

    let worker: AnyAgentWorker;

    if (isCLI) {
      // Codemode on every CLI worker that has tools: vendor CLIs drive
      // frontier models, and a script keeps MCP and Octipus tool results out of
      // the vendor's conversation as it does for a native worker. The tool is
      // served over the run's bridge like any other Octipus tool (a CLI with
      // its own code mode, e.g. Claude Code's REPL, calls it as one function).
      workerConfig.codemode = (options.tools?.length ?? 0) > 0;
      context.codemode = workerConfig.codemode;
      worker = new CLIAgentWorker(context, workerConfig, { parentSignal: options.parentSignal });
      agentLogger.info(
        { agentId, model: routedModel },
        'Spawning CLI sub-agent (autonomous mode)',
      );
    } else {
      // Codemode on every tool-calling worker whose model can write a script:
      // it keeps intermediate tool results out of the conversation. Small
      // models stay off — they chain multi-step discovery badly already, the
      // same reason they keep the full schema in `shouldUseLazyDiscovery`.
      // A room of a space on another install (federation §9, §11 item 14)
      // offers its fixed tool set and nothing else, so no codemode there.
      workerConfig.codemode =
        !options.contextMetadata?.remoteRoom &&
        (options.tools?.length ?? 0) > 0 &&
        modelEntry?.supportsTools === true &&
        !isSmallModel({ modelId: routedModel, metadata: modelEntry.metadata }, config.agent.smallModelMaxParams);
      context.codemode = workerConfig.codemode;
      // Swarm Phase 2: chain parent AbortSignal into the worker.
      worker = new AgentWorker(context, workerConfig, { parentSignal: options.parentSignal });
    }

    // Swarm Phase 2: track parent→child edges for cascade cancel.
    if (options.parentAgentId) {
      let set = this.childrenByParent.get(options.parentAgentId);
      if (!set) {
        set = new Set();
        this.childrenByParent.set(options.parentAgentId, set);
      }
      set.add(agentId);
    }

    // Register global tools for native and CLI workers. They are added after
    // every spawner's tool filter has run, so a space worker gets the same
    // filter here: no personal-only tool (`update_skill`), and for a role
    // that cannot write, no file-changing tool (§5.6).
    let globals = [...this.globalTools.values()];
    if (space) {
      globals = withoutPersonalOnlyTools(globals);
      if (writesWithheld(space, options.trigger)) globals = stripMutatingTools(globals);
    }
    for (const tool of globals) {
      worker.registerTool(tool);
    }

    // Register agent-specific tools for native and CLI workers
    if (options.tools) {
      worker.registerTools(options.tools.map(tool => withLiveCapabilitiesInventory(tool, () => worker.getToolInventory())));
    }

    // Subscribe to events: buffer for polling + persist to DB + forward to manager handlers
    const contentStorageOff = contentStorageOffFor(context);
    worker.onEvent((event) => {
      // Streamed text deltas are transient: forward them, never buffer or
      // persist (one row per token would swamp agent_events).
      if ((event.data as { type?: string } | null)?.type === 'text_delta') {
        if(context.metadata?.companionBriefing!==true)for (const handler of this.eventHandlers) handler(event);
        return;
      }
      // Buffer the event for polling
      const buffered: BufferedEvent = { seq: ++this.eventSeqCounter, event };
      let buf = this.eventBuffers.get(agentId);
      if (!buf) {
        buf = [];
        this.eventBuffers.set(agentId, buf);
      }
      buf.push(buffered);
      // Trim ring buffer
      if (buf.length > AgentManager.MAX_BUFFERED_EVENTS) {
        buf.splice(0, buf.length - AgentManager.MAX_BUFFERED_EVENTS);
      }

      // Persist to DB (fire-and-forget) — survives server restarts. Not for a
      // session whose text stays in its own rows (a space on another install,
      // federation F-D11): these rows outlive the session.
      if (!contentStorageOff) agentEventRepository.create({
        agentId: event.agentId,
        sessionId: context.sessionId,
        userId: context.userId,
        workspaceId: context.workspaceId,
        type: event.type,
        data: event.data,
      }).catch((err: unknown) => coreLogger.error({ err }, 'background task failed in agent-manager'));

      // Internal handoff text remains in the audit trail, outside project chat streams.
      if(context.metadata?.companionBriefing===true)return;
      // Forward to WebSocket / other handlers
      for (const handler of this.eventHandlers) {
        handler(event);
      }
    });

    // Load conversation history BEFORE adding system prompt
    // (loadHistory replaces this.messages, so system prompt must come after)
    await worker.loadHistory();

    // Add system prompt if provided. A keyed swarm child on a resumable CLI
    // (the spawner split its prompt at VOLATILE_MARKER) takes the
    // session-selected skills into that volatile tail: a resumed run re-sends
    // them, and a selection change does not touch the stable part its vendor
    // session is fingerprinted on. Everyone else keeps them as their own message.
    // Text of a module that is off never reaches the agent (docs/MODULES.md).
    // A fork starts from its parent's conversation, system messages included,
    // and adds nothing ahead of it: any byte here would be a cold prefix
    // (swarm/fork.ts). A CLI worker cannot be seeded; it starts as a child.
    if (options.fork && worker instanceof AgentWorker) {
      worker.seedConversation(options.fork);
    } else {
      const mcpSection = mcpServersSectionFor(options.tools, workerConfig.codemode === true);
      const filteredPrompt = options.systemPrompt === undefined && !environmentSection ? undefined
        : withoutOffModules([options.systemPrompt, environmentSection].filter(Boolean).join('\n\n'));
      const systemPrompt = mcpSection ? withStaticSection(filteredPrompt ?? '', mcpSection) : filteredPrompt;
      // The root runner staged its prompt by category; apply the same rewrite,
      // add what is appended here, and hand it to this agent (Context inspector).
      if (!context.root && filteredPrompt) {
        // Loaded here, not at the top: the splitter needs the role constants.
        const { agentPromptParts } = await import('./agent/prompt-parts');
        stageAgentPrompt(agentId, {
          parts: agentPromptParts(filteredPrompt, context.role, { mcpSection, selectedSkills }),
          role: context.role,
          model: routedModel,
          ...(modelEntry?.contextWindow ? { contextWindow: modelEntry.contextWindow } : {}),
        });
      }
      if (context.root) {
        bindStagedRootPrompt(options.sessionId, agentId, {
          rewrite: withoutOffModules,
          add: [
            ...(mcpSection ? [promptPart('static', 'tools', 'MCP servers', `\n\n${mcpSection}`)] : []),
            ...(environmentSection ? [promptPart('volatile', 'workspace', 'Execution environment', `\n\n${environmentSection}`)] : []),
            ...(selectedSkills ? [promptPart('static', 'skills', 'Selected skills', selectedSkills)] : []),
          ],
        });
      }
      const intoTail = !context.root && typeof context.metadata.resumeKey === 'string' && isCLI && isResumableCliModel(routedModel)
        && !!selectedSkills && !!systemPrompt && VOLATILE_MARKER.test(systemPrompt);
      // The install tier as its own system message (C3). Native workers only:
      // a CLI vendor takes one instruction text and caches it its own way.
      const shared = worker instanceof AgentWorker && systemPrompt && options.sharedPrefix
        ? splitSharedPrefix(systemPrompt, withoutOffModules(options.sharedPrefix))
        : null;
      if (shared && worker instanceof AgentWorker) {
        worker.addSystemMessage(shared.shared, { cacheBreak: true });
        worker.addSystemMessage(shared.rest);
      } else if (systemPrompt) {
        worker.addSystemMessage(intoTail ? `${systemPrompt}${selectedSkills}` : systemPrompt);
      }
      if (selectedSkills && !intoTail) worker.addSystemMessage(selectedSkills);
    }

    // Store the worker
    this.agents.set(agentId, worker);

    await sessionRepository.setContextKey(options.sessionId, ['activeAgentId'], agentId);
    await sessionRepository.setContextKey(options.sessionId, ['currentTopic'], routedTopic);

    // Log audit
    await auditRepository.logAgentSpawned(
      options.userId,
      options.sessionId,
      agentId,
      routedTopic
    );

    // What started it, for Mission control: the ambient origin of the entry
    // point (hook, pipeline, Companion goal), else the parent or the channel.
    const origin = resolveAgentOrigin({
      parentAgentId: options.parentAgentId,
      trigger: options.trigger,
      channel: getRunContext()?.channel,
      ambient: getAmbientOrigin(),
    });

    // Persist agent snapshot to DB. Pass the in-memory context.createdAt
    // explicitly — the column default (NOW()) fires at *insert* time, which
    // for a fire-and-forget call can land seconds after the agent actually
    // started, and it has historically disagreed with the JS clock by one
    // hour (timezone interpretation). Awaiting also makes ordering vs. the
    // user-message insert deterministic.
    try {
      await agentRepository.create({
        id: agentId,
        sessionId: options.sessionId,
        userId: options.userId,
        // Workspace spend budgets attribute cost_log rows through this column.
        workspaceId: options.workspaceId ?? null,
        funding: options.funding,
        role: options.role || 'general',
        model: routedModel,
        topic: routedTopic,
        metadata: {
          root: context.root === true,
          modelName: modelEntry?.name,
          ...(options.contextMetadata?.companionBriefing===true?{companionBriefing:true}:{}),
          ...(options.contextMetadata?.delegationDispatchId ? { delegationDispatchId: options.contextMetadata.delegationDispatchId } : {}),
        },
        status: 'running',
        createdAt: context.createdAt,
        source: origin.source,
        origin,
      });
    } catch (err) {
      const causes = [err, (err as {cause?:unknown})?.cause];
      if(causes.some(cause=>String((cause as {message?:string})?.message??cause).includes('Octipus activation is in progress'))){
        worker.stop('activation_admission_blocked');this.agents.delete(agentId);throw err;
      }
      agentLogger.error({ err, agentId }, 'Failed to persist agent record');
    }

    agentLogger.info(
      { agentId, sessionId: options.sessionId, model: routedModel, topic: routedTopic },
      'Agent spawned'
    );

    return worker;
  }

  /**
   * Get an agent by ID
   */
  /**
   * Whether `agent` may still run in its session at the session's protection
   * level now. `spawn` puts a level 3-4 session on a local model, but only
   * at the level it sees: one raised after the spawn (a start's context
   * hooks, run in the session's turn) is not. False: spawn it again, which
   * applies the rule at the level the session holds now.
   */
  async modelMayServe(agent: AnyAgentWorker): Promise<boolean> {
    const context = agent.getContext();
    const registry = getModelRegistry();
    const row = context.modelName
      ? await registry.getModel(context.modelName)
      : await registry.getModelByModelId(context.model, { userId: context.userId });
    // A CLI agent brings its own harness: nothing it sends is pseudonymized.
    const cli = row ? row.provider === 'cli' : Boolean(getCLIToolConfig(context.model));
    if (await localOnlyLevel(context.sessionId, cli ? {} : PSEUDONYMIZED) === undefined) return true;
    return runsLocally(row);
  }

  get(agentId: string): AnyAgentWorker | undefined {
    return this.agents.get(agentId);
  }

  /** Whether `agentId` was spawned, at any depth, under `ancestorId` (in-memory spawn edges). */
  isDescendant(agentId: string, ancestorId: string): boolean {
    const seen = new Set<string>();
    const queue = [ancestorId];
    while (queue.length) {
      for (const child of this.childrenByParent.get(queue.shift()!) ?? []) {
        if (child === agentId) return true;
        if (!seen.has(child)) { seen.add(child); queue.push(child); }
      }
    }
    return false;
  }

  /**
   * Get all agents for a session
   */
  getBySession(sessionId: string): AnyAgentWorker[] {
    return Array.from(this.agents.values()).filter(
      (a) => a.getContext().sessionId === sessionId
    );
  }

  /**
   * Get all agents for a user
   */
  getByUser(userId: string): AnyAgentWorker[] {
    return Array.from(this.agents.values()).filter(
      (a) => a.getContext().userId === userId
    );
  }

  /**
   * Stop an agent.
   *
   * Swarm Phase 2: `cascade: true` walks the in-memory parent→child index
   * and DB `swarm_nodes.parent_node_id` to stop every descendant. Default
   * cascade when the agent has a swarm node (any agent spawned with
   * `parentAgentId`). CLI-triggered root cancel (`gateway agent.stop`) should
   * pass `cascade: true` explicitly.
   */
  stop(agentId: string, opts: { cascade?: boolean; actorUserId?: string } = {}): boolean {
    const agent = this.agents.get(agentId);
    const cascade = opts.cascade ?? false;

    // Stop the local agent.
    if (agent) {
      agent.stop(opts.actorUserId ? `user_stop:${opts.actorUserId}` : cascade ? 'cascade_cancelled_from_ancestor' : 'system_stop');
      agentLogger.info({ agentId, cascade }, 'Agent stopped');
    } else {
      // Agent not in memory — may be a zombie DB record. Mark it as stopped.
      agentRepository.updateStatus(agentId, { status: 'stopped', error: 'Stopped manually (not in memory)' })
        .catch(err => agentLogger.error({ err, agentId }, 'Failed to update zombie agent status'));
      // A zombie can still own a pending permission request. Requests have no
      // TTL any more, so nothing else would ever clear it.
      try {
        getPermissionManager().cancelWaits(agentId);
      } catch { /* permission manager unavailable */ }
    }

    if (!cascade) return true;

    // ── Cascade: in-memory children first (synchronous) ──────────────
    const directChildren = this.childrenByParent.get(agentId);
    if (directChildren && directChildren.size > 0) {
      for (const childId of directChildren) {
        // Recurse — each child cascades in turn.
        this.stop(childId, { cascade: true });
      }
      this.childrenByParent.delete(agentId);
    }

    // ── Cascade: DB descendants (handles cross-process zombies) ──────
    // Fire-and-forget — best-effort cleanup for agents no longer in memory.
    void this.cascadeStopFromDb(agentId);

    return true;
  }

  /**
   * Walk `swarm_nodes` transitively and stop every descendant. Silent
   * best-effort (no throw) because the swarm schema is optional — agents
   * that never joined a swarm have no rows and this is a no-op.
   */
  private async cascadeStopFromDb(rootAgentId: string): Promise<void> {
    try {
      const { swarmNodeRepository } = await import('./swarm/node-repository');
      const { getDb } = await import('@/db/postgres');
      const { swarmNodes } = await import('@/db/schema/swarm-nodes');
      const { eq } = await import('drizzle-orm');

      const visited = new Set<string>([rootAgentId]);
      const queue: string[] = [rootAgentId];
      while (queue.length > 0) {
        const parentId = queue.shift()!;
        const children = await getDb()
          .select()
          .from(swarmNodes)
          .where(eq(swarmNodes.parentNodeId, parentId));
        for (const row of children) {
          if (visited.has(row.id)) continue;
          visited.add(row.id);
          queue.push(row.id);

          // Stop in-memory worker if still present (no recurse — DB walk is
          // already transitive).
          const worker = this.agents.get(row.id);
          if (worker) {
            try { worker.stop('cascade_cancelled_from_ancestor'); } catch { /* best effort */ }
          }
          // Mark row as cancelled.
          try {
            await swarmNodeRepository.updateStatus(row.id, {
              status: 'cancelled',
              error: 'cascade_cancelled_from_ancestor',
            });
          } catch { /* best effort */ }
        }
      }
    } catch (err) {
      agentLogger.debug({ err, rootAgentId }, 'cascadeStopFromDb skipped');
    }
  }

  /**
   * Stop all running agents and WAIT for them to be gone (used during
   * shutdown).
   *
   * Disposing has to reach quiescence, not merely request it. `stop()` asks a
   * worker to wind down — it does not mean the worker has stopped, and for a
   * CLI-backed worker it does not mean the child process has exited. Returning
   * immediately let the rest of the teardown run against workers still mid-tool,
   * which is how a killed run can still write a row after the thing that would
   * have recorded it is gone.
   *
   * `silenceListeners` drops subscribers FIRST, so a completion landing during
   * the wait is silent rather than fanning out into registries that are already
   * being torn down. It is OFF by default and belongs to process shutdown only:
   * the live `/stop-all` command stops agents in a process that keeps running,
   * and clearing its subscribers there would leave the UI stream dead for good.
   *
   * Bounded: shutdown has its own force-exit watchdog and must never wait on a
   * worker that will not go.
   */
  async stopAll(
    opts: { timeoutMs?: number; silenceListeners?: boolean } = {},
  ): Promise<{ stopped: number; stillRunning: number }> {
    const timeoutMs = opts.timeoutMs ?? 1500;

    if (opts.silenceListeners) this.eventHandlers.clear();

    const workers = new Set([...this.agents.values(), ...this.retiring]);
    let stopped = 0;
    for (const agent of workers) {
      const id = agent.getContext().id;
      if (agent.getStatus() === 'running' || agent.isSettling()) {
        try {
          agent.stop();
          stopped++;
          agentLogger.info({ agentId: id }, 'Agent stopped during shutdown');
        } catch {
          // Best effort
        }
      }
    }

    const running = (): string[] =>
      [...workers].filter(a => a.getStatus() === 'running' || a.isSettling()).map(a => a.getContext().id);

    const deadline = Date.now() + timeoutMs;
    let left = running();
    while (left.length > 0 && Date.now() < deadline) {
      await new Promise((r) => setTimeout(r, 25));
      left = running();
    }
    if (left.length > 0) {
      agentLogger.warn({ agentIds: left.slice(0, 10), count: left.length, timeoutMs },
        'Agents still running after stop — shutdown continuing without them');
    }
    return { stopped, stillRunning: left.length };
  }

  /**
   * Remove an agent (clean up)
   */
  remove(agentId: string): boolean {
    const agent = this.agents.get(agentId);
    if (agent) {
      if (agent.getStatus() === 'running' || agent.isSettling()) {
        agent.stop();
      }
      this.retainUntilSettled(agent);
      this.agents.delete(agentId);
      this.eventBuffers.delete(agentId);
      this.childrenByParent.delete(agentId);
      // Remove self from any parent's children set.
      for (const set of this.childrenByParent.values()) set.delete(agentId);
      agentLogger.info({ agentId }, 'Agent removed');
      return true;
    }
    return false;
  }

  /**
   * Stop all agents for a session
   */
  stopSession(sessionId: string, actorUserId?: string): number {
    const agents = this.getBySession(sessionId);
    let count = 0;
    for (const agent of agents) {
      if (this.stop(agent.getContext().id, { actorUserId })) {
        count++;
      }
    }
    return count;
  }

  /**
   * Stop all agents for a user
   */
  stopUser(userId: string, actorUserId?: string): number {
    const agents = this.getByUser(userId);
    let count = 0;
    for (const agent of agents) {
      if (this.stop(agent.getContext().id, { actorUserId })) {
        count++;
      }
    }
    return count;
  }

  /**
   * Stop every agent running in a workspace — or, with `userId`, that user's
   * agents there only. A space archived (all of them) or a member removed or
   * downgraded (theirs) stops at once (docs/plans/coworking-spec.md §5.9).
   * With `funding`, only agents funded that way (the sponsor left, §9.1).
   */
  stopWorkspace(workspaceId: string, userId?: string, opts: { funding?: AgentFunding } = {}): number {
    let count = 0;
    for (const agent of Array.from(this.agents.values())) {
      const context = agent.getContext();
      if (context.workspaceId !== workspaceId) continue;
      if (userId !== undefined && context.userId !== userId) continue;
      if (opts.funding !== undefined && context.funding !== opts.funding) continue;
      if (this.stop(context.id)) count++;
    }
    return count;
  }

  /**
   * Get info about all agents
   */
  list(): AgentInfo[] {
    return Array.from(this.agents.values()).map((worker) => {
      const context = worker.getContext();
      // For finished agents still in memory, freeze duration to completedAt-createdAt.
      // For running agents, fall back to the worker's live elapsed time so the UI
      // ticks. Without this, finished-but-not-yet-cleaned agents reported `0ms`
      // because the route only had createdAt to work with.
      const durationMs = context.completedAt
        ? context.completedAt.getTime() - context.createdAt.getTime()
        : worker.getElapsedMs();
      return {
        id: context.id,
        sessionId: context.sessionId,
        userId: context.userId,
        topic: context.topic,
        model: context.model,
        role: context.role,
        status: context.status,
        createdAt: context.createdAt,
        completedAt: context.completedAt,
        durationMs,
        totalTokens: worker.getTotalTokens(),
        iteration: worker.getIteration(),
        completionReason: readAgentCompletionReason(context.metadata),
      };
    }).sort((a, b) => new Date(b.createdAt).getTime() - new Date(a.createdAt).getTime());
  }

  /**
   * Get running agents count
   */
  agentsForEnvironmentRecheck(): AnyAgentWorker[] { return [...this.agents.values()].filter(worker => worker.getStatus() === 'running'); }

  getRunningCount(): number {
    return Array.from(this.agents.values()).filter(
      (a) => a.getStatus() === 'running'
    ).length;
  }

  /**
   * Get buffered events for an agent, optionally filtered by cursor.
   * Returns events with seq > afterSeq (or all if afterSeq is 0).
   */
  getEvents(agentId: string, afterSeq: number = 0): BufferedEvent[] {
    const buf = this.eventBuffers.get(agentId);
    if (!buf) return [];
    if (afterSeq === 0) return buf;
    return buf.filter(e => e.seq > afterSeq);
  }

  /**
   * Subscribe to agent events
   */
  onEvent(handler: (event: AgentEvent) => void): () => void {
    this.eventHandlers.add(handler);
    return () => this.eventHandlers.delete(handler);
  }

  /**
   * Clean up completed/failed agents older than maxAge. A finished worker
   * holds its whole history; past this window its detail and events are
   * served from the DB (`/agents/:id`, `/agents/:id/events`), and only a
   * running agent takes a follow-up message.
   */
  cleanup(maxAgeMs: number = AgentManager.FINISHED_RETENTION_MS): number {
    const now = Date.now();
    const removed = new Set<string>();

    for (const [id, worker] of this.agents) {
      const context = worker.getContext();
      const status = worker.getStatus();

      if (
        (status === 'completed' || status === 'failed' || status === 'stopped') &&
        now - context.updatedAt.getTime() > maxAgeMs
      ) {
        this.retainUntilSettled(worker);
        this.agents.delete(id);
        this.eventBuffers.delete(id);
        removed.add(id);
      }
    }
    const count = removed.size;
    if (count > 0) this.pruneChildIndex(removed);

    if (count > 0) {
      agentLogger.info({ count }, 'Cleaned up old agents');
    }

    return count;
  }

  /**
   * Drop the cascade edges to `removed` agents. A removed parent's entry is
   * kept while any of its children still is in memory: `stop(parent,
   * {cascade})` reaches them through it even after the parent was cleaned up.
   */
  private pruneChildIndex(removed: ReadonlySet<string>): void {
    for (const [parentId, children] of this.childrenByParent) {
      for (const childId of removed) children.delete(childId);
      if (children.size === 0) this.childrenByParent.delete(parentId);
    }
  }

  /**
   * Start periodic cleanup
   */
  startPeriodicCleanup(intervalMs: number = 300000): () => void {
    sweepTemporaryDirectories();
    const interval = setInterval(() => {
      sweepTemporaryDirectories();
      this.cleanup();
    }, intervalMs);
    return () => clearInterval(interval);
  }
}

// Singleton instance
let managerInstance: AgentManager | null = null;

export function getAgentManager(): AgentManager {
  if (!managerInstance) {
    managerInstance = new AgentManager();
    const owner = managerInstance;
    getSettingsService().onChange((key, value, oldValue) => {
      if (key !== 'security.executionEnvironments') return;
      const current = Array.isArray(value) ? value : [];
      const previous = Array.isArray(oldValue) ? oldValue : [];
      for (const worker of owner.agentsForEnvironmentRecheck()) {
        const id = worker.getContext().metadata.executionEnvironmentId;
        if (typeof id !== 'string') {
          // A new default/project match must not move an already running legacy worker mid-call.
          if (executionEnvironmentFor(worker.getContext())) owner.stop(worker.getContext().id, { cascade: true, actorUserId: worker.getContext().userId });
          continue;
        }
        const next = current.find(entry => entry.id === id);
        const prior = previous.find(entry => entry.id === id);
        if (!next?.enabled || JSON.stringify(next) !== JSON.stringify(prior)) owner.stop(worker.getContext().id, { cascade: true, actorUserId: worker.getContext().userId });
      }
    });
  }
  return managerInstance;
}
