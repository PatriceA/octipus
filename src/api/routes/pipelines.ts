import { canActInSession } from '@/core/rooms/access';
import type { Static } from '@sinclair/typebox';
import { desc, eq, isNull, or } from 'drizzle-orm';
import { type AgentScope, buildAgentContext, resolveAgentScope, withAgentUsage } from '@/core/agent/context';
import { can, SpaceError, spaceErrorStatus } from '@/security/space-access';
import { normalizeAcceptance } from '@/tools/plan';
import { checkDependencies, normalizeTouches } from '@/shared/pipeline-lanes';
import { Elysia, t } from '@/api/http';
import { apiContext } from '@/api/context';
import { idempotent } from '@/api/idempotency';
import { getAgentService, getPipelineManager } from '@/core/agent';
import { ROOT_ROLE } from '@/core/agent/types';
import { getModelRegistry } from '@/models/model-registry';
import { channelCanPrompt } from '@/security/approval-policy';
import { generateId } from '@/utils/crypto';
import { validatePipelineStages } from '@/core/agent/pipeline-validation';
import { pipelineBudget } from '@/core/agent/pipeline-budget';
import { validateRecipeParameterDefs, validateRecipeParameterRefs } from '@/core/agent/recipe-params';
import {
  exportRecipe,
  importRecipe,
  listAvailableTemplates,
  parseRecipeExport,
  recipeStepRoleErrors,
} from '@/core/agent/templates';
import { getDb } from '@/db/postgres';
import { pipelineRepository } from '@/db/repositories/pipeline-repository';
import { withoutSpaceRows } from '@/core/spaces/service';
import { contentRepos } from '@/db/repositories/content';
import { type PipelineStepConfig, pipelineTemplates } from '@/db/schema/pipeline-templates';
import { isAuthenticated } from '@/security/principal';
import { coreLogger } from '@/utils/logger';
import { recordRunEvent } from '@/core/run-log';
import { proposedPipelinePermissionProfileSchema } from '@/shared/pipeline-permissions';
import { WorkspaceFS } from '@/security/workspace-fs';
import { sessionRepository } from '@/db/repositories/session-repository';
import { getConfig } from '@/config';

/** Shared Elysia body schema for a recipe stage. */
const recipeStepBodySchema = t.Object({
  name: t.String(),
  description: t.Optional(t.String()),
  // Optional at the transport level because a `human_input` step binds no
  // worker and therefore no topic. `validatePipelineStages` is what decides
  // whether THIS step needed one — one place, one answer.
  topic: t.Optional(t.String()),
  toolIds: t.Optional(t.Array(t.String())),
  requiresApproval: t.Optional(t.Boolean()),
  promptTemplate: t.Optional(t.String()),
  stageType: t.Optional(
    t.Union([t.Literal('standard'), t.Literal('qa_validation'), t.Literal('human_input')]),
  ),
  maxRetries: t.Optional(t.Number()),
  retryTargetStage: t.Optional(t.Number()),
  loopOverPlan: t.Optional(t.Boolean()),
  producesPlan: t.Optional(t.Boolean()),
  maxPlanItems: t.Optional(t.Number()),
  skillIds: t.Optional(t.Array(t.String())),
  autoSkills: t.Optional(t.Boolean()),
  autoApproveUnattended: t.Optional(t.Boolean()),
  humanFields: t.Optional(
    t.Array(
      t.Object({
        key: t.String(),
        label: t.String(),
        options: t.Optional(t.Array(t.String())),
      }),
    ),
  ),
});

/**
 * A recipe stage body as it is stored. Every declaration the body schema
 * accepts must be carried here: this mapper enumerates fields, so a flag
 * missing from it is accepted by the API, dropped on the way to the row, and
 * then never seen by the gate that reads it — the same way
 * `loopOverPlan`/`producesPlan` were silently discarded from every
 * user-authored recipe until they were listed. One mapper for create and
 * update, so the two cannot drift apart.
 */
function toStepConfig(s: Static<typeof recipeStepBodySchema>): PipelineStepConfig {
  return {
    name: s.name,
    description: s.description,
    topic: s.topic ?? '',
    toolIds: s.toolIds || [],
    requiresApproval: s.requiresApproval ?? false,
    promptTemplate: s.promptTemplate,
    stageType: s.stageType,
    maxRetries: s.maxRetries,
    retryTargetStage: s.retryTargetStage,
    loopOverPlan: s.loopOverPlan,
    producesPlan: s.producesPlan,
    maxPlanItems: s.maxPlanItems,
    skillIds: s.skillIds?.length ? s.skillIds : undefined,
    autoSkills: s.autoSkills,
    autoApproveUnattended: s.autoApproveUnattended,
    humanFields: s.humanFields,
  };
}

/** Shared Elysia body schema for a recipe parameter (deep-validated by Zod). */
const recipeParamBodySchema = t.Object({
  key: t.String(),
  description: t.Optional(t.String()),
  inputType: t.String(),
  requirement: t.String(),
  default: t.Optional(t.String()),
  options: t.Optional(t.Array(t.String())),
});

/**
 * Pipelines — Phase 1a multi-user conversion.
 *
 * Pipeline rows are user-owned: scoped findById guards GET, /stop, and
 * /approve. Templates are dual-mode: presets are visible to everyone but
 * read-only; private templates belong to one user. The previous
 * PUT/DELETE on templates had NO auth check at all — any authenticated
 * caller could mutate any template. Phase 1a routes the writes through
 * `contentRepos(principal).pipelines.findOwnedTemplateById` first; presets
 * (read-only) and other users' templates are rejected as "not found".
 */
/**
 * How long an API-started pipeline waits on a stage approval before giving up.
 *
 * The interactive default is an hour, which assumes somebody is looking at a
 * chat window. A REST caller is not, so a run whose QA stage escalates would sit
 * idle for an hour and then record itself aborted. Fifteen minutes is long
 * enough for an operator who got the notification to answer via
 * `POST /pipelines/:id/approve/:stageId`, and short enough that an unattended
 * run fails while the context is still fresh. Override per request.
 */
const API_APPROVAL_TIMEOUT_MS = 15 * 60_000;

export const pipelineRoutes = new Elysia({ prefix: '/pipelines' })
  .use(apiContext)

  // List user's pipelines
  .get(
    '/',
    async ({ user, principal }) => {
      if (!user || !isAuthenticated(principal)) {
        return { error: 'Not authenticated' };
      }

      const pipelineManager = getPipelineManager();

      // Admins see everything (operational triage); regular users see
      // only their own. The 'system' pseudo-id is used by in-process
      // system jobs.
      // A personal route: never a space's pipelines, for their owner or an
      // admin (I2).
      if (user.isAdmin || user.id === 'system') {
        return { pipelines: await withoutSpaceRows(await pipelineManager.listAll()) };
      }

      const list = await withoutSpaceRows(await pipelineManager.listByUser(user.id));
      return { pipelines: list };
    },
    { detail: { tags: ['pipelines'] } },
  )

  // Create and start a pipeline
  //
  // The MCP tool `octipus_create_pipeline` has POSTed here since it was written;
  // the route did not exist, so every call 404'd. Pipelines were creatable only
  // through the root agent's `create_pipeline` meta-tool, mid-chat.
  //
  // Returns as soon as the run has an id. A pipeline takes minutes — a POST that
  // waited for the result would time out long before it finished — so the run
  // continues in the background and `GET /pipelines/:id` follows it.
  .post(
    '/',
    idempotent('pipelines.create', async ({ user, principal, body, set }) => {
      if (!user || !isAuthenticated(principal)) {
        set.status = 401;
        return { error: 'Not authenticated' };
      }

      const { templateName, description } = body;

      // Fail loud on an unknown template, with the real list — the alternative
      // is a run that dies three layers down with a template lookup error.
      const templates = await listAvailableTemplates(user.id);
      const match = templates.find(
        (t) => t.name.toLowerCase() === templateName.toLowerCase() || t.id === templateName,
      );
      if (!match) {
        set.status = 400;
        return {
          error: `Unknown pipeline template "${templateName}"`,
          available: templates.map((t) => t.name),
        };
      }

      const repos = contentRepos(principal);
      let sessionId = body.sessionId;
      let pipelineSession: { userId: string; workspaceId: string | null };
      if (sessionId) {
        const existing = await repos.sessions.findById(sessionId);
        if (!existing) {
          set.status = 404;
          return { error: 'Session not found' };
        }
        pipelineSession = existing;
      } else {
        const session = await repos.sessions.create({
          channelType: 'api',
          channelId: `pipeline-${generateId().slice(0, 8)}`,
          title: (body.title || description).slice(0, 100),
        });
        sessionId = session.id;
        pipelineSession = session;
      }
      // The session decides the scope (§5.6): in a space the member's role
      // must run the agent with writes (a pipeline's stages write), and the
      // stages inherit the space, the trigger and the funding. A viewer or
      // commenter is 403, a removed member 404, an archived space 409.
      let scope: AgentScope;
      try {
        scope = await resolveAgentScope({ session: pipelineSession, userId: user.id, trigger: 'user' });
        if (scope.space && !can(scope.space.role, 'run_agent_write')) {
          throw new SpaceError('forbidden_role', `Your role (${scope.space.role}) cannot start a pipeline in this space`);
        }
      } catch (err) {
        if (err instanceof SpaceError) {
          set.status = spaceErrorStatus(err);
          return { error: err.message, code: err.code };
        }
        throw err;
      }

      const registry = getModelRegistry();
      const defaultModel = await registry.getDefaultModel();
      if (!defaultModel) {
        set.status = 503;
        return { error: 'No default model configured — bind one on the Models page first' };
      }

      const context = buildAgentContext({
        id: `pipeline-api-${generateId().slice(0, 12)}`,
        sessionId,
        userId: user.id,
        scope,
        topic: 'general',
        model: defaultModel.modelId,
        role: ROOT_ROLE,
        root: true,
        // No push channel, so a TOOL-level ASK inside a stage auto-resolves
        // rather than waiting for a prompt nobody receives (`channelCanPrompt`).
        attended: channelCanPrompt('api'),
        status: 'running',
        // A STAGE-level approval is different: it is answerable out of band via
        // `POST /pipelines/:id/approve/:stageId`, and it raises a notification.
        // So it still blocks — but not for the interactive default of an hour,
        // which for an unattended REST run just means a stage sitting idle and
        // then aborting. Callers who are watching can pass their own value.
        metadata: { approvalTimeoutMs: body.approvalTimeoutMs ?? API_APPROVAL_TIMEOUT_MS },
      });

      const rootAgent = getAgentService();

      // Resolve on the id, not the result: the caller gets an answer in
      // milliseconds and the run keeps going.
      const started = new Promise<string>((resolve, reject) => {
        withAgentUsage(user.id, scope, () => rootAgent
          // `match.name` is safe now that `getPipelineTemplate` resolves a name
          // within the caller's own visible set — the same set this route
          // authorized against. Keeping the name (not the id) is what leaves a
          // readable `pipelines.type` for the UI.
          .createAndRunPipeline(body.title || description.slice(0, 100), match.name, description, context, {
            permissionProfile: body.permissionProfile,
            maxRetries: body.maxRetries,
            params: body.params,
            onCreated: resolve,
          }))
          .then((result) => {
            coreLogger.info({ sessionId, template: match.name }, 'API-started pipeline finished');
            return result;
          })
          .catch((err: unknown) => {
            coreLogger.error({ err, sessionId, template: match.name }, 'API-started pipeline failed');
            // Only meaningful if it died BEFORE the row existed; otherwise the
            // promise is already settled and this is a no-op.
            reject(err);
          })
          // Settle of last resort. `onCreated` fires before any stage runs, so
          // this is unreachable today — but a future early return ahead of it
          // would otherwise leave the HTTP request hanging forever with no error.
          .finally(() => reject(new Error('pipeline finished without ever reporting an id')));
      });

      try {
        const pipelineId = await started;
        set.status = 202;
        return { pipelineId, sessionId, template: match.name, status: 'running' };
      } catch (err) {
        set.status = 400;
        return { error: (err as Error).message };
      }
    }),
    {
      body: t.Object({
        templateName: t.String({ minLength: 1 }),
        description: t.String({ minLength: 1 }),
        title: t.Optional(t.String()),
        sessionId: t.Optional(t.String()),
        maxRetries: t.Optional(t.Number()),
        permissionProfile: t.Optional(t.Unknown()),
        approvalTimeoutMs: t.Optional(t.Number({ minimum: 0 })),
        params: t.Optional(t.Record(t.String(), t.Unknown())),
      }),
      detail: { tags: ['pipelines'] },
    },
  )

  // Get pipeline detail with stages
  .get(
    '/:id',
    async ({ user, principal, params }) => {
      if (!user || !isAuthenticated(principal)) {
        return { error: 'Not authenticated' };
      }

      const pipeline = await contentRepos(principal).pipelines.findById(params.id);
      if (!pipeline) {
        return { error: 'Pipeline not found' };
      }

      const pipelineManager = getPipelineManager();
      const { nodes, edges, plan } = await pipelineManager.getGraph(params.id);
      // Spend, pool and per-item tokens for the cost line in the view (§3.4).
      const budget = pipelineBudget(pipeline, nodes, plan, getConfig().agent.pipelineTokenBudget);
      const hours = Math.max(((pipeline.completedAt ?? new Date()).getTime() - pipeline.createdAt.getTime()) / 3_600_000, 1 / 60);
      return { pipeline, nodes, edges, plan, budget: { ...budget, spendPerHour: Math.round(budget.spent / hours) } };
    },
    {
      params: t.Object({ id: t.String() }),
      detail: { tags: ['pipelines'] },
    },
  )

  // Approve a pipeline stage
  .post(
    '/:id/approve/:stageId',
    async ({ user, principal, params }) => {
      if (!user || !isAuthenticated(principal)) {
        return { error: 'Not authenticated' };
      }

      const pipeline = await contentRepos(principal).pipelines.findById(params.id);
      if (!pipeline) {
        return { error: 'Pipeline not found' };
      }

      // Approval is handled via the root agent's approval system;
      // this endpoint exists as a REST fallback. Filter pending
      // approvals to the principal so we can't peek at someone else's.
      const { getAgentService } = await import('@/core/agent');
      const rootAgent = getAgentService();
      const approvals = user.isAdmin
        ? rootAgent.getPendingApprovals()
        : rootAgent.getPendingApprovals(user.id);
      const found = approvals.length > 0;

      if (!found) {
        return { error: 'No pending approval found for this stage' };
      }

      return { message: 'Use POST /api/chat/approve with the requestId instead' };
    },
    {
      params: t.Object({ id: t.String(), stageId: t.String() }),
      detail: { tags: ['pipelines'] },
    },
  )

  // ── Plan items ──────────────────────────────────────────────────
  // The plan a `foreach` node iterates. Editable WHILE the pipeline runs: the
  // loop re-reads the list every pass, so an edit here lands on the next item
  // rather than requiring a restart. Items already `running` or `done` are not
  // retroactively changed — the run that happened is what happened.

  .get(
    '/:id/plan',
    async ({ user, principal, params }) => {
      if (!user || !isAuthenticated(principal)) return { error: 'Not authenticated' };
      const pipeline = await contentRepos(principal).pipelines.findById(params.id);
      if (!pipeline) return { error: 'Pipeline not found' };
      return { plan: await pipelineRepository.getPlanItems(params.id) };
    },
    { params: t.Object({ id: t.String() }), detail: { tags: ['pipelines'] } },
  )

  .post(
    '/:id/plan',
    async ({ user, principal, params, body }) => {
      if (!user || !isAuthenticated(principal)) return { error: 'Not authenticated' };
      const pipeline = await contentRepos(principal).pipelines.findById(params.id);
      if (!pipeline) return { error: 'Pipeline not found' };

      const start = await pipelineRepository.nextPlanOrdinal(params.id);
      const added = await pipelineRepository.addPlanItems(
        body.items.map((item: Record<string, unknown>, i: number) => ({
          pipelineId: params.id,
          ordinal: start + i,
          title: item.title,
          detail: item.detail,
          acceptance: normalizeAcceptance(item.acceptance),
          createdByUserId: user.id === 'system' ? null : user.id,
        })),
      );
      return { added };
    },
    {
      params: t.Object({ id: t.String() }),
      body: t.Object({
        items: t.Array(t.Object({
          title: t.String(),
          detail: t.Optional(t.String()),
          acceptance: t.Optional(t.Array(t.String())),
        })),
      }),
      detail: { tags: ['pipelines'] },
    },
  )

  .patch(
    '/:id/plan/:itemId',
    async ({ user, principal, params, body }) => {
      if (!user || !isAuthenticated(principal)) return { error: 'Not authenticated' };
      const pipeline = await contentRepos(principal).pipelines.findById(params.id);
      if (!pipeline) return { error: 'Pipeline not found' };

      // Scope the item to the pipeline the caller was authorized for — an id
      // from another pipeline must not resolve through this route.
      const items = await pipelineRepository.getPlanItems(params.id);
      if (!items.some((i) => i.id === params.itemId)) return { error: 'Plan item not found' };

      const { acceptance, touches, dependsOn, ...rest } = body;
      // User overrides for parallel lanes (R1, §3.2): pin serial, force apart
      // with a dependency, or narrow the footprint. Checked like the plan tools.
      const lane: { touches?: string[] | null; dependsOn?: string[] } = {};
      try {
        if (touches !== undefined) lane.touches = normalizeTouches(touches);
        if (dependsOn !== undefined) {
          checkDependencies(items.map(item => item.id === params.itemId ? { ...item, dependsOn } : item));
          lane.dependsOn = dependsOn;
        }
      } catch (err) {
        return { error: (err as Error).message };
      }
      const updated = await pipelineRepository.updatePlanItem(params.itemId, {
        ...rest,
        ...lane,
        ...(acceptance !== undefined ? { acceptance: normalizeAcceptance(acceptance) ?? null } : {}),
      });
      if (lane.touches !== undefined || lane.dependsOn !== undefined || rest.parallel !== undefined) {
        // Recorded in the run history (R7), like every scheduling decision.
        recordRunEvent({ runId: pipeline.sessionId, subject: 'plan_item', subjectId: params.itemId, event: 'lane',
          payload: { pipelineId: params.id, itemId: params.itemId, decision: 'user_override', by: user.id, ...lane, parallel: rest.parallel ?? null } });
      }
      return { item: updated };
    },
    {
      params: t.Object({ id: t.String(), itemId: t.String() }),
      body: t.Object({
        title: t.Optional(t.String()),
        detail: t.Optional(t.String()),
        acceptance: t.Optional(t.Array(t.String())),
        ordinal: t.Optional(t.Number()),
        status: t.Optional(
          t.Union([t.Literal('pending'), t.Literal('skipped')]),
        ),
        parallel: t.Optional(t.Union([t.Literal('auto'), t.Literal('serial')])),
        dependsOn: t.Optional(t.Array(t.String())),
        touches: t.Optional(t.Union([t.Array(t.String()), t.Null()])),
      }),
      detail: { tags: ['pipelines'] },
    },
  )

  // Lane count while the run goes (R6): the walker re-reads it every round.
  .patch(
    '/:id/settings',
    async ({ user, principal, params, body }) => {
      if (!user || !isAuthenticated(principal)) return { error: 'Not authenticated' };
      const pipeline = await contentRepos(principal).pipelines.findById(params.id);
      if (!pipeline) return { error: 'Pipeline not found' };
      await pipelineRepository.setRunSettings(params.id, { maxParallelItems: body.maxParallelItems });
      recordRunEvent({ runId: pipeline.sessionId, subject: 'pipeline', subjectId: params.id, event: 'lane',
        payload: { pipelineId: params.id, decision: 'user_override', by: user.id, maxParallelItems: body.maxParallelItems, previous: pipeline.maxParallelItems } });
      return { maxParallelItems: body.maxParallelItems };
    },
    {
      params: t.Object({ id: t.String() }),
      body: t.Object({ maxParallelItems: t.Integer({ minimum: 1, maximum: 32 }) }),
      detail: { tags: ['pipelines'] },
    },
  )

  .delete(
    '/:id/plan/:itemId',
    async ({ user, principal, params }) => {
      if (!user || !isAuthenticated(principal)) return { error: 'Not authenticated' };
      const pipeline = await contentRepos(principal).pipelines.findById(params.id);
      if (!pipeline) return { error: 'Pipeline not found' };

      const items = await pipelineRepository.getPlanItems(params.id);
      const item = items.find((i) => i.id === params.itemId);
      if (!item) return { error: 'Plan item not found' };
      // A pending item can be dropped; one that already ran is history.
      if (item.status !== 'pending') {
        return { error: `Cannot delete a '${item.status}' item — mark it skipped instead.` };
      }
      await pipelineRepository.deletePlanItem(params.itemId);
      return { deleted: true };
    },
    { params: t.Object({ id: t.String(), itemId: t.String() }), detail: { tags: ['pipelines'] } },
  )

  // ── Checkpoints: pause, inspect, edit, resume, rewind ───────────
  // A checkpoint is written at every node boundary, so these four routes are
  // the same mechanism seen from four angles: pause asks the walker to stop at
  // the next one, resume walks on from one, PATCH edits what the next node
  // will read, and resume with an older `fromSeq` is a rewind.

  .get(
    '/:id/checkpoints',
    async ({ user, principal, params, set }) => {
      if (!user || !isAuthenticated(principal)) {
        set.status = 401;
        return { error: 'Not authenticated' };
      }
      const pipeline = await contentRepos(principal).pipelines.findById(params.id);
      if (!pipeline) {
        set.status = 404;
        return { error: 'Pipeline not found' };
      }
      const rows = await pipelineRepository.getCheckpoints(params.id);
      // The state blob is returned whole: inspecting it is the point, and it is
      // the same prose the user already sees on the node rows.
      return { checkpoints: rows };
    },
    { params: t.Object({ id: t.String() }), detail: { tags: ['pipelines'] } },
  )

  .patch(
    '/:id/checkpoints/:seq',
    async ({ user, principal, params, body, set }) => {
      if (!user || !isAuthenticated(principal)) {
        set.status = 401;
        return { error: 'Not authenticated' };
      }
      const pipeline = await contentRepos(principal).pipelines.findById(params.id);
      if (!pipeline) {
        set.status = 404;
        return { error: 'Pipeline not found' };
      }
      if (pipeline.status === 'running') {
        set.status = 409;
        return { error: 'Pause the pipeline before editing its state.' };
      }

      // A non-numeric segment would reach Postgres as NaN and 500 there.
      const seq = Number(params.seq);
      if (!Number.isInteger(seq)) {
        set.status = 400;
        return { error: 'Checkpoint seq must be an integer.' };
      }
      const existing = await pipelineRepository.getCheckpoint(params.id, seq);
      if (!existing) {
        set.status = 404;
        return { error: 'Checkpoint not found' };
      }

      // Only the field a human can meaningfully rewrite: what the next node
      // reads. The counters and the cursor are the walker's bookkeeping, and
      // hand-editing them turns a resume into an unexplainable run.
      const updated = await pipelineRepository.updateCheckpointState(params.id, seq, {
        ...existing.state,
        previousOutput: body.previousOutput,
      });
      return { checkpoint: updated };
    },
    {
      params: t.Object({ id: t.String(), seq: t.String() }),
      body: t.Object({ previousOutput: t.String() }),
      detail: { tags: ['pipelines'] },
    },
  )

  .post(
    '/:id/pause',
    async ({ user, principal, params, set }) => {
      if (!user || !isAuthenticated(principal)) {
        set.status = 401;
        return { error: 'Not authenticated' };
      }
      const pipeline = await contentRepos(principal).pipelines.findById(params.id);
      if (!pipeline) {
        set.status = 404;
        return { error: 'Pipeline not found' };
      }
      const paused = await getPipelineManager().pause(params.id);
      return paused
        ? { pausing: true, message: 'The pipeline will pause at the next node boundary.' }
        : { pausing: false, message: `Pipeline is ${pipeline.status}, not running.` };
    },
    { params: t.Object({ id: t.String() }), detail: { tags: ['pipelines'] } },
  )

  .post(
    '/:id/resume',
    async ({ user, principal, params, body, set }) => {
      if (!user || !isAuthenticated(principal)) {
        set.status = 401;
        return { error: 'Not authenticated' };
      }
      const pipeline = await contentRepos(principal).pipelines.findById(params.id);
      if (!pipeline) {
        set.status = 404;
        return { error: 'Pipeline not found' };
      }

      const manager = getPipelineManager();
      // Validate before answering — a bad seq or a live walker must be an error
      // the caller sees, not a background failure nobody reads.
      if (body?.fromSeq != null) {
        const target = await pipelineRepository.getCheckpoint(params.id, body.fromSeq);
        if (!target) {
          set.status = 404;
          return { error: 'Checkpoint not found' };
        }
      }
      // `awaiting_approval` still has a walker holding the run — see
      // PipelineManager.resume.
      if (pipeline.status === 'running' || pipeline.status === 'awaiting_approval') {
        set.status = 409;
        return { error: `Pipeline is ${pipeline.status}` };
      }

      // Fire-and-forget: a walk is minutes to hours of worker turns, so the
      // request returns as soon as the run is under way. Progress arrives on
      // the pipeline event stream, exactly as it does for a fresh run.
      void manager.resume(params.id, { fromSeq: body?.fromSeq }).catch((err: unknown) => {
        coreLogger.error({ err, pipelineId: params.id }, 'Resume failed');
      });
      return { resuming: true, fromSeq: body?.fromSeq ?? null };
    },
    {
      params: t.Object({ id: t.String() }),
      body: t.Optional(t.Object({ fromSeq: t.Optional(t.Number()) })),
      detail: { tags: ['pipelines'] },
    },
  )

  // The owner changes a paused run's scope directly, without an agent or a
  // second approval prompt. This saves authority; it does not resume work.
  .put(
    '/:id/permission-profile',
    async ({ user, principal, params, body, set }) => {
      if (!user || !isAuthenticated(principal)) { set.status = 401; return { error: 'Not authenticated' }; }
      const pipeline = await contentRepos(principal).pipelines.findById(params.id);
      if (!pipeline || pipeline.userId !== user.id) { set.status = 404; return { error: 'Pipeline not found' }; }
      const parsed = proposedPipelinePermissionProfileSchema.safeParse(body.profile);
      if (!parsed.success) { set.status = 400; return { error: 'Invalid run permission profile' }; }
      const session = await sessionRepository.findById(pipeline.sessionId);
      if (!session || !await canActInSession(session, user.id, 'personal_tool') || (session.workspaceId ?? null) !== (pipeline.workspaceId ?? null)) { set.status = 404; return { error: 'Pipeline session not found' }; }
      if (await (await import('@/security/workspace-fs')).isSharedWorkspaceId(pipeline.workspaceId)) { set.status = 403; return { error: 'Run-wide personal shell approval is unavailable in shared workspaces' }; }
      try {
        const fs = WorkspaceFS.forSession(session, { space: null }, { extraAllowedPrefixes: getConfig().workspace.additionalPaths });
        for (const repo of [parsed.data.repoPath, ...parsed.data.repoPaths]) fs.resolve(repo);
      } catch { set.status = 400; return { error: 'A repository is outside the accessible workspace directories' }; }
      if (!await pipelineRepository.approvePermissionProfile(pipeline.id, user.id, parsed.data)) {
        set.status = 409; return { error: 'Pause or stop the pipeline before changing its permissions' };
      }
      return { saved: true, profile: parsed.data };
    },
    { params: t.Object({ id: t.String() }), body: t.Object({ profile: t.Unknown(), confirmed: t.Literal(true) }), detail: { tags: ['pipelines'] } },
  )

  // Stop a pipeline
  .post(
    '/:id/stop',
    async ({ user, principal, params }) => {
      if (!user || !isAuthenticated(principal)) {
        return { error: 'Not authenticated' };
      }

      const pipeline = await contentRepos(principal).pipelines.findById(params.id);
      if (!pipeline) {
        return { error: 'Pipeline not found' };
      }

      const pipelineManager = getPipelineManager();
      const stopped = await pipelineManager.stop(params.id, { userId: user.id, event: 'http_pipeline_stop' });
      return { stopped };
    },
    {
      params: t.Object({ id: t.String() }),
      detail: { tags: ['pipelines'] },
    },
  )

  // List available pipeline templates (user's + presets) with stage info
  .get(
    '/types',
    async ({ user }) => {
      if (!user) return { error: 'Not authenticated' };
      const userId = user.id === 'system' ? undefined : user.id;
      const templates = await listAvailableTemplates(userId);
      return { types: templates };
    },
    { detail: { tags: ['pipelines'] } }
  )

  // List pipeline templates (user's own + presets)
  .get(
    '/templates',
    async ({ user }) => {
      if (!user) return { error: 'Not authenticated' };
      const db = getDb();

      // System user (MASTER_KEY) — show all templates
      const whereClause = user.id === 'system'
        ? undefined
        : or(
            eq(pipelineTemplates.userId, user.id),
            eq(pipelineTemplates.isPreset, true),
            isNull(pipelineTemplates.userId),
          );

      const query = db.select().from(pipelineTemplates);
      const templates = whereClause
        ? await query.where(whereClause).orderBy(desc(pipelineTemplates.isPreset), desc(pipelineTemplates.createdAt))
        : await query.orderBy(desc(pipelineTemplates.isPreset), desc(pipelineTemplates.createdAt));
      return { templates };
    },
    { detail: { tags: ['pipelines'] } }
  )

  // Create pipeline template
  .post(
    '/templates',
    async ({ user, body }) => {
      if (!user) return { error: 'Not authenticated' };
      const db = getDb();
      const steps = (body.steps || []).map(toStepConfig);
      const stepErrors = [...validatePipelineStages(steps), ...recipeStepRoleErrors(steps)];
      if (stepErrors.length > 0) return { error: stepErrors.join(' ') };

      let parameters;
      try {
        parameters = validateRecipeParameterDefs(body.parameters ?? []);
        validateRecipeParameterRefs(steps, parameters);
      } catch (err) {
        return { error: `Invalid recipe parameters: ${(err as Error).message}` };
      }
      const [template] = await db.insert(pipelineTemplates).values({
        userId: user.id,
        name: body.name,
        description: body.description,
        steps,
        parameters,
      }).returning();
      return template;
    },
    {
      body: t.Object({
        name: t.String(),
        description: t.Optional(t.String()),
        steps: t.Optional(t.Array(recipeStepBodySchema)),
        parameters: t.Optional(t.Array(recipeParamBodySchema)),
      }),
      detail: { tags: ['pipelines'] },
    }
  )

  // Update pipeline template
  .put(
    '/templates/:id',
    async ({ user, principal, params, body }) => {
      if (!user || !isAuthenticated(principal)) return { error: 'Not authenticated' };

      // Pre-Phase-1a this endpoint had NO auth check — any authenticated
      // user could mutate any template, including system presets. Now the
      // scoped lookup rejects presets (they don't carry a userId match)
      // and other users' templates as "not found".
      const owned = await contentRepos(principal).pipelines.findOwnedTemplateById(params.id);
      if (!owned) return { error: 'Template not found' };

      const db = getDb();
      const steps = (body.steps || []).map(toStepConfig);
      const stepErrors = [...validatePipelineStages(steps), ...recipeStepRoleErrors(steps)];
      if (stepErrors.length > 0) return { error: stepErrors.join(' ') };

      let parameters;
      try {
        parameters = validateRecipeParameterDefs(body.parameters ?? []);
        validateRecipeParameterRefs(steps, parameters);
      } catch (err) {
        return { error: `Invalid recipe parameters: ${(err as Error).message}` };
      }
      const [updated] = await db
        .update(pipelineTemplates)
        .set({ name: body.name, description: body.description, steps, parameters, updatedAt: new Date() })
        .where(eq(pipelineTemplates.id, params.id))
        .returning();
      if (!updated) return { error: 'Template not found' };
      return updated;
    },
    {
      params: t.Object({ id: t.String() }),
      body: t.Object({
        name: t.String(),
        description: t.Optional(t.String()),
        steps: t.Optional(t.Array(recipeStepBodySchema)),
        parameters: t.Optional(t.Array(recipeParamBodySchema)),
      }),
      detail: { tags: ['pipelines'] },
    }
  )

  // Delete pipeline template
  .delete(
    '/templates/:id',
    async ({ user, principal, params }) => {
      if (!user || !isAuthenticated(principal)) return { error: 'Not authenticated' };

      // Same gap as PUT — pre-Phase-1a had no auth check.
      const owned = await contentRepos(principal).pipelines.findOwnedTemplateById(params.id);
      if (!owned) return { error: 'Template not found' };

      const db = getDb();
      const result = await db.delete(pipelineTemplates).where(eq(pipelineTemplates.id, params.id)).returning();
      return { deleted: result.length > 0 };
    },
    {
      params: t.Object({ id: t.String() }),
      detail: { tags: ['pipelines'] },
    }
  )

  // Export a recipe (template) to a portable JSON string for sharing.
  .get(
    '/templates/:id/export',
    async ({ user, params, set }) => {
      if (!user) {
        set.status = 401;
        return { error: 'Not authenticated' };
      }
      try {
        const json = await exportRecipe(params.id, user.id === 'system' ? undefined : user.id);
        return { recipe: json };
      } catch (err) {
        set.status = 404;
        return { error: (err as Error).message };
      }
    },
    { params: t.Object({ id: t.String() }), detail: { tags: ['pipelines'] } },
  )

  // Import a shared recipe JSON as a new template owned by the caller.
  .post(
    '/templates/import',
    async ({ user, body, set }) => {
      if (!user || user.id === 'system') {
        set.status = 401;
        return { error: 'Not authenticated' };
      }
      try {
        const recipe = parseRecipeExport(body.recipe);
        const created = await importRecipe(user.id, recipe);
        return created;
      } catch (err) {
        set.status = 400;
        return { error: (err as Error).message };
      }
    },
    { body: t.Object({ recipe: t.String() }), detail: { tags: ['pipelines'] } },
  );
