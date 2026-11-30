import { createAgentActivityTools } from './activity-tools';
import { createActionRecoveryTools } from './recovery-tools';
import { proposedPipelinePermissionProfileSchema } from '@/shared/pipeline-permissions';
import { z } from 'zod';
import { pipelineRepository } from '@/db/repositories/pipeline-repository';
import { MEMORY_KINDS } from '@/db/schema/memories';
import { createPipelineRecoveryTools } from './pipeline-tools';
import { stripPipelineControlBlocks } from './handoff';
import type { AgentWorker, ToolHandler } from '@/core/agent-worker';
import { createSteerChildTool } from '@/core/swarm/steer-tool';
import { createCollectChildrenTool } from '@/core/swarm/collect-tool';
import { createListLanesTool } from '@/core/swarm/lanes-tool';
import { createLateBoundSpawnChildHooks, createSpawnChildTool } from '@/core/swarm/swarm-tool';
import {
  type AgentNode,
  getLevelDefault,
  type PendingChild,
} from '@/core/swarm/types';
import { coreLogger } from '@/utils/logger';
import { canonical, runIdempotent } from '@/core/idempotency';
import type { AgentContext } from '@/core/types';
import { sha256 } from '@/utils/crypto';
import type { AgentService } from './service';
import { createWorkPlanTools, submitWorkPlan } from './work-plan-tools';

// Session-scoped idempotency for `remember_this`. A spinning root agent (esp.
// a weak model idling while children run) can call it many times with the same
// or trivially reworded fact. Short-circuit an exact repeat within the session
// so we neither run the slow LLM judge nor mint duplicate rows. Per-process Map,
// 30-min TTL; check-only vs mark-on-success split mirrors the messaging dedup
// (mark only after a real outcome so a transient judge failure can still retry).
const REMEMBERED_THIS_SESSION = new Map<string, number>(); // key -> expiresAt (epoch ms)
const REMEMBER_TTL_MS = 30 * 60_000;
function rememberKey(userId: string, sessionId: string, factType: string, fact: string): string {
  // Normalize only case + whitespace — do NOT strip punctuation. Stripping
  // sign/symbol chars collapsed distinct facts (e.g. "+5 hours" vs "-5 hours")
  // into one key and silently dropped the second. factType is part of the key
  // so the same text under different types stays distinct.
  const norm = fact.toLowerCase().replace(/\s+/g, ' ').trim();
  return `${userId}|${sessionId}|${factType}|${norm}`;
}
function recentlyRemembered(key: string): boolean {
  const now = Date.now();
  for (const [k, exp] of REMEMBERED_THIS_SESSION) if (exp <= now) REMEMBERED_THIS_SESSION.delete(k);
  return (REMEMBERED_THIS_SESSION.get(key) ?? 0) > now;
}
function markRemembered(key: string): void {
  REMEMBERED_THIS_SESSION.set(key, Date.now() + REMEMBER_TTL_MS);
}

/**
 * Hook refs the root agent passes in so we can wire `spawn_child`'s
 * detach hooks and `collect_children` BEFORE the worker is created. The
 * service populates both refs after `agentManager.spawn` returns.
 */
export interface RootSwarmRefs {
  /** Hooks slot wired to the worker's pending-child map. Tools read this lazily. */
  detachHookRef: {
    current: {
      registerPendingChild: (pc: PendingChild) => void;
      pendingDetachedCount: () => number;
    } | null;
  };
  /** Worker handle for `collect_children` to await pending detached results. */
  workerRef: { current: AgentWorker | null };
}

/**
 * Create meta-tools for the root agent agent.
 * These are ToolHandlers that the root agent LLM can call via function calling.
 * Instead of filesystem/shell/git, these control the orchestration flow.
 *
 * `spawn_child` is the general delegation mechanism (see swarm-design.md).
 * `create_pipeline` is the USER's workflow primitive, not the model's: their
 * order, their per-stage prompts, and it is reached through `list_tools` when
 * they ask for staged work by name. It is registered on every root turn and
 * advertised on none (`discoverOnly`) — offering it up front cost ~1.6k tokens
 * of schema per call for a branch taken zero times in a full arena round.
 * Pipelines are single-shot — once one is created, no further delegation is
 * allowed in this turn.
 */
export function createMetaTools(
  rootAgent: AgentService,
  options?: {
    parentNode?: AgentNode;
    swarmRefs?: RootSwarmRefs;
    lite?: boolean;
    /** Open tasks taken on in this group-channel thread: adds `complete_taken_task`. */
    takenTasks?: ReadonlyArray<{ id: string; title: string }>;
  },
): ToolHandler[] {
  // Lite mode (small models): expose only `spawn_child` (flat schema) +
  // `remember_this`. Detach/collect/pipeline/pii/reflect/status are dropped —
  // a small model can't juggle them, and single-step delegation doesn't need
  // them. Built below, then filtered just before return.
  const lite = options?.lite === true;
  // Pipeline gate: once `create_pipeline` runs, further delegation is blocked.
  // `spawn_child` is NOT gated — multiple swarm calls per turn are explicitly
  // allowed (swarm-design.md §Spawn Mechanics).
  let pipelineCreated = false;
  /** The pipeline created this turn under a `clientRequestId`, replayed to a retry with that key. */
  let created: { key: string; result: Promise<unknown> } | undefined;
  const isCreatedPipeline = (value: unknown): value is { id: string; status?: string } =>
    !!value && typeof value === 'object' && typeof (value as { id?: unknown }).id === 'string';

  const PIPELINE_ALREADY_CREATED_MSG =
    'A pipeline has already been created for this request. ' +
    'Summarize its verified status for the user. ' +
    'Use get_pipeline_status to monitor this handle, or resume_pipeline to recover a failed run.';

  const trackPipeline = (id: string, completion: Promise<unknown>, taskBrief = 'Resume pipeline') => {
    const startedAt = Date.now();
    options?.swarmRefs?.detachHookRef.current?.registerPendingChild({
      childId: id, kind: 'pipeline', startedAt, taskBrief, topic: 'pipeline',
      promise: completion.then(async result => {
        const pipeline = await pipelineRepository.findById(id);
        // The run's report as text, control blocks removed — not the raw `{pipelineId, result}` wrapper (#7).
        const report = (result as { result?: unknown } | null)?.result;
        return { nodeId: id, kind: 'agent' as const, status: pipeline?.status === 'completed' ? 'ok' as const : 'tool_error' as const,
          output: stripPipelineControlBlocks(typeof report === 'string' ? report : pipeline?.summary ?? ''), usedTokens: 0, durationMs: Date.now() - startedAt, spawnedChildren: [],
          notes: 'Pipeline stage usage is recorded separately. Synthesize verified results; never forward raw stage reports.' };
      }).catch(error => ({ nodeId: id, kind: 'agent' as const, status: 'tool_error' as const,
        output: error instanceof Error ? error.message : String(error), usedTokens: 0,
        durationMs: Date.now() - startedAt, spawnedChildren: [] })),
    });
  };
  const tools: ToolHandler[] = [...createAgentActivityTools(), ...createActionRecoveryTools(), ...createWorkPlanTools(), ...createPipelineRecoveryTools(trackPipeline)];

  // Swarm: register `spawn_child` on the Root agent (depth 0). With
  // `swarmRefs` we also enable detach mode + `collect_children`, so the
  // root agent can fire-and-forget parallel children, narrate while they
  // run, and pick up their results before its final reply. Without the
  // refs (legacy unit-test callers) the tool stays in await-only mode.
  if (options?.parentNode) {
    const refs = options.swarmRefs;
    if (refs) {
      // Full AND lite: enable detach + `collect_children`. Lite keeps the flat
      // spawn_child schema but can now fan out and pick up results explicitly
      // (P1.2) instead of always falling into the auto-collect safety net.
      const detachHookRef = refs.detachHookRef;
      tools.push(
        createSpawnChildTool(
          options.parentNode,
          undefined,
          createLateBoundSpawnChildHooks(
            detachHookRef,
            () => getLevelDefault(0).maxPendingDetached,
          ),
          lite ? { lite: true } : undefined,
        ),
      );
      tools.push(createCollectChildrenTool(options.parentNode, refs.workerRef), createSteerChildTool(refs.workerRef));
      options.parentNode.allowedToolIds.add('steer_child');
      options.parentNode.allowedToolIds.add('collect_children');
    } else {
      // No refs (legacy unit-test call-sites): await-only single spawn.
      tools.push(createSpawnChildTool(options.parentNode, undefined, undefined, lite ? { lite: true } : undefined));
    }
    // Read-only lane bindings + health, beside the tool that uses them.
    // `discoverOnly`; dropped in lite mode by the filter below.
    tools.push(createListLanesTool());
  }

  /** One create_pipeline call; `requestKey` keeps its outcome across turns. */
  async function createPipelineOnce(args: Record<string, unknown>, context: AgentContext, requestKey: string | undefined): Promise<unknown> {
    // Validate template exists before creating pipeline
    const templateName = args.templateName as string;
    const { listAvailableTemplates } = await import('./templates');
    const userId = context.userId;
    const templates = await listAvailableTemplates(userId);
    const templateNames = templates.map(t => t.name);
    const match = templates.find(t =>
      t.name.toLowerCase() === templateName.toLowerCase() || t.id === templateName
    );
    if (!match) {
      return `Template "${templateName}" not found. Available templates: ${templateNames.join(', ') || 'none'}. ` +
        (templateNames.length === 0
          ? 'No templates exist. Use spawn_child for any delegation needs, or ask the user to create a pipeline template.'
          : 'Use one of the listed templates, or use spawn_child for simpler tasks.');
    }

    const startPipeline = async (): Promise<unknown> => {
      pipelineCreated = true;
      try {
        return await new Promise((resolve, reject) => {
          const completion = rootAgent.createAndRunPipeline(
            args.title as string,
            match.name,
            args.description as string,
            context,
            {
              onCreated: id => {
                trackPipeline(id, completion, args.description as string);
                resolve({ id, status: 'running', message: 'Pipeline started. Use get_pipeline_status to monitor or collect_children to await its outcome; do not claim completion until it finishes.' });
              },
              permissionProfile: args.permissionProfile,
              maxRetries: args.maxRetries as number | undefined,
              maxParallelItems: args.maxParallelItems as number | undefined,
              params: (args.params as Record<string, unknown> | undefined) ?? undefined,
            },
          );
          void completion.then(resolve, error => {
            coreLogger.error({ error }, 'Pipeline execution failed');
            reject(error);
          });
        });
      } catch (err) {
        // The pipeline never actually started (e.g. param-validation failure)
        // — release the one-shot gate so the model can retry with fixed params
        // in the same turn. Surface the reason.
        pipelineCreated = false;
        // …and LOG it. Returning the reason only to the model made this
        // failure invisible: a run died here, the model then emitted three
        // thinking-only turns and gave up, and the operator saw "I was unable
        // to generate a response" with not one line in the log saying a
        // pipeline had failed to start. The model's transcript is not an
        // operator-visible surface.
        coreLogger.error(
          { err: (err as Error).message, template: match.name, params: args.params },
          'create_pipeline failed to start the pipeline',
        );
        return `Pipeline could not start: ${(err as Error).message}`;
      }
    };

    if (requestKey) {
      // Across turns the per-turn gate is gone; the retry key carries it:
      // one pipeline per (user, key) for 24 h.
      const outcome = await runIdempotent<unknown>({
        userId,
        scope: 'tool.create_pipeline',
        key: requestKey,
        fingerprint: sha256(canonical([match.name, args.title ?? null, args.description ?? null, args.params ?? null])),
        run: () => startPipeline(),
        keep: isCreatedPipeline,
      });
      if (outcome.kind === 'mismatch') {
        return `clientRequestId "${requestKey}" was already used for a different create_pipeline request. Use a new clientRequestId for new work.`;
      }
      if (outcome.kind === 'in_progress') {
        return `A create_pipeline call with clientRequestId "${requestKey}" is still starting. Do not create another; check list/get_pipeline_status shortly.`;
      }
      if (outcome.kind === 'replayed' && isCreatedPipeline(outcome.value)) {
        pipelineCreated = true;
        const pipeline = await pipelineRepository.findById(outcome.value.id).catch(() => null);
        const result = {
          ...outcome.value,
          status: pipeline?.status ?? outcome.value.status,
          replayed: true,
          message: `Pipeline ${outcome.value.id} was already created for this clientRequestId; it was not started again. Use get_pipeline_status to monitor it.`,
        };
        return result;
      }
      return outcome.value;
    }
    return startPipeline();
  }

  tools.push(
    {
      name: 'create_pipeline',
      // User-directed, not model-chosen: a pipeline is the user's workflow in the
      // user's order, so it is reached through `list_tools` when they ask for
      // one by name. See ToolHandler.discoverOnly.
      discoverOnly: true,
      description:
        'For unattended/overnight work, include permissionProfile with executionScope="run", the actual repository root(s), required hostServices and overnight=true. The user approves shell work and network/credential use for the whole run once; do not enumerate commands. This covers new scripts, deployment, cleanup and verification across stages/resumes. executionScope="commands" is available only when the user explicitly wants a narrow legacy allowlist. Never invent approval or broaden a denied scope. Start ordered development stages and immediately return a pipeline handle. Use get_pipeline_status to monitor and resume_pipeline to recover. A pipeline plans work into items, then runs implement -> test -> review -> QA ONCE PER ITEM; a failing QA verdict sends the item back to the implementer with its evidence (up to 3 times) before asking you. ' +
        'Use this when dependent implementation and verification stages justify the coordination cost, or the user requests that workflow. Done should be checkable with a test suite, build or type-check. For independent specialist tasks use spawn_child; for a bounded fix you can implement and verify with your own tools, work directly. Child scorers also support verification and bounded retry. ' +
        'DO NOT use a pipeline for a question, lookup, explanation, writing task or read-only analysis/audit/review. Answer directly when your tools suffice, otherwise use a focused specialist. Do not use a pipeline to restart investigation or implementation already completed by General or another child. ' +
        'create_pipeline may only be invoked ONCE per request. Summarize its verified outcome in your own final response; do not forward raw stage reports or control blocks. ' +
        'IMPORTANT: You MUST call list_pipeline_templates first to get valid template names. Do NOT invent template names.',
      parameters: {
        type: 'object',
        properties: {
          title: {
            type: 'string',
            description: 'Short title for the pipeline',
          },
          templateName: {
            type: 'string',
            description:
              'Exact name or ID of an existing pipeline template. Call list_pipeline_templates first to see available templates.',
          },
          description: {
            type: 'string',
            description: 'Detailed description of what the pipeline should achieve',
          },
          permissionProfile: z.toJSONSchema(proposedPipelinePermissionProfileSchema),
          maxRetries: {
            type: 'number',
            description: 'Max QA retry attempts before escalating (default 3)',
          },
          maxParallelItems: {
            type: 'integer',
            minimum: 1,
            maximum: 32,
            description: 'Plan items that may run at the same time, each in its own git worktree (default 1 = one at a time). ' +
              'Only when the user asks for parallel work: it spends the token pool faster. Items run side by side only when ' +
              'their declared dependsOn and touches allow it.',
          },
          params: {
            type: 'object',
            description:
              'Recipe parameter values (for parameterized templates), as a key→value object. ' +
              'Call list_recipes to see a template’s parameters. Omit for unparameterized templates.',
          },
          clientRequestId: {
            type: 'string',
            description:
              'Optional retry key. Pass a fresh unique value; when retrying this same request after a timeout or lost ' +
              'response (in this turn or a later one), pass the SAME value: the pipeline it already created is returned ' +
              'instead of starting a second one.',
          },
        },
        required: ['title', 'templateName', 'description'],
      },
      execute: async (args, context) => {
        const requestKey = typeof args.clientRequestId === 'string' && args.clientRequestId.trim()
          ? args.clientRequestId.trim() : undefined;
        // The same key again this turn joins that call, finished or still starting.
        if (requestKey && created?.key === requestKey) return created.result;
        if (pipelineCreated) throw new Error(PIPELINE_ALREADY_CREATED_MSG);
        const attempt = createPipelineOnce(args, context, requestKey);
        if (requestKey && !created) {
          const entry = { key: requestKey, result: attempt };
          created = entry;
          const drop = () => { if (created === entry) created = undefined; };
          attempt.then(value => { if (!isCreatedPipeline(value)) drop(); }, drop);
        }
        return attempt;
      },
    },
    {
      name: 'list_recipes',
      // User-directed, not model-chosen: a pipeline is the user's workflow in the
      // user's order, so it is reached through `list_tools` when they ask for
      // one by name. See ToolHandler.discoverOnly.
      discoverOnly: true,
      description:
        'List available recipes (parameterized pipeline templates) with their typed parameters. ' +
        'Call before invoke_recipe / create_pipeline with params so you supply the right inputs.',
      parameters: { type: 'object', properties: {} },
      execute: async (_args, context) => {
        const { listRecipes } = await import('./templates');
        const recipes = await listRecipes(context.userId);
        if (recipes.length === 0) return 'No recipes configured. Ask the user to create one in the Pipelines page.';
        return recipes
          .map((r) => {
            const params = r.parameters.length
              ? r.parameters
                  .map((p) => `${p.key}:${p.inputType}${p.requirement === 'required' ? '*' : ''}`)
                  .join(', ')
              : 'none';
            return `- **${r.name}**${r.isPreset ? ' (preset)' : ''}: ${r.description || 'No description'} ` +
              `(${r.stageCount} stages; params: ${params})`;
          })
          .join('\n');
      },
    },
    {
      name: 'invoke_recipe',
      // User-directed, not model-chosen: a pipeline is the user's workflow in the
      // user's order, so it is reached through `list_tools` when they ask for
      // one by name. See ToolHandler.discoverOnly.
      discoverOnly: true,
      description:
        'Start a recipe (parameterized pipeline template) and return a pipeline handle. ' +
        'Call list_recipes first to see the recipe’s parameters. Equivalent to create_pipeline with params.',
      parameters: {
        type: 'object',
        properties: {
          recipeName: { type: 'string', description: 'Exact recipe (template) name or ID.' },
          title: { type: 'string', description: 'Short title for this run.' },
          description: { type: 'string', description: 'What this run should achieve.' },
          params: { type: 'object', description: 'Recipe parameter values as a key→value object.' },
        },
        required: ['recipeName', 'description'],
      },
      execute: async (args, context) => {
        const create = tools.find(tool => tool.name === 'create_pipeline');
        if (!create) throw new Error('Pipeline creation tool is unavailable');
        return create.execute({
          title: args.title || args.recipeName,
          templateName: args.recipeName,
          description: args.description,
          params: args.params,
        }, context);
      },
    },
    {
      name: 'list_pipeline_templates',
      // User-directed, not model-chosen: a pipeline is the user's workflow in the
      // user's order, so it is reached through `list_tools` when they ask for
      // one by name. See ToolHandler.discoverOnly.
      discoverOnly: true,
      description:
        'List available pipeline templates that can be used with create_pipeline. ' +
        'Returns template names, descriptions, and stage counts.',
      parameters: {
        type: 'object',
        properties: {},
      },
      execute: async (_args, context) => {
        const { listAvailableTemplates } = await import('./templates');
        const userId = context.userId;
        const templates = await listAvailableTemplates(userId);
        if (templates.length === 0) {
          return 'No pipeline templates configured. Ask the user to create pipeline templates in the Pipelines page.';
        }
        return templates.map(t =>
          `- **${t.name}**${t.isPreset ? ' (preset)' : ''}: ${t.description || 'No description'} (${t.stageCount} stages)`
        ).join('\n');
      },
    },
    {
      name: 'filter_pii',
      description:
        'Filter personally identifiable information (emails, phone numbers, API keys, etc.) from text before forwarding to external models. Use this before passing user content to non-local models.',
      parameters: {
        type: 'object',
        properties: {
          text: {
            type: 'string',
            description: 'Text to filter PII from',
          },
        },
        required: ['text'],
      },
      execute: async (args) => {
        return rootAgent.filterPIIText(args.text as string);
      },
    },
    {
      name: 'remember_this',
      // A memory row carries its embedding (dedup probe + recall vector).
      requires: ['embedding'],
      description:
        'Promote one durable fact about the user into long-term memory. Use SPARINGLY — only when the user states something the next session genuinely needs to recall (preference, profile fact, recurring workflow note). Do NOT use for one-shot intents, transient task state, or facts about anyone other than the user. The fact must be one sentence, third-person about the user, and `quote` must be copied word for word from one of the user\'s own messages in this conversation — something only a web page, a file or a tool said is refused. PII is auto-redacted; do not pre-redact.',
      parameters: {
        type: 'object',
        properties: {
          fact: {
            type: 'string',
            description: 'One sentence, third-person about the user. Example: "The user prefers tabs over spaces for indentation."',
          },
          fact_type: {
            type: 'string',
            enum: ['preference', 'profile', 'relationship', 'skill_observation', 'workflow_note'],
            description: 'Canonical fact category. Pick the closest match.',
          },
          confidence: {
            type: 'number',
            description: 'Confidence 0.5–1.0. Use 1.0 for explicit statements ("I always use tabs"), 0.5 for inferred.',
          },
          quote: {
            type: 'string',
            description: 'The user\'s own words that state the fact, copied exactly from one of their messages in this conversation (at least three words, at most 200 characters, containing the key words of the fact). Example: "I always indent with tabs".',
          },
          kind: {
            type: 'string',
            enum: [...MEMORY_KINDS],
            description: 'fact, preference, plan (they intend to do it), event (happens at a time) or possession (they own or use it).',
          },
        },
        required: ['fact', 'fact_type', 'quote'],
      },
      execute: async (args, context) => {
        const fact = String(args.fact).trim();
        if (fact.length < 5) {
          return { stored: false, reason: 'fact too short' };
        }
        const factType = String(args.fact_type);
        const confidence = typeof args.confidence === 'number'
          ? Math.max(0.5, Math.min(1.0, args.confidence as number))
          : 1.0;

        // Session idempotency: skip the (slow) judge if we already handled this
        // exact fact earlier in the session — stops a spinning root agent from
        // re-remembering the same thing over and over.
        const sessionId = context.sessionId ?? '';
        const dedupKey = sessionId ? rememberKey(context.userId, sessionId, factType, fact) : '';
        if (dedupKey && recentlyRemembered(dedupKey)) {
          return { stored: false, action: 'NOOP', reason: 'already handled this fact earlier in the session' };
        }

        // Only the owner's own words: the quote must be in one of their
        // recent messages in this session (read from the database), so a
        // fact a web page or tool result talked the agent into is refused.
        if (!sessionId) return { stored: false, reason: 'no conversation to quote the user from' };
        const { checkQuoteBasis, judgeAndApply } = await import('@/core/memory');
        const { loadRecentOwnerMessages } = await import('@/core/memory/owner-messages');
        const owner = await loadRecentOwnerMessages(context.userId, sessionId);
        const verdict = checkQuoteBasis(typeof args.quote === 'string' ? args.quote : undefined, fact, owner.map((m) => m.id), owner);
        if (!verdict.ok) {
          return { stored: false, reason: `quote not accepted (${verdict.reason}): it must be copied from one of the user's own messages in this conversation` };
        }
        const kind = MEMORY_KINDS.find((k) => k === args.kind);
        const outcomes = await judgeAndApply(
          [{ factType, content: fact, confidence, ...(kind ? { kind } : {}), basis: verdict.basis, status: 'stated' }],
          {
            userId: context.userId,
            workspaceId: (context.workspaceId ?? null) as string | null,
            agentScope: null,
          },
        );
        const outcome = outcomes[0];
        if (!outcome) return { stored: false, reason: 'judge returned no outcome' };
        if (dedupKey) markRemembered(dedupKey); // record only after a real outcome
        return {
          stored: outcome.action !== 'NOOP',
          action: outcome.action,
          memory_id: outcome.memoryId,
          fact: outcome.candidate.content, // PII-redacted form
        };
      },
    },
    {
      name: 'reflect',
      description:
        'Answer "what are you doing?" / "what\'s happening?" / "status?" without spawning. Reads the live swarm tree for this session and returns a persona-flavored summary of which arms are running, completed, or idle. Use this when the user asks about CURRENT state, NOT when they want new work done. Free — no LLM call, no spawn.',
      parameters: {
        type: 'object',
        properties: {},
      },
      execute: async (_args, context) => {
        try {
          const { swarmNodeRepository } = await import('@/core/swarm/node-repository');
          const { resolvePersonaForUser } = await import('@/core/personas/resolver');
          const persona = await resolvePersonaForUser(context.userId);
          const sessionId = context.sessionId;
          if (!sessionId) {
            return `${persona.name} has no session — nothing to reflect on.`;
          }
          const nodes = await swarmNodeRepository.findByRootSession(sessionId);

          const running = nodes.filter(n => n.status === 'running');
          const completed = nodes.filter(n => n.status === 'completed' || n.status === 'cache_hit');
          const failedStatuses: Array<typeof nodes[number]['status']> = [
            'cancelled', 'tool_error', 'provider_error', 'budget', 'timeout', 'denied', 'concurrency_limit',
          ];
          const failed = nodes.filter(n => failedStatuses.includes(n.status));

          if (nodes.length === 0) {
            return `${persona.name} has not dispatched any arms yet in this session.`;
          }

          const lines: string[] = [];
          if (running.length > 0) {
            const roles = running.map(n => `${n.role}${n.subtopic ? `(${n.subtopic})` : ''}`).join(', ');
            lines.push(`Running: ${roles}`);
          }
          if (completed.length > 0) {
            lines.push(`Completed this session: ${completed.length} arm${completed.length === 1 ? '' : 's'}.`);
          }
          if (failed.length > 0) {
            lines.push(`Failed: ${failed.length}. Octipus has not papered over them.`);
          }
          if (running.length === 0 && completed.length > 0) {
            lines.push(`No arms are running right now. ${persona.name} is waiting on you.`);
          }
          return lines.join(' ');
        } catch (err) {
          return `Reflection failed: ${(err as Error).message}`;
        }
      },
    },
    {
      name: 'remember_about_self',
      description:
        'Promote one durable fact about YOURSELF (the rootAgent persona) into the user\'s persona profile. Use ONLY when the user explicitly tells you to change how YOU behave, sound, or refer to yourself ("don\'t apologize for slow responses", "summarize in bullets", "stop saying \\"sure\\""). Do NOT use for facts about the user (those go to `remember_this`). The fact must be one short sentence describing how you should behave going forward. Stored on the per-user assistant profile and re-injected into your prompt next turn.',
      parameters: {
        type: 'object',
        properties: {
          fact: {
            type: 'string',
            description: 'One sentence describing how you (the persona) should behave. Example: "Always summarize in bullets." or "Stop apologizing for slow responses."',
          },
        },
        required: ['fact'],
      },
      execute: async (args, context) => {
        const fact = String(args.fact || '').trim();
        if (fact.length < 4) return { stored: false, reason: 'fact too short' };
        if (fact.length > 280) return { stored: false, reason: 'fact too long (max 280 chars)' };
        try {
          const { getPersonaProfileRepository } = await import('@/core/personas/repository');
          const { getPersonaRegistry } = await import('@/core/personas/registry');
          const repo = getPersonaProfileRepository();
          let profile = await repo.findForUser(context.userId);
          if (!profile) {
            await getPersonaRegistry().ensureLoaded();
            const base = getPersonaRegistry().getDefault();
            profile = await repo.create(context.userId, base.name, {
              presetId: base.id,
              pronouns: base.pronouns,
              tone: base.tone,
              narration: base.defaults.narration,
              extras: [],
            });
          }
          const updated = await repo.addExtraFact(profile.id, fact);
          return {
            stored: !!updated,
            persona_profile_id: profile.id,
            fact,
          };
        } catch (err) {
          return { stored: false, error: (err as Error).message };
        }
      },
    },
    {
      name: 'exit_plan_mode',
      description:
        'Save and submit your finished proposal, then end the planning turn. First use ' +
        'update_work_plan to publish the actual future implementation steps, all pending. Call this ' +
        'once, as the last tool call of the turn, with the complete plan as markdown starting with a ' +
        '# title. It saves that full document on the visible work plan. It does not disable plan mode, ' +
        'approve the plan, or start implementation.',
      parameters: {
        type: 'object',
        properties: {
          plan: {
            type: 'string',
            description:
              'The complete plan as markdown. State the goal and how you will know it worked, group ' +
              'the changes by subsystem, name the files and interfaces involved, and call out the ' +
              'assumptions you made and the edge cases you are choosing not to handle.',
          },
        },
        required: ['plan'],
      },
      // TERMINAL. Submitting the plan ends the turn — `final` disables tools for
      // the remaining iterations.
      //
      // The first cut cleared `planMode` here and let the turn continue. The
      // model promptly called `exit_plan_mode` early, which turned the mode off
      // mid-turn, and then edited the file it had just been asked to plan —
      // spawning a child that inherited a session no longer in plan mode. The
      // tool that ends planning must not also be the tool that unlocks acting.
      final: true,
      execute: async (args, context) => {
        const plan = typeof args.plan === 'string' ? args.plan.trim() : '';
        if (!plan) {
          throw new Error('exit_plan_mode requires the plan itself — call it with the full markdown.');
        }
        const saved = await submitWorkPlan(context.sessionId, context.userId, plan);
        // The flag STAYS ON. Submitting a proposal and changing the session's
        // tool availability are separate operations, and neither starts work.
        coreLogger.info(
          { sessionId: context.sessionId, planChars: plan.length, ...saved },
          'Plan saved and submitted for review',
        );
        return {
          submitted: true,
          ...saved,
          plan,
          note:
            'Plan saved and submitted for review. Present it to the user and STOP. Plan mode remains ' +
            'on. The user may request revisions or explicitly turn plan mode off later; `/plan off` ' +
            'only changes tool availability and does not approve this plan or start implementation.',
        };
      },
    },
    {
      name: 'request_user_approval',
      description:
        'Pause execution and ask the user for approval before proceeding. Use this at important decision points (e.g., before starting implementation after a plan is created).',
      parameters: {
        type: 'object',
        properties: {
          summary: {
            type: 'string',
            description: 'Summary of what has been done so far',
          },
          question: {
            type: 'string',
            description: 'The specific question or decision for the user',
          },
          options: {
            type: 'array',
            items: { type: 'string' },
            description: 'Optional list of choices for the user',
          },
        },
        required: ['summary', 'question'],
      },
      execute: async (args, context) => {
        return rootAgent.requestApproval(
          args.summary as string,
          args.question as string,
          context,
          args.options as string[] | undefined,
        );
      },
    },
    {
      name: 'send_status_update',
      description:
        'Send a brief, persistent chat message for a meaningful finding, blocker or change of direction during a task. ' +
        'Work quietly otherwise: no routine narration, heartbeats or tool-by-tool summaries. Do not repeat an update already sent as public text. ' +
        'DO NOT use this to deliver the final answer — the final answer is your plain-text ' +
        'reply in the next LLM turn after all tool calls return. ' +
        'NEVER call send_status_update as your terminal action: after a child returns, respond directly. ' +
        'Use only when the user benefits from hearing the update before the task finishes.',
      parameters: {
        type: 'object',
        properties: {
          message: {
            type: 'string',
            description: 'A concise finding, blocker or change of direction that matters to the user now. Not the final answer.',
          },
          stage: {
            type: 'string',
            description: 'Current stage name (e.g., "Research", "Synthesis")',
          },
          progress: {
            type: 'number',
            description: 'Progress percentage (0-100)',
          },
        },
        required: ['message'],
      },
      execute: async (args, context) => {
        const message = args.message as string;
        // Safety net: some LLMs use `send_status_update` as their terminal
        // action instead of returning plain text. Stash the last message on
        // the agent context — if the worker ends with empty content, the
        // root agent service falls back to this so the user sees SOMETHING
        // instead of a blank reply.
        const meta = context.metadata as Record<string, unknown>;
        meta.lastStatusMessage = message;
        if (typeof args.progress === 'number') meta.lastStatusProgress = args.progress;
        return rootAgent.sendStatusUpdate(
          message,
          context,
          args.stage as string | undefined,
          args.progress as number | undefined,
        );
      },
    },
  );

  if (options?.takenTasks?.length) tools.push(createCompleteTakenTaskTool());

  if (lite) {
    return tools.filter(
      (t) => t.name === 'get_agent_activity' || t.name === 'spawn_child' || t.name === 'collect_children' || t.name === 'steer_child' || t.name === 'remember_this' || t.name === 'get_work_plan' || t.name === 'update_work_plan' || t.name === 'exit_plan_mode' || t.name === 'complete_taken_task',
    );
  }
  return tools;
}

/**
 * `complete_taken_task`: close a task the member took on in this group
 * thread, with the result as a board comment (docs/plans/group-chat-bot.md
 * §5). Only offered while the thread has open tasks, and it reaches only
 * those (`completeTakenTask` re-checks); the tasks tool's general write stays
 * behind its ASK.
 */
export function createCompleteTakenTaskTool(): ToolHandler {
  return {
    name: 'complete_taken_task',
    // The same text whatever is open: tool definitions are the start of the
    // prompt, so a description listing the open ids changed it whenever a task
    // was taken or closed — a cold prompt cache for the whole conversation and
    // a cold restart of a CLI session. The ids are in the turn's taken-tasks
    // block (`takenTasksContext`), next to their fenced titles.
    description:
      "Mark a task you took on in this channel thread as done, with a short result for the requester's board. "
      + 'Call it only when the requested work is complete, not while you still need something from the requester. '
      + 'The open task ids are listed in the TAKEN TASKS block of this turn.',
    parameters: {
      type: 'object',
      properties: {
        taskId: { type: 'string', description: 'The id of the task to close' },
        result: { type: 'string', description: 'What was done, in a few sentences; kept as a comment on the task' },
      },
      required: ['taskId', 'result'],
    },
    replaySafety: 'mutation',
    execute: async (args, context) => {
      const { completeTakenTask } = await import('@/core/channels/taken-tasks');
      const { agentPrincipal } = await import('@/security/principal');
      const outcome = await completeTakenTask({
        userId: context.userId,
        sessionId: context.sessionId,
        taskId: String(args.taskId ?? ''),
        result: String(args.result ?? ''),
        agentId: context.id,
        // In a room the tasks are the space's (§9.4).
        ...(context.space ? { space: agentPrincipal(context) } : {}),
      });
      return outcome.ok
        ? { completed: true, note: `"${outcome.title}" is closed on the requester's board, and a ✅ line is posted in the thread. Now give your final reply.` }
        : { error: outcome.error };
    },
  };
}
