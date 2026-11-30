import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { AgentContext } from '@/core/types';
import { createPipelineRecoveryTools } from './pipeline-tools';
import { createMetaTools } from './meta-tools';
const fixture = vi.hoisted(() => ({
  recovery: vi.fn(), apply: vi.fn(), present: vi.fn(), history: vi.fn(), stop: vi.fn(), edit: vi.fn(), find: vi.fn(), nodes: vi.fn(), items: vi.fn(), checkpoints: vi.fn(), resume: vi.fn(),
  updateItem: vi.fn(), updatePipeline: vi.fn(), ask: vi.fn(), approve: vi.fn(), deny: vi.fn(), setRun: vi.fn(),
}));
vi.mock('@/db/repositories/pipeline-repository', () => ({ pipelineRepository: {
  getStageHistory: fixture.history, queueItemEdit: fixture.edit, findById: fixture.find, getNodes: fixture.nodes, getPlanItems: fixture.items, getCheckpoints: fixture.checkpoints,
  applyItemEdits: fixture.apply, updatePlanItem: fixture.updateItem, updatePipeline: fixture.updatePipeline, setRunSettings: fixture.setRun,
} }));
vi.mock('@/db/repositories/tool-action-repository', () => ({ toolActionRepository: { pipeline: fixture.recovery } }));
vi.mock('@/security/permissions', () => ({ getPermissionManager: () => ({ approve: fixture.approve, deny: fixture.deny }) }));
vi.mock('./service', () => ({ getAgentService: () => ({ requestApproval: fixture.ask, presentApproval: fixture.present }) }));
vi.mock('./pipeline-manager', () => ({ getPipelineManager: () => ({ resume: fixture.resume, stop: fixture.stop }) }));
vi.mock('./templates', () => ({ listAvailableTemplates: async () => [{ id: 'template', name: 'Build' }] }));
const context = { userId: 'owner', sessionId: 'session', workspaceId: 'workspace' } as AgentContext;
const tool = (name: string) => createPipelineRecoveryTools().find(tool => tool.name === name)!;
beforeEach(() => {
  vi.resetAllMocks();
  fixture.history.mockResolvedValue([]);
  fixture.recovery.mockResolvedValue([]);
  fixture.deny.mockResolvedValue(true);
  fixture.find.mockResolvedValue({ id: 'pipeline', userId: 'owner', sessionId: 'session', workspaceId: 'workspace', status: 'failed' });
  fixture.nodes.mockResolvedValue([{ nodeKey: 'qa', name: 'QA', status: 'failed', output: 'Checks failed\n```handoff\n{}\n```' }]);
  fixture.items.mockResolvedValue([{ title: 'done item', status: 'done' }, { title: 'remaining item', status: 'running' }]);
  fixture.checkpoints.mockResolvedValue([{ seq: 4, nodeKey: 'qa' }, { seq: 3, nodeKey: 'implementation' }]);
});
describe('pipeline recovery tools', () => {
  it('status exposes a later policy repair beside historical refusal timestamps', async () => {
    fixture.find.mockResolvedValue({ id: 'pipeline', userId: 'owner', sessionId: 'session', workspaceId: 'workspace', status: 'paused', metadata: {
      deniedRequests: [{ at: '2026-11-02T17:17:23Z', command: 'stat' }],
      policyRepair: { resolvedAt: '2026-11-02T17:27:49Z', status: 'verification_authorized' },
    } });
    expect(await tool('get_pipeline_status').execute({ id: 'pipeline' }, context)).toMatchObject({
      policyRepair: { status: 'verification_authorized' }, denialHistory: { total: 1, lastDeniedAt: '2026-11-02T17:17:23Z', denialsSinceRecordedRepair: 0 },
    });
  });
  it('returns a resume handle before replay approval is answered', async () => {
    fixture.resume.mockImplementation(async (_id, options) => { await Promise.resolve(); options.onAccepted(); return new Promise(() => {}); });
    const track = vi.fn();
    const resume = createPipelineRecoveryTools(track).find(t => t.name === 'resume_pipeline')!;
    await expect(resume.execute({ id: 'pipeline' }, context)).resolves.toMatchObject({ status: 'resuming' });
    expect(track).toHaveBeenCalledOnce();
  });
  it('bounds a stalled status read without taking a runner lock', async () => {
    vi.useFakeTimers();
    try {
      fixture.nodes.mockImplementation(() => new Promise(() => {}));
      const read = tool('get_pipeline_status').execute({ id: 'pipeline' }, context);
      const rejected = expect(read).rejects.toThrow('15 seconds');
      await vi.advanceTimersByTimeAsync(15_000);
      await rejected;
      expect(fixture.resume).not.toHaveBeenCalled();
    } finally { vi.useRealTimers(); }
  });
  it('derives running summaries from the live item, retaining per-item attempt history', async () => {
    fixture.find.mockResolvedValue({ ...context, id: 'pipeline', status: 'running', currentNodeKey: 'qa', summary: 'Waiting for old approval' });
    fixture.items.mockResolvedValue([{ id: 'i2', title: 'Phase 2', status: 'running' }]);
    fixture.history.mockResolvedValue([{ seq: 1, subjectId: 'qa', event: 'node_completed', payload: { itemId: 'i1', attemptId: 'a1', output: 'P1 passed' } },
      { seq: 2, subjectId: 'qa', event: 'spawn', payload: { itemId: 'i2', attemptId: 'a2' } }]);
    const result = await tool('get_pipeline_status').execute({ id: 'pipeline' }, context);
    expect(result).toMatchObject({ summary: 'Running at "QA" for "Phase 2".', items: [{ stages: [{ attemptId: 'a2' }] }] });
    expect(tool('get_pipeline_status').replaySafety).toBe('read_only');
  });
  it('queues session-owned plan edits without rewriting the visible work plan', async () => {
    fixture.find.mockResolvedValue({ ...context, id: 'pipeline', status: 'running' });
    await expect(tool('update_pipeline_items').execute({ id: 'pipeline', skip: ['old'], add: [{ title: 'Replacement' }], evidence: 'User replaced the old scope' }, context)).resolves.toMatchObject({ queued: true });
    expect(fixture.edit).toHaveBeenCalledWith('pipeline', expect.objectContaining({ skip: ['old'], add: [{ title: 'Replacement' }] }));
    expect(fixture.updateItem).not.toHaveBeenCalled();
  });
  it('stops a same-session pipeline started by an earlier root', async () => {
    fixture.stop.mockResolvedValue(true);
    await expect(tool('stop_pipeline').execute({ id: 'pipeline' }, context)).resolves.toMatchObject({ stopped: true, status: 'stopped', resumable: true });
    expect(fixture.stop).toHaveBeenCalledWith('pipeline', { userId: 'owner', event: 'stop_pipeline' });
  });
  it('reports remaining work and strips internal handoffs', async () => {
    const result = await tool('get_pipeline_status').execute({ id: 'pipeline' }, context);
    expect(result).toMatchObject({ remainingItems: ['remaining item'], stages: [{ output: 'Checks failed' }] });
  });
  it('omits the history query when polling current state', async () => {
    await expect(tool('get_pipeline_status').execute({ id: 'pipeline', includeHistory: false }, context)).resolves.toMatchObject({ historyIncluded: false });
    expect(fixture.history).not.toHaveBeenCalled();
  });
  it.each([{ userId: 'other' }, { sessionId: 'other' }, { workspaceId: 'other' }])('rejects a handle outside the caller scope: %o', async mismatch => {
    await expect(tool('resume_pipeline').execute({ id: 'pipeline' }, { ...context, ...mismatch })).rejects.toThrow('not found');
    expect(fixture.resume).not.toHaveBeenCalled();
  });
  it('returns once resume is accepted without waiting for execution', async () => {
    fixture.resume.mockImplementation((_id, options) => { options.onResumed(); return new Promise(() => {}); });
    expect(await tool('resume_pipeline').execute({ id: 'pipeline', fromStage: 'QA' }, context)).toMatchObject({ status: 'running', fromStage: 'qa' });
    expect(fixture.resume).toHaveBeenCalledWith('pipeline', expect.objectContaining({ fromSeq: 4 }));
  });
  it('surfaces resume validation errors without claiming the run started', async () => {
    fixture.resume.mockRejectedValue(new Error('Membership revoked'));
    await expect(tool('resume_pipeline').execute({ id: 'pipeline' }, context)).rejects.toThrow('Membership revoked');
  });
  it('does not rewind an unknown stage', async () => {
    await expect(tool('resume_pipeline').execute({ id: 'pipeline', fromStage: 'unknown' }, context)).rejects.toThrow('Unknown stage');
    expect(fixture.resume).not.toHaveBeenCalled();
  });
  it.each(['create_pipeline', 'invoke_recipe'])('returns a handle from %s while execution is still pending', async name => {
    const createAndRunPipeline = vi.fn(async (_title, _template, _description, _context, options) => {
      await Promise.resolve();
      options.onCreated('pipeline');
      return new Promise(() => {});
    });
    const create = createMetaTools({ createAndRunPipeline } as never).find(tool => tool.name === name)!;
    expect(await create.execute({ title: 'Test', templateName: 'Build', recipeName: 'Build', description: 'Build it' }, context)).toMatchObject({ id: 'pipeline', status: 'running' });
    expect(create.final).not.toBe(true);
  });
});

it('keeps the pipeline outcome available for coordinator synthesis after returning its handle', async () => {
  let finish!: (result: unknown) => void;
  const finished = new Promise(resolve => { finish = resolve; });
  const registerPendingChild = vi.fn();
  const createAndRunPipeline = vi.fn(async (_title, _template, _description, _context, options) => {
    await Promise.resolve(); options.onCreated('pipeline'); return finished;
  });
  const create = createMetaTools({ createAndRunPipeline } as never, {
    swarmRefs: { detachHookRef: { current: { registerPendingChild, pendingDetachedCount: () => 0 } }, workerRef: { current: null } },
  }).find(tool => tool.name === 'create_pipeline')!;
  await create.execute({ title: 'Build', templateName: 'Build', description: 'Implement' }, context);
  expect(registerPendingChild).toHaveBeenCalledOnce();
  fixture.find.mockResolvedValue({ status: 'completed' });
  finish({ pipelineId: 'pipeline', result: 'Verified all items' });
  expect(await registerPendingChild.mock.calls[0][0].promise).toMatchObject({
    status: 'ok', output: 'Verified all items',
  });
});

describe('a stage parked on an approval (#24)', () => {
  const pendingApproval = { requestId: 'request', stage: 'QA', nodeKey: 'qa', itemId: 'i2', item: 'remaining item',
    toolId: 'cli-native:Bash', action: 'Bash', toolName: 'Bash', subject: 'docker compose build', reason: 'Approval was not received within 5 minutes.' };
  beforeEach(() => {
    fixture.find.mockResolvedValue({ id: 'pipeline', userId: 'owner', sessionId: 'session', workspaceId: 'workspace', status: 'awaiting_approval', metadata: { pendingApproval } });
  });
  it('reports what it waits on in get_pipeline_status', async () => {
    expect(await tool('get_pipeline_status').execute({ id: 'pipeline' }, context)).toMatchObject({
      status: 'awaiting_approval', pendingApproval: { requestId: 'request', stage: 'QA', item: 'remaining item', subject: 'docker compose build' },
    });
  });
  it('does not fabricate a denial after an unanswered prompt', async () => {
    fixture.ask.mockResolvedValue({ approved: false, reason: 'Approval timed out' });
    await expect(tool('answer_pipeline_approval').execute({ id: 'pipeline' }, context)).resolves.toMatchObject({ decided: false, status: 'awaiting_approval' });
    expect(fixture.deny).not.toHaveBeenCalled();
    expect(fixture.approve).not.toHaveBeenCalled();
    expect(fixture.ask.mock.calls[0][2].metadata.approvalTimeoutMs).toBe(3_600_000);
  });
  it('answer_pipeline_approval forwards the question; only the user answer resolves the request', async () => {
    fixture.ask.mockResolvedValue({ approved: true, response: 'Approve' });
    fixture.approve.mockResolvedValue(true);
    expect(await tool('answer_pipeline_approval').execute({ id: 'pipeline' }, context)).toMatchObject({ presented: true, decided: false });
    await vi.waitFor(() => expect(fixture.approve).toHaveBeenCalled());
    expect(fixture.ask.mock.calls[0][0]).toContain('docker compose build');
    expect(fixture.approve).toHaveBeenCalledWith('request', 'owner', expect.any(String));
    fixture.ask.mockResolvedValue({ approved: true, response: 'Deny' });
    expect(await tool('answer_pipeline_approval').execute({ id: 'pipeline' }, context)).toMatchObject({ presented: true, decided: false });
    await vi.waitFor(() => expect(fixture.deny).toHaveBeenCalled());
    expect(fixture.deny).toHaveBeenCalledWith('request', 'owner', expect.any(String));
    expect(fixture.resume).not.toHaveBeenCalled();
  });
  it('after a restart, approving grants the blocked call to the blocked attempt and resumes that attempt', async () => {
    const parked = { ...pendingApproval, attemptId: 'attempt-1', fingerprint: 'f'.repeat(64), hostServices: false, workerRequestId: 'worker-request' };
    // The boot sweep paused the run; the request row is still pending, so settling it succeeds.
    fixture.find.mockResolvedValue({ id: 'pipeline', userId: 'owner', sessionId: 'session', workspaceId: 'workspace', status: 'paused', metadata: { pendingApproval: parked } });
    fixture.checkpoints.mockResolvedValue([{ seq: 9, nodeKey: 'qa', state: { attemptId: 'attempt-2' } }, { seq: 7, nodeKey: 'qa', state: { attemptId: 'attempt-1' } }]);
    fixture.ask.mockResolvedValue({ approved: true, response: 'Approve' });
    fixture.approve.mockResolvedValue(true);
    fixture.resume.mockImplementation((_id, options) => { options.onResumed(); return new Promise(() => {}); });
    await tool('answer_pipeline_approval').execute({ id: 'pipeline' }, context);
    await vi.waitFor(() => expect(fixture.updatePipeline).toHaveBeenCalled());
    expect(fixture.updatePipeline).toHaveBeenCalledWith('pipeline', { metadata: { approvedCalls: [{
      toolId: 'cli-native:Bash', toolName: 'Bash', action: 'Bash', fingerprint: parked.fingerprint, nodeKey: 'qa', attemptId: 'attempt-1', hostServices: false,
    }] } });
    await vi.waitFor(() => expect(fixture.resume).toHaveBeenCalledWith('pipeline', expect.objectContaining({ fromSeq: 7 })));
  });
});

it('resume_pipeline marks items already delivered as skipped, with evidence (#23)', async () => {
  fixture.items.mockResolvedValue([{ id: 'i1', title: 'done item', status: 'done' }, { id: 'i2', title: 'fixed earlier', status: 'pending' }]);
  fixture.resume.mockImplementation((_id, options) => { options.onResumed(); return new Promise(() => {}); });
  await expect(tool('resume_pipeline').execute({ id: 'pipeline', skipItems: ['i2'] }, context)).rejects.toThrow('evidence');
  await tool('resume_pipeline').execute({ id: 'pipeline', skipItems: ['i2'], evidence: 'bc453de, npm test exit 0' }, context);
  expect(fixture.updateItem).toHaveBeenCalledWith('i2', { status: 'skipped', result: expect.stringContaining('bc453de') });
  fixture.updateItem.mockClear();
  await expect(tool('resume_pipeline').execute({ id: 'pipeline', skipItems: ['i2', 'nope'], evidence: 'bc453de' }, context)).rejects.toThrow("'nope'");
  expect(fixture.updateItem).not.toHaveBeenCalled();
});

it('returns the existing loop approval immediately, without inventing a second question (#45)', async () => {
  fixture.find.mockResolvedValue({ id: 'pipeline', userId: 'owner', sessionId: 'session', workspaceId: 'workspace',
    status: 'awaiting_approval', metadata: { pendingApproval: { kind: 'conversation', requestId: 'loop-question', nodeKey: 'loop1' } } });
  fixture.present.mockReturnValue(true);
  expect(await tool('answer_pipeline_approval').execute({ id: 'pipeline' }, context)).toMatchObject({ requestId: 'loop-question', presented: true, decided: false });
  expect(fixture.ask).not.toHaveBeenCalled();
  expect(fixture.approve).not.toHaveBeenCalled();
});
it('makes an orphaned or stale approval actionable without claiming an instant timeout (#45/#51)', async () => {
  fixture.find.mockResolvedValue({ id: 'pipeline', userId: 'owner', sessionId: 'session', workspaceId: 'workspace', status: 'awaiting_approval', metadata: {} });
  expect(await tool('get_pipeline_status').execute({ id: 'pipeline' }, context)).toMatchObject({ recovery: { action: expect.stringContaining('resume_pipeline') } });
  await expect(tool('answer_pipeline_approval').execute({ id: 'pipeline' }, context)).rejects.toThrow('Orphaned');
  fixture.find.mockResolvedValue({ id: 'pipeline', userId: 'owner', sessionId: 'session', workspaceId: 'workspace', status: 'paused',
    metadata: { pendingApproval: { kind: 'conversation', requestId: 'expired' } } });
  fixture.present.mockReturnValue(false);
  expect(await tool('answer_pipeline_approval').execute({ id: 'pipeline' }, context)).toMatchObject({ presented: false, reason: expect.stringContaining('stale') });
});
it('opens a top-up prompt without resuming or raising spend before the user approves (#41)', async () => {
  let answer!: (value: unknown) => void;
  fixture.ask.mockReturnValue(new Promise(resolve => { answer = resolve; }));
  fixture.nodes.mockResolvedValue([{ tokensUsed: 80 }]);
  const result = await tool('resume_pipeline').execute({ id: 'pipeline', tokenBudget: 200 }, context);
  expect(result).toMatchObject({ presented: true, decided: false });
  expect(fixture.updatePipeline).not.toHaveBeenCalled();
  expect(fixture.resume).not.toHaveBeenCalled();
  answer({ approved: false });
});


it('never advertises a skipped previous item environment error as the current Testing block (#61)', async () => {
  fixture.find.mockResolvedValue({ id: 'pipeline', userId: 'owner', sessionId: 'session', workspaceId: 'workspace', status: 'paused',
    metadata: { environmentBlock: { itemId: 'old', nodeKey: 'testing', attemptId: 'old-attempt', reason: 'Playwright missing' } } });
  fixture.items.mockResolvedValue([{ id: 'old', status: 'skipped' }, { id: 'next', status: 'running' }]);
  fixture.checkpoints.mockResolvedValue([{ seq: 9, nodeKey: 'testing', state: { currentItemId: 'next', attemptId: 'next-attempt' } }]);
  expect(await tool('get_pipeline_status').execute({ id: 'pipeline' }, context)).toMatchObject({ environmentBlock: null });
  fixture.find.mockResolvedValue({ id: 'pipeline', userId: 'owner', sessionId: 'session', workspaceId: 'workspace', status: 'paused',
    metadata: { environmentBlock: { itemId: 'next', nodeKey: 'testing', attemptId: 'next-attempt', reason: 'Database unavailable' } } });
  expect(await tool('get_pipeline_status').execute({ id: 'pipeline' }, context)).toMatchObject({ environmentBlock: { itemId: 'next', attemptId: 'next-attempt' } });
});

it('edits and reopens failed-run items in place before resume (#63/#68)', async () => {
  const result = await tool('update_pipeline_items').execute({ id: 'pipeline', reopen: ['phase7'],
    update: [{ id: 'phase7', detail: 'User waived the wait; all data is test data.', acceptance: ['Cutover checks pass'] }], evidence: 'User decision on the waiting period' }, context);
  expect(result).toMatchObject({ applied: true, appliesAt: 'before_resume', reopen: ['phase7'] });
  expect(fixture.apply).toHaveBeenCalledWith('pipeline');
  expect(fixture.edit).toHaveBeenCalledWith('pipeline', expect.objectContaining({ update: [{ id: 'phase7', detail: expect.any(String), acceptance: ['Cutover checks pass'] }] }));
  expect(fixture.resume).not.toHaveBeenCalled();
});
it('names uncertain recovery records in both status and the resume handle (#64)', async () => {
  fixture.recovery.mockResolvedValue([{ id: 'record1', toolName: 'shell__run', status: 'uncertain' }, { id: 'completed', status: 'completed' }]);
  expect(await tool('get_pipeline_status').execute({ id: 'pipeline' }, context)).toMatchObject({ recoveryRequired: [{ id: 'record1', toolName: 'shell__run' }] });
  fixture.resume.mockImplementation(async (_id, opts) => { opts.onAccepted(); return new Promise(() => {}); });
  expect(await tool('resume_pipeline').execute({ id: 'pipeline' }, context)).toMatchObject({ status: 'resuming', recoveryRequired: [{ id: 'record1' }] });
});
it('pages newest history first and offers a cursor to older approval events', async () => {
  fixture.history.mockResolvedValue(Array.from({ length: 75 }, (_, index) => ({ seq: index + 1, subjectId: 'qa', event: index === 0 ? 'approval' : 'spawn', payload: {} })));
  const latest = await tool('get_pipeline_status').execute({ id: 'pipeline' }, context) as { history: Array<{ seq: number }>; historyNextBeforeSeq: number };
  expect(latest.history[0].seq).toBe(56);
  expect(latest.history.at(-1)?.seq).toBe(75);
  const oldest = await tool('get_pipeline_status').execute({ id: 'pipeline', historyBeforeSeq: latest.historyNextBeforeSeq, historyLimit: 50 }, context) as { historyNextBeforeSeq: number };
  expect(oldest.historyNextBeforeSeq).toBe(6);
  expect(await tool('get_pipeline_status').execute({ id: 'pipeline', historyBeforeSeq: 6 }, context)).toMatchObject({ history: [expect.objectContaining({ event: 'approval', seq: 1 }), ...Array.from({ length: 4 }, (_, i) => expect.objectContaining({ seq: i + 2 }))] });
});

it.each(['repoPath', 'repoPaths'])('accepts a configured external repo in %s using the real filesystem resolver (#54)', async field => {
  const { mkdtempSync, mkdirSync, rmSync } = await import('node:fs');
  const { tmpdir } = await import('node:os');
  const { join } = await import('node:path');
  const { getConfig } = await import('@/config');
  const { sessionRepository } = await import('@/db/repositories/session-repository');
  const root = mkdtempSync(join(tmpdir(), 'octi-profile-scope-'));
  const workspace = join(root, 'octipus'); const external = join(root, 'moco-rebuild');
  mkdirSync(workspace); mkdirSync(external);
  const previous = getConfig().workspace.additionalPaths;
  getConfig().workspace.additionalPaths = [external];
  const session = vi.spyOn(sessionRepository, 'findById').mockResolvedValue({ id: 'session', userId: 'owner', context: { devMode: true, projectPath: workspace } } as never);
  fixture.ask.mockResolvedValue({ approved: false });
  try {
    const profile = { repoPath: field === 'repoPath' ? external : workspace, repoPaths: field === 'repoPaths' ? [external] : [], commands: ['pnpm test'] };
    expect(await tool('resume_pipeline').execute({ id: 'pipeline', permissionProfile: profile }, context)).toMatchObject({ presented: true });
    expect(fixture.ask).toHaveBeenCalled();
    expect(fixture.resume).not.toHaveBeenCalled();
  } finally { session.mockRestore(); getConfig().workspace.additionalPaths = previous; rmSync(root, { recursive: true, force: true }); }
});

it.each(['unconfigured', 'space'])('rejects an external profile repo when %s access forbids it (#54)', async scope => {
  const { mkdtempSync, mkdirSync, rmSync } = await import('node:fs');
  const { tmpdir } = await import('node:os');
  const { join } = await import('node:path');
  const { randomUUID } = await import('node:crypto');
  const { getConfig } = await import('@/config');
  const { sessionRepository } = await import('@/db/repositories/session-repository');
  const { noteSharedWorkspace, forgetWorkspaceRow } = await import('@/security/workspace-fs');
  const root = mkdtempSync(join(tmpdir(), 'octi-profile-denied-'));
  const workspace = join(root, 'octipus'); const external = join(root, 'moco-rebuild');
  mkdirSync(workspace); mkdirSync(external);
  const previous = getConfig().workspace.additionalPaths;
  getConfig().workspace.additionalPaths = scope === 'space' ? [external] : [];
  const workspaceId = scope === 'space' ? randomUUID() : 'workspace';
  if (scope === 'space') noteSharedWorkspace(workspaceId);
  const session = vi.spyOn(sessionRepository, 'findById').mockResolvedValue({ id: 'session', userId: 'owner', workspaceId, context: { devMode: true, projectPath: workspace } } as never);
  const scoped = { ...context, workspaceId, ...(scope === 'space' ? { space: { workspaceId, role: 'owner' } } : {}) } as AgentContext;
  fixture.find.mockResolvedValue({ id: 'pipeline', userId: 'owner', sessionId: 'session', workspaceId, status: 'failed' });
  try {
    await expect(tool('resume_pipeline').execute({ id: 'pipeline', permissionProfile: { repoPath: external, commands: ['pnpm test'] } }, scoped)).rejects.toThrow(/outside workspace/);
    expect(fixture.ask).not.toHaveBeenCalled();
    expect(fixture.resume).not.toHaveBeenCalled();
  } finally { session.mockRestore(); forgetWorkspaceRow(workspaceId); getConfig().workspace.additionalPaths = previous; rmSync(root, { recursive: true, force: true }); }
});

describe('create_pipeline clientRequestId (retry key)', () => {
  it('a retry on a later turn returns the pipeline already created instead of starting another', async () => {
    const { initializeStorage } = await import('@/db/storage');
    initializeStorage({ mode: 'embedded' });
    let n = 0;
    const createAndRunPipeline = vi.fn(async (_title, _template, _description, _context, options) => {
      await Promise.resolve(); options.onCreated(`pipeline-${++n}`); return new Promise(() => {});
    });
    const args = { title: 'Build', templateName: 'Build', description: 'Implement', clientRequestId: 'req-1' };
    const turn = () => createMetaTools({ createAndRunPipeline } as never).find(tool => tool.name === 'create_pipeline')!;
    const first = turn();
    expect(await first.execute(args, context)).toMatchObject({ id: 'pipeline-1', status: 'running' });
    // Same turn: the per-turn gate replays the result for the same key …
    expect(await first.execute(args, context)).toMatchObject({ id: 'pipeline-1' });
    // … and still refuses a second pipeline without it.
    await expect(first.execute({ ...args, clientRequestId: undefined }, context)).rejects.toThrow('already been created');
    // A later turn (new tool set, gate reset) with the same key.
    fixture.find.mockResolvedValue({ id: 'pipeline-1', status: 'running_stage' });
    expect(await turn().execute(args, context)).toMatchObject({ id: 'pipeline-1', status: 'running_stage', replayed: true });
    expect(createAndRunPipeline).toHaveBeenCalledOnce();
    // The key reused for a different request is refused, not run.
    expect(await turn().execute({ ...args, description: 'Something else' }, context)).toContain('already used for a different');
    expect(createAndRunPipeline).toHaveBeenCalledOnce();
  });

  it('two calls with one key in the same turn start one pipeline; params key order does not matter', async () => {
    const { initializeStorage } = await import('@/db/storage');
    initializeStorage({ mode: 'embedded' });
    const createAndRunPipeline = vi.fn(async (_title, _template, _description, _context, options) => {
      await new Promise(r => setTimeout(r, 20)); options.onCreated('pipeline-c'); return new Promise(() => {});
    });
    const args = { title: 'Build', templateName: 'Build', description: 'Implement', params: { a: 1, b: 2 }, clientRequestId: 'req-concurrent' };
    const tool = createMetaTools({ createAndRunPipeline } as never).find(t => t.name === 'create_pipeline')!;
    const [a, b] = await Promise.all([tool.execute(args, context), tool.execute(args, context)]);
    expect(a).toMatchObject({ id: 'pipeline-c' });
    expect(b).toMatchObject({ id: 'pipeline-c' });
    fixture.find.mockResolvedValue({ id: 'pipeline-c', status: 'running' });
    const later = createMetaTools({ createAndRunPipeline } as never).find(t => t.name === 'create_pipeline')!;
    expect(await later.execute({ ...args, params: { b: 2, a: 1 } }, context)).toMatchObject({ id: 'pipeline-c', replayed: true });
    expect(createAndRunPipeline).toHaveBeenCalledOnce();
  });
});

it('parallel lanes use the run repoPath, not a non-git session project, and refuse the raise without one (#32)', async () => {
  const { mkdtempSync, mkdirSync, rmSync, realpathSync } = await import('node:fs');
  const { execFileSync } = await import('node:child_process');
  const { tmpdir } = await import('node:os');
  const { join } = await import('node:path');
  const { getConfig } = await import('@/config');
  const { sessionRepository } = await import('@/db/repositories/session-repository');
  const { runRepoPath } = await import('./pipeline-lanes');
  const root = realpathSync(mkdtempSync(join(tmpdir(), 'octi-run-repo-')));
  const project = join(root, 'docker-services'); const repo = join(root, 'octipus-rust');
  mkdirSync(project); mkdirSync(repo);
  execFileSync('git', ['init', '-q', repo]);
  const previous = getConfig().workspace.additionalPaths;
  getConfig().workspace.additionalPaths = [repo];
  const session = vi.spyOn(sessionRepository, 'findById').mockResolvedValue({ id: 'session', userId: 'owner', context: { devMode: true, projectPath: project } } as never);
  fixture.find.mockResolvedValue({ id: 'pipeline', userId: 'owner', sessionId: 'session', workspaceId: 'workspace', status: 'running', metadata: {} });
  try {
    await expect(tool('update_pipeline_items').execute({ id: 'pipeline', maxParallelItems: 3, evidence: 'user: go 3' }, context)).rejects.toThrow(/not a git repository root.*repoPath/);
    expect(fixture.setRun).not.toHaveBeenCalled();
    await expect(tool('update_pipeline_items').execute({ id: 'pipeline', repoPath: project, evidence: 'user' }, context)).rejects.toThrow(/not a git repository root/);
    expect(await tool('update_pipeline_items').execute({ id: 'pipeline', repoPath: repo, maxParallelItems: 3, evidence: 'user' }, context)).toMatchObject({ repoPath: repo, maxParallelItems: 3 });
    expect(fixture.setRun).toHaveBeenCalledWith('pipeline', { repoPath: repo });
    expect(fixture.setRun).toHaveBeenCalledWith('pipeline', { maxParallelItems: 3 });
    fixture.setRun.mockClear();
    fixture.find.mockResolvedValue({ id: 'pipeline', userId: 'owner', sessionId: 'session', workspaceId: 'workspace', status: 'running', metadata: { repoPath: repo } });
    expect(await tool('update_pipeline_items').execute({ id: 'pipeline', maxParallelItems: 2, evidence: 'user' }, context)).toMatchObject({ maxParallelItems: 2 });
    expect(runRepoPath({ repoPath: repo, permissionProfile: { repoPath: project } })).toBe(repo);
    expect(runRepoPath({ permissionProfile: { repoPath: repo } })).toBe(repo);
    expect(runRepoPath({})).toBeNull();
  } finally { session.mockRestore(); getConfig().workspace.additionalPaths = previous; rmSync(root, { recursive: true, force: true }); }
});
