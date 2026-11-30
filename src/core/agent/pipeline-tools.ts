import { toolActionRepository } from '@/db/repositories/tool-action-repository';
import { activeEnvironmentBlock } from './pipeline-environment';
import { proposedPipelinePermissionProfileSchema, permissionProfileDisclosure } from '@/shared/pipeline-permissions';
import { sessionRepository } from '@/db/repositories/session-repository';
import { WorkspaceFS } from '@/security/workspace-fs';
import { z } from 'zod';
import { getConfig } from '@/config';
import { pipelineBudget } from './pipeline-budget';
import { pipelineItemEditSchema } from '@/shared/pipeline-items';
import type { ToolHandler } from '@/core/agent-worker';
import type { AgentContext } from '@/core/types';
import { pipelineRepository } from '@/db/repositories/pipeline-repository';
import type { Pipeline } from '@/db/schema/pipelines';
import { withApprovedCalls } from '@/security/approved-calls';
import { getPermissionManager } from '@/security/permissions';
import { coreLogger } from '@/utils/logger';
import { stripPipelineControlBlocks } from './handoff';
import type { PendingStageApproval, WalkState } from './pipeline-manager';
import { compactPipelineStatus, pipelineSummary, pipelineStageHistory, pipelineStageRuns, pipelineDenialHistory } from './pipeline-status';
import { replyAnswer } from './approval-manager';
import { runRepoPath } from './pipeline-lanes';

const pendingOf = (pipeline: Pipeline) =>
  (pipeline.metadata as { pendingApproval?: PendingStageApproval } | null)?.pendingApproval;
const forwardedApprovals = new Set<string>();
const attemptOf = (state: unknown) => (state as WalkState | null)?.attemptId;

/** Recovery handles are scoped to the same owner, session and workspace as creation. */
export function createPipelineRecoveryTools(trackPipeline?: (id: string, completion: Promise<unknown>) => void): ToolHandler[] {
  /** `attemptId`: resume exactly that stage attempt. `freshAttempt`: a deliberate rewind, run afresh. */
  const resumeFrom = async (pipeline: Pipeline, nodeKey: string | undefined, opts: { attemptId?: string; freshAttempt?: boolean } = {}) => {
    const checkpoints = await pipelineRepository.getCheckpoints(pipeline.id, 1000);
    const checkpoint = checkpoints.find(checkpoint => (!nodeKey || checkpoint.nodeKey === nodeKey)
      && (!opts.attemptId || attemptOf(checkpoint.state) === opts.attemptId));
    if (!checkpoint) throw new Error(opts.attemptId ? 'No saved checkpoint for the blocked stage attempt' : 'No saved checkpoint for this stage');
    const recoveryRecords = (await toolActionRepository.pipeline(pipeline.userId!, pipeline.sessionId, pipeline.id)).filter(row => ['started', 'uncertain'].includes(row.status)).map(row => ({ id: row.id, toolName: row.toolName, status: row.status }));
    const { getPipelineManager } = await import('./pipeline-manager');
    return new Promise((resolve, reject) => {
      const completion = getPipelineManager().resume(pipeline.id, { fromSeq: checkpoint.seq, freshAttempt: opts.freshAttempt,
        onAccepted: () => {
          trackPipeline?.(pipeline.id, completion);
          resolve({ id: pipeline.id, status: 'resuming', fromStage: checkpoint.nodeKey, recoveryRequired: recoveryRecords,
            message: 'Resume scheduled. Check get_pipeline_status for replay approval or stage progress.' });
        },
        onResumed: () => {
          resolve({ id: pipeline.id, status: 'running', fromStage: checkpoint.nodeKey });
        },
      });
      void completion.catch(error => {
        coreLogger.error({ error, pipelineId: pipeline.id }, 'Pipeline resume failed');
        reject(error);
      });
    });
  };

  return ['get_pipeline_status', 'resume_pipeline', 'answer_pipeline_approval', 'update_pipeline_items', 'stop_pipeline'].map(name => ({
    name,
    discoverOnly: true,
    ...(name === 'get_pipeline_status' ? { permissionAction: 'read', replaySafety: 'read_only' as const } : {}),
    description: name === 'stop_pipeline' ? 'Stop a pipeline in this session, preserving its checkpoint for resume. Returns the resumable stopped state, never a failure.'
      : name === 'update_pipeline_items' ? 'Edit a running, paused, stopped or failed pipeline plan in this session. Reopen settled items or update scope in place with evidence. Queue skips, additions and ordering at its next stage boundary. Prerequisites can be inserted with beforeItemId. Requires evidence or the user decision explaining the change. Active items must be stopped before skipping. Parallel lanes: set dependsOn/touches/parallel per item, change maxParallelItems or raise tokenBudget while the run goes (no pause; a budget raise asks the user), and resumeLanes continues blocked lanes after their decision is answered.'
      : name === 'get_pipeline_status'
      ? 'Read a pipeline handle: stage status, completed outputs, remaining items, failure reason, and the pending approval when awaiting_approval. Synthesize the result for the user.'
      : name === 'resume_pipeline'
        ? 'Resume a stopped or failed pipeline using its saved outputs. Optionally rewind to fromStage (node key or exact stage name), and mark plan items already delivered by earlier work as skipped with evidence. Returns immediately; use get_pipeline_status to monitor.'
        : 'Ask the user, in this conversation, to answer the approval a pipeline stage is waiting on (see pendingApproval in get_pipeline_status). The user decides; the stage then continues or the run pauses.',
    parameters: { type: 'object', properties: {
      id: { type: 'string', description: 'Pipeline handle returned by create_pipeline' },
      ...(name === 'get_pipeline_status' ? { includeHistory: { type: 'boolean', description: 'Include recent attempt history (default true). Use false for frequent polling.' }, historyLimit: { type: 'integer', minimum: 1, maximum: 50 }, historyBeforeSeq: { type: 'integer', description: 'Read older history before this sequence number.' }, itemOffset: { type: 'integer', minimum: 0 }, itemLimit: { type: 'integer', minimum: 1, maximum: 50 } } : {}),
      ...(name === 'update_pipeline_items' ? {
        skip: { type: 'array', items: { type: 'string' } },
        reopen: { type: 'array', items: { type: 'string' }, description: 'Return settled items to pending, preserving ids and evidence.' },
        update: { type: 'array', items: { type: 'object', properties: { id: { type: 'string' }, title: { type: 'string' }, detail: { type: 'string' }, acceptance: { type: 'array', items: { type: 'string' } }, dependsOn: { type: 'array', items: { type: 'string' }, description: 'Item ids that must be merged before this item starts.' }, touches: { type: ['array', 'null'], items: { type: 'string' }, description: 'Repository-relative paths/globs and named resources the item changes; null = everything.' }, parallel: { type: 'string', enum: ['auto', 'serial'], description: 'serial pins the item to run alone.' } }, required: ['id'] } },
        add: { type: 'array', items: { type: 'object', properties: { title: { type: 'string' }, beforeItemId: { type: 'string', description: 'Place prerequisite before this existing item.' }, detail: { type: 'string' }, acceptance: { type: 'array', items: { type: 'string' } }, dependsOn: { type: 'array', items: { type: 'string' }, description: 'Item ids that must be merged before this item starts.' }, touches: { type: ['array', 'null'], items: { type: 'string' }, description: 'Repository-relative paths/globs and named resources the item changes; null = everything.' }, parallel: { type: 'string', enum: ['auto', 'serial'], description: 'serial pins the item to run alone.' } }, required: ['title'] } },
        resumeLanes: { type: 'array', items: { type: 'string' }, description: 'Blocked lane item ids to continue from their saved stage (only those lanes; the run keeps going).' },
        maxParallelItems: { type: 'integer', minimum: 1, maximum: 32, description: 'How many plan items may run at once. Applies at the next scheduling round, no pause.' },
        repoPath: { type: 'string', description: 'Absolute path of the git repository root this run works in. Parallel lanes branch worktrees from it; defaults to the session project folder.' },
        tokenBudget: { type: 'integer', minimum: 1, description: 'Raise the run token pool while it runs (must exceed spend). Asks the user; no pause.' },
        order: { type: 'array', items: { type: 'string' } },
        evidence: { type: 'string', description: 'Why the plan is changing: user decision or verification evidence' },
      } : {}),
      ...(name === 'resume_pipeline' ? {
        permissionProfile: z.toJSONSchema(proposedPipelinePermissionProfileSchema),
        tokenBudget: { type: 'integer', minimum: 1, description: 'Raise the total token pool for this run (must exceed spend). Requires user approval before resuming.' },
        fromStage: { type: 'string', description: 'Optional stage name or node key; defaults to the last checkpoint' },
        skipItems: { type: 'array', items: { type: 'string' }, description: 'Plan item ids already delivered by earlier work; marked skipped so the loop does not redo them' },
        evidence: { type: 'string', description: 'Required with skipItems: the commit and check that show the items are done' },
      } : {}),
    }, required: ['id'] },
    execute: async (args: Record<string, unknown>, context: AgentContext) => {
      if (typeof args.id !== 'string') throw new Error('id must be a pipeline handle');
      const pipeline = await pipelineRepository.findById(args.id);
      if (!pipeline || pipeline.userId !== context.userId || pipeline.sessionId !== context.sessionId
        || (pipeline.workspaceId ?? null) !== (context.workspaceId ?? null)) throw new Error('Pipeline not found in this session');
      if (name === 'stop_pipeline') {
        const { getPipelineManager } = await import('./pipeline-manager');
        const stopped = await getPipelineManager().stop(pipeline.id, { userId: context.userId, event: 'stop_pipeline' });
        return { id: pipeline.id, stopped, status: stopped ? 'stopped' : pipeline.status, resumable: stopped };
      }
      if (name === 'update_pipeline_items') {
        const { resumeLanes, maxParallelItems, tokenBudget, repoPath, ...rest } = args;
        const edit = pipelineItemEditSchema.parse(rest);
        if (maxParallelItems !== undefined && (!Number.isSafeInteger(maxParallelItems) || (maxParallelItems as number) < 1 || (maxParallelItems as number) > 32)) {
          throw new Error('maxParallelItems must be an integer from 1 to 32');
        }
        if (resumeLanes !== undefined && (!Array.isArray(resumeLanes) || resumeLanes.some(id => typeof id !== 'string'))) throw new Error('resumeLanes must be plan item ids');
        const settings: Record<string, unknown> = {};
        if (repoPath !== undefined && typeof repoPath !== 'string') throw new Error('repoPath must be an absolute path');
        // Lanes need a git root; refuse the setting now instead of pausing the run later (#32).
        if (repoPath !== undefined || (typeof maxParallelItems === 'number' && maxParallelItems > 1)) {
          const session = await sessionRepository.findById(pipeline.sessionId);
          if (!session) throw new Error('Pipeline session not found');
          const fs = WorkspaceFS.forSession(session, { space: context.space ?? null }, { extraAllowedPrefixes: getConfig().workspace.additionalPaths });
          const { gitTopLevelOf } = await import('@/core/swarm/worktree');
          const root = fs.resolve((repoPath as string | undefined) ?? runRepoPath(pipeline.metadata) ?? fs.root);
          if (!(await gitTopLevelOf(root))) {
            throw new Error(`${root} is not a git repository root. ${repoPath === undefined ? 'Set repoPath to the repository this run works in, then raise maxParallelItems.' : 'Point repoPath at the repository root.'}`);
          }
          if (repoPath !== undefined) {
            await pipelineRepository.setRunSettings(pipeline.id, { repoPath: root });
            settings.repoPath = root;
          }
        }
        // Run settings and lane resumes apply now, also while the run goes (R6, R5).
        if (maxParallelItems !== undefined) {
          await pipelineRepository.setRunSettings(pipeline.id, { maxParallelItems: maxParallelItems as number });
          settings.maxParallelItems = maxParallelItems;
        }
        if (Array.isArray(resumeLanes) && resumeLanes.length) {
          const items = await pipelineRepository.getPlanItems(pipeline.id);
          const blocked = (resumeLanes as string[]).map(id => items.find(item => item.id === id));
          const bad = (resumeLanes as string[]).filter((_, index) => blocked[index]?.lane?.state !== 'blocked');
          if (bad.length) throw new Error(`Not a blocked lane on this pipeline: ${bad.join(', ')}`);
          for (const item of blocked) await pipelineRepository.updatePlanItem(item!.id, { lane: { ...item!.lane!, resumeRequested: true } });
          settings.resumedLanes = resumeLanes;
        }
        if (tokenBudget !== undefined) {
          const spent = (await pipelineRepository.getNodes(pipeline.id)).reduce((sum, node) => sum + (node.tokensUsed ?? 0), 0);
          if (typeof tokenBudget !== 'number' || !Number.isSafeInteger(tokenBudget) || tokenBudget <= spent) throw new Error('tokenBudget must be a positive integer greater than recorded spend');
          const { getAgentService } = await import('./service');
          void getAgentService().requestApproval(`Raise the token pool of pipeline "${pipeline.title}" to ${tokenBudget} (${spent} spent)? The run keeps going.`,
            'Approve the larger pool for this run?', context, ['Approve', 'Deny'])
            .then(async answer => {
              if (!(answer as { approved?: boolean }).approved || replyAnswer((answer as { response?: string }).response ?? '') !== 'approve') return;
              await pipelineRepository.setRunSettings(pipeline.id, { tokenBudget });
            }).catch(error => coreLogger.error({ error, pipelineId: pipeline.id }, 'Pipeline budget raise failed'));
          settings.tokenBudget = { requested: tokenBudget, decided: false };
        }
        if (!edit.skip.length && !edit.add.length && !edit.reopen?.length && !edit.update?.length && !edit.order?.length) {
          return { id: pipeline.id, applied: true, appliesAt: 'now', ...settings };
        }
        await pipelineRepository.queueItemEdit(pipeline.id, edit);
        if (['paused', 'stopped', 'failed'].includes(pipeline.status)) {
          await pipelineRepository.applyItemEdits(pipeline.id);
          return { id: pipeline.id, applied: true, appliesAt: 'before_resume', ...edit, ...settings };
        }
        return { id: pipeline.id, queued: true, appliesAt: 'next_stage_boundary', ...edit, ...settings };
      }
      const nodes = await pipelineRepository.getNodes(pipeline.id);
      if (name === 'get_pipeline_status') {
        const items = await pipelineRepository.getPlanItems(pipeline.id);
        const pending = ['awaiting_approval', 'paused', 'stopped'].includes(pipeline.status) ? pendingOf(pipeline) : undefined;
        // An interrupted attempt's progress, from the newest checkpoint: never a stage result.
        const [newest] = await pipelineRepository.getCheckpoints(pipeline.id, 1);
        const partial = (newest?.state as unknown as WalkState | undefined)?.partial;
        const allHistory = args.includeHistory === false ? [] : pipelineStageHistory(await pipelineRepository.getStageHistory(pipeline.id, pipeline.sessionId));
        const historyLimit = typeof args.historyLimit === 'number' ? Math.max(1, Math.min(50, Math.floor(args.historyLimit))) : 20;
        const eligibleHistory = allHistory.filter(event => typeof args.historyBeforeSeq !== 'number' || event.seq < args.historyBeforeSeq);
        const history = eligibleHistory.slice(-historyLimit);
        const itemOffset = typeof args.itemOffset === 'number' ? Math.max(0, Math.floor(args.itemOffset)) : 0;
        const itemLimit = typeof args.itemLimit === 'number' ? Math.max(1, Math.min(50, Math.floor(args.itemLimit))) : 30;
        return compactPipelineStatus({ id: pipeline.id, status: pipeline.status, summary: pipelineSummary(pipeline, nodes, items), history, historyIncluded: args.includeHistory !== false,
          historyTotal: allHistory.length, historyNextBeforeSeq: eligibleHistory.length > history.length ? history[0]?.seq ?? null : null,
          budget: pipelineBudget(pipeline, nodes, items, getConfig().agent.pipelineTokenBudget),
          environmentBlock: activeEnvironmentBlock(pipeline, items, newest),
          coordinatorRequest: pipeline.metadata?.coordinatorRequest ?? null,
          policyRepair: pipeline.metadata?.policyRepair ?? null,
          scopedApprovedCalls: Array.isArray(pipeline.metadata?.approvedCalls) ? pipeline.metadata.approvedCalls : [],
          denialHistory: pipelineDenialHistory(pipeline),
          resumeAfter: pipeline.metadata?.resumeAfter ?? null,
          deferredItemId: pipeline.metadata?.deferredItemId ?? null,
          deferredReason: pipeline.metadata?.deferredReason ?? null,
          deferredWakeError: pipeline.metadata?.deferredWakeError ?? null,
          pendingDecision: pipeline.metadata?.pendingDecision ?? null,
          readOnlyViolation: pipeline.metadata?.readOnlyViolation ?? null,
          deniedRequests: Array.isArray(pipeline.metadata?.deniedRequests) ? pipeline.metadata.deniedRequests.slice(-20) : [],
          deniedRequestCount: Array.isArray(pipeline.metadata?.deniedRequests) ? pipeline.metadata.deniedRequests.length : 0,
          permissionProfile: pipeline.metadata?.permissionProfile ?? null,
          interruption: pipeline.metadata?.interruption ?? null,
          recoveryRequired: (await toolActionRepository.pipeline(context.userId, context.sessionId, pipeline.id)).filter(row => ['started', 'uncertain'].includes(row.status)).map(row => ({ id: row.id, toolName: row.toolName, status: row.status, createdAt: row.createdAt })),
          ...(pipeline.status === 'awaiting_approval' && !pending ? { recovery: {
            reason: 'Orphaned waiting state: no actionable approval is attached.',
            action: 'stop_pipeline, then resume_pipeline from the saved checkpoint to reissue the question',
          } } : {}),
          pendingItemEdits: pipeline.metadata?.pendingItemEdits ?? [],
          ...(pending ? { pendingApproval: { ...pending, answer: 'The user answers it in the approval prompt, or call answer_pipeline_approval to ask them here.' } } : {}),
          ...(partial ? { incompleteAttempt: { incomplete: true, stage: newest.nodeKey,
            attemptId: partial.attemptId, itemId: partial.itemId, savedAt: partial.at,
            output: stripPipelineControlBlocks(partial.text).slice(-2000),
            note: 'Progress of an interrupted stage attempt, not a finished result. Resuming continues this attempt.' } } : {}),
          // `attempt` is the stage's visit count; output and error are that attempt's only.
          stages: nodes.map(node => ({ key: node.nodeKey, name: node.name, status: node.status, attempt: node.visits, provider: (pipeline.metadata?.stageProviders as Record<string, unknown> | undefined)?.[node.nodeKey] ?? null,
            output: stripPipelineControlBlocks(node.output ?? ''), error: node.error })),
          currentItemId: items.find(item => item.status === 'running')?.id ?? null,
          maxParallelItems: pipeline.maxParallelItems,
          // R7: one lane per scheduled item — stage, worktree, queue reason, merge state.
          lanes: items.filter(item => item.lane && item.lane.state !== 'done').map(item => ({ itemId: item.id, title: item.title, state: item.lane!.state,
            stage: item.lane!.stage ?? null, worktree: item.lane!.worktree?.path ?? null, queueReason: item.lane!.queueReason ?? null,
            mergeState: item.lane!.mergeState ?? null, block: item.lane!.block ?? null })),
          itemTotal: items.length, itemNextOffset: itemOffset + itemLimit < items.length ? itemOffset + itemLimit : null,
          items: items.slice(itemOffset, itemOffset + itemLimit).map(item => ({ id: item.id, title: item.title, status: item.status, tokensSpent: (pipeline.metadata?.tokensByItem as Record<string, number> | undefined)?.[item.id] ?? null, stages: pipelineStageRuns(history, item.id), result: stripPipelineControlBlocks(item.result ?? '') })),
          remainingItemCount: items.filter(item => !['done', 'skipped'].includes(item.status)).length,
          remainingItems: items.filter(item => !['done', 'skipped'].includes(item.status)).slice(itemOffset, itemOffset + itemLimit).map(item => item.title) });
      }
      if (name === 'answer_pipeline_approval') {
        const pending = pendingOf(pipeline);
        if (!pending) throw new Error(pipeline.status === 'awaiting_approval'
          ? 'Orphaned approval state: no actionable request is attached. Stop this pipeline, then resume_pipeline from the saved checkpoint to issue a fresh approval.'
          : 'This pipeline is not waiting on an approval');
        // The model forwards the question; only the user's answer counts.
        const { getAgentService } = await import('./service');
        const service = getAgentService();
        if (pending.kind === 'conversation') {
          const presented = service.presentApproval(pending.requestId, context.userId, context.sessionId);
          return { id: pipeline.id, decided: false, requestId: pending.requestId, presented,
            reason: presented ? 'The original approval is shown to the user. Await their answer; do not poll.'
              : 'This approval is stale after a disconnect or restart. Stop and resume the pipeline to issue a fresh question.' };
        }
        const forwardingKey = `${pipeline.id}:${pending.requestId}`;
        if (forwardedApprovals.has(forwardingKey)) return { id: pipeline.id, decided: false, presented: true, message: 'This approval prompt is already open; wait for the user.' };
        forwardedApprovals.add(forwardingKey);
        // Return the prompt handle immediately. A tool deadline must never masquerade as a human timeout.
        const completion = service.requestApproval(
          `Pipeline stage "${pending.stage}"${pending.item ? ` (item: ${pending.item})` : ''} is waiting for approval: ` +
            `${pending.toolName ?? 'continue'}${pending.subject ? ` — ${pending.subject}` : ''}.`,
          'Allow this call and continue the stage? This prompt waits up to one hour; no answer leaves the pipeline waiting.',
          { ...context, metadata: { ...context.metadata, approvalTimeoutMs: 3_600_000 } }, ['Approve', 'Deny'],
        );
        void completion.then(async result => {
        const answer = result as { approved: boolean; response?: string; reason?: string; requestId?: string; decidedBy?: string; decidedAt?: string };
        const decision = answer.response ? replyAnswer(answer.response) : null;
        if (!decision) {
          return { id: pipeline.id, status: 'awaiting_approval', decided: false, stage: pending.stage, command: pending.subject,
            reason: answer.reason ?? 'No explicit user decision was received; the pipeline approval is still pending.' };
        }
        const approved = answer.approved && decision === 'approve';
        const current = await pipelineRepository.findById(pipeline.id);
        if (!current || pendingOf(current)?.requestId !== pending.requestId) {
          coreLogger.warn({ pipelineId: pipeline.id }, 'Approval changed while the forwarded question was open; answer not applied');
          return;
        }
        const permissions = getPermissionManager();
        const settled = approved ? await permissions.approve(pending.requestId, context.userId, 'Approved in the conversation')
          : await permissions.deny(pending.requestId, context.userId, 'Denied in the conversation');
        if (!settled && !(approved && ['paused', 'stopped'].includes(current.status) && pending.fingerprint)) {
          await pipelineRepository.updatePipeline(pipeline.id, { summary: 'The original approval is stale or already answered. Stop and resume the pipeline to issue a fresh request; no approval was applied.' });
          return;
        }
        // A walker still parked on the request takes the answer from here. After a
        // restart the boot sweep paused the run and nobody waits on the request:
        // settling its row alone would leave the stage parked forever.
        if (!approved || current.status === 'awaiting_approval') return { id: pipeline.id, approved, stage: pending.stage,
          command: pending.subject, requestId: pending.requestId, decidedBy: answer.decidedBy ?? context.userId, decidedAt: answer.decidedAt ?? new Date().toISOString() };
        // No walker holds the request any more (a restart): grant the blocked
        // call to the blocked attempt, and resume that attempt.
        const { pendingApproval: _answered, ...metadata } = (current.metadata ?? {}) as Record<string, unknown>;
        await pipelineRepository.updatePipeline(pipeline.id, { metadata: pending.toolId && pending.toolName && pending.action && pending.fingerprint
          ? withApprovedCalls(metadata, [{ toolId: pending.toolId, toolName: pending.toolName, action: pending.action, fingerprint: pending.fingerprint,
            nodeKey: pending.nodeKey, attemptId: pending.attemptId, hostServices: pending.hostServices === true, ...(pending.flowConsent ? { flowConsent: pending.flowConsent } : {}) }])
          : metadata });
        return resumeFrom(pipeline, pending.nodeKey, { attemptId: pending.attemptId });
        }).catch(error => coreLogger.error({ error, pipelineId: pipeline.id }, 'Forwarded pipeline approval failed'))
          .finally(() => forwardedApprovals.delete(forwardingKey));
        return { id: pipeline.id, status: pipeline.status, decided: false, presented: true,
          message: 'Approval prompt opened. The user decides; this tool does not wait or grant permission.' };
      }
      if (['running', 'awaiting_approval'].includes(pipeline.status)) throw new Error(`Pipeline is already ${pipeline.status}`);
      const stage = args.fromStage;
      if (stage !== undefined && typeof stage !== 'string') throw new Error('fromStage must be a stage name or key');
      const node = stage === undefined ? undefined : nodes.find(node => node.nodeKey === stage || node.name === stage);
      if (stage !== undefined && !node) throw new Error(`Unknown stage: ${stage}`);
      if (args.skipItems !== undefined) {
        if (!Array.isArray(args.skipItems) || args.skipItems.some(id => typeof id !== 'string')) throw new Error('skipItems must be plan item ids');
        if (typeof args.evidence !== 'string' || !args.evidence.trim()) throw new Error('skipItems needs evidence: the commit and check that show the work is done');
        const items = await pipelineRepository.getPlanItems(pipeline.id);
        // Every id is checked before any is written: a bad batch changes nothing.
        const unknown = (args.skipItems as string[]).filter(id => !items.some(item => item.id === id));
        if (unknown.length) throw new Error(`No plan item ${unknown.map(id => `'${id}'`).join(', ')} on this pipeline; nothing was skipped`);
        const result = `Already delivered by earlier work: ${args.evidence.trim()}`.slice(0, 4000);
        // `done` keeps its own result. The item the run stopped in (running or
        // failed) can be skipped too: the run is not walking, and the resume
        // goes on from the loop head with the next pending item.
        for (const item of items.filter(item => (args.skipItems as string[]).includes(item.id) && !['done', 'skipped'].includes(item.status))) {
          await pipelineRepository.updatePlanItem(item.id, { status: 'skipped', result });
        }
      }
      if (args.tokenBudget !== undefined || args.permissionProfile !== undefined) {
        const spent = nodes.reduce((sum, node) => sum + (node.tokensUsed ?? 0), 0);
        const budget = args.tokenBudget ?? pipeline.metadata?.tokenBudget ?? getConfig().agent.pipelineTokenBudget;
        const profile = args.permissionProfile === undefined ? undefined : proposedPipelinePermissionProfileSchema.parse(args.permissionProfile);
        if (profile) {
          const session = await sessionRepository.findById(pipeline.sessionId);
          if (!session) throw new Error('Pipeline session not found');
          // Stage shells accept the server-configured additional repositories too.
          const fs = WorkspaceFS.forSession(session, { space: context.space ?? null }, { extraAllowedPrefixes: getConfig().workspace.additionalPaths });
          for (const repo of [profile.repoPath, ...profile.repoPaths]) fs.resolve(repo);
        }
        if (typeof budget !== 'number' || !Number.isSafeInteger(budget) || budget <= spent || budget <= 0) throw new Error('tokenBudget must be a positive integer greater than recorded spend');
        const { getAgentService } = await import('./service');
        void getAgentService().requestApproval(`Resume pipeline "${pipeline.title}" with total token pool ${budget} (${spent} spent)?${profile ? `\nRun permission profile:\n${JSON.stringify(profile, null, 2)}` : ''}`,
          `Approve this run scope and token pool, then resume the saved checkpoint? ${profile ? permissionProfileDisclosure(profile) : ''} If allowCheckpointReplay is enabled, completed stage effects may repeat; uncertain outcomes still need inspection.`, context, ['Approve', 'Deny'])
          .then(async answer => {
            if (!(answer as { approved?: boolean }).approved || replyAnswer((answer as { response?: string }).response ?? '') !== 'approve') return;
            const current = await pipelineRepository.findById(pipeline.id);
            if (!current || !['paused', 'stopped', 'failed'].includes(current.status)) return;
            await pipelineRepository.updatePipeline(pipeline.id, { metadata: { ...current.metadata, tokenBudget: budget, budgetWarning: null, ...(profile ? { permissionProfile: { profile, repoPath: profile.repoPath, approvedBy: context.userId, approvedAt: new Date().toISOString() } } : {}) } });
            await resumeFrom(pipeline, node?.nodeKey, { freshAttempt: node !== undefined });
          }).catch(error => coreLogger.error({ error, pipelineId: pipeline.id }, 'Pipeline top-up failed'));
        return { id: pipeline.id, decided: false, presented: true, message: 'Run profile or token pool change awaits the user; the run has not resumed.' };
      }
      return resumeFrom(pipeline, node?.nodeKey, { freshAttempt: node !== undefined });
    },
  })).map(tool => tool.name !== 'get_pipeline_status' ? tool : {
    ...tool,
    execute: async (args: Record<string, unknown>, context: AgentContext) => {
      let timer: ReturnType<typeof setTimeout> | undefined;
      try {
        return await Promise.race([tool.execute(args, context), new Promise<never>((_, reject) => {
          timer = setTimeout(() => reject(new Error('Pipeline status read timed out after 15 seconds; storage may be unavailable. No run lock was acquired.')), 15_000);
        })]);
      } finally { clearTimeout(timer); }
    },
  });
}
