/**
 * Node side of tests/pipeline_walk_parity.rs: runs each scenario through the
 * real `PipelineManager` (src/core/agent/pipeline-manager.ts) against the
 * database in DATABASE_URL, with the same boundaries stubbed as
 * src/core/agent/pipeline-loop.test.ts: the stage worker (`spawnWorker`),
 * the approval channel (`requestApproval`) and the replay review on resume
 * (`actionRecovery.reviewPipeline`). Prints one JSON line: per scenario the
 * pipeline id, the worker calls, the questions asked and each human
 * question's approval title, options and form fields. The Rust test reads
 * every persisted effect (rows, checkpoints, edges) from the database itself.
 *
 *   pipeline-walk-peer.ts '<json {userId, sessionId, templates, scenarios}>'
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { closeDb, executeRaw, initializeDb } from '@/db/postgres';

interface Answer { approved: boolean; response?: string; reason?: string }
interface Scenario {
  name: string;
  template: string;
  /** Stage name → replies in order; the last repeats. */
  replies: Record<string, string[]>;
  /** Stage name → call indexes (per stage, 0-based) that break the stage contract. */
  contractFail?: Record<string, number[]>;
  /** Stage name → call index at which the worker stops the pipeline. */
  stopAt?: Record<string, number>;
  /** Who stops at `stopAt`; absent = a system stop. */
  stopActor?: { userId: string; event: string };
  /** Stage name → call index at which the worker requests a pause. */
  pauseAt?: Record<string, number>;
  answers: Answer[];
  attended?: boolean;
  /** Stage name → [call index, SQL run before that call; `$PIPELINE` = the quoted id]. */
  sqlAt?: Record<string, [number, string]>;
  /** Stage name → tokens each call reports. */
  tokens?: Record<string, number>;
  /** Stage name → call indexes that report an uncertain action (`act-1`). */
  uncertain?: Record<string, number[]>;
  /** Stage name → call indexes whose counters report no command run. */
  noCommands?: Record<string, number[]>;
  /** Stage name → call index → the error the worker throws. */
  fail?: Record<string, Record<string, string>>;
  /** Stage name → the class of that error: an unknown role, an interruption, or a quota message. */
  failKind?: Record<string, 'role' | 'interrupted' | 'quota'>;
  /** Resume after the first run ends, this many times. */
  resumes?: number;
  /** Stage name → call indexes that write a file into the session's project (a dev-mode temp dir). */
  writeAt?: Record<string, number[]>;
  /** `agent.evidenceHooks` for this scenario; `$PROJECT` is its dev-mode project directory. */
  evidenceHooks?: Array<{ name: string; command: string; root: string }>;
  /** `security.executionEnvironments` while this scenario runs. */
  environments?: unknown[];
  /** Merged into the session's context while this scenario runs. */
  sessionContext?: Record<string, unknown>;
  /** The run's `context.workspaceId`. */
  workspaceId?: string;
  /** SQL run before the scenario starts and after it ends. */
  setupSql?: string;
  teardownSql?: string;
}
interface Call { stage: string; item: string | null; feedback: boolean; contract: boolean; repair: boolean; decision: boolean; correction: boolean; recheck: boolean; verify: boolean; readOnly: boolean; coordinator: boolean; hooks: boolean; hookRepair: boolean }

const input = JSON.parse(process.argv[2]) as { userId: string; sessionId: string; templates: Record<string, unknown[]>; scenarios: Scenario[] };
await initializeDb();
try {
  for (const [name, steps] of Object.entries(input.templates)) {
    await executeRaw(`INSERT INTO pipeline_templates (user_id, name, is_preset, steps)
      VALUES (NULL, '${name}', true, '${JSON.stringify(steps).replace(/'/g, "''")}'::jsonb)`);
  }
  const { PipelineManager } = await import('@/core/agent/pipeline-manager');
  const { getAgentService } = await import('@/core/agent/index');
  const { pipelineRepository } = await import('@/db/repositories/pipeline-repository');
  const { actionRecovery } = await import('@/core/action-recovery');
  const { UnknownRoleError } = await import('@/core/agent/role-registry');
  const { WorkerInterruptedError } = await import('@/core/interruption');
  const { getConfig } = await import('@/config/index');
  const agentConfig = getConfig().agent as { evidenceHooks?: unknown[] };
  const securityConfig = getConfig().security as { executionEnvironments?: unknown[] };
  const manager = new PipelineManager();
  const service = getAgentService() as unknown as Record<string, unknown>;
  (actionRecovery as unknown as Record<string, unknown>).reviewPipeline = async () => {};

  let scenario: Scenario;
  /** The scenario's dev-mode project directory, when it writes files. */
  let project: string | undefined;
  let calls: Call[];
  let asks: string[];
  let questions: unknown[];
  let fields: unknown;
  let answers: Answer[];
  const perStage = new Map<string, number>();

  // `human_input_required` carries the form fields; pass every event through.
  const emit = (service.emit as (e: { type: string; data?: { event?: string; fields?: unknown } }) => void).bind(service);
  service.emit = (e: { type: string; data?: { event?: string; fields?: unknown } }) => {
    if (e.type === 'pipeline_event' && e.data?.event === 'human_input_required') fields = e.data.fields;
    return emit(e);
  };
  service.requestApproval = async (summary: string, question: string, _ctx: unknown, options?: string[], kind?: string) => {
    if (kind === 'question') questions.push({ title: summary, question, options: options ?? null, fields });
    asks.push(kind === 'question' ? 'human' : summary.startsWith('Provider quota') ? 'quota' : options?.includes('Continue Anyway') ? 'qa_escalation'
      : options?.includes('Skip') ? 'step' : options?.includes('Pause') ? 'budget' : 'plan');
    return answers.shift() ?? { approved: false, response: 'Abort Pipeline' };
  };
  service.spawnWorker = async (_role: string, text: string, _stageContext: string, context: { stageName?: string; metadata?: Record<string, unknown> },
    options?: { onCounters?: (c: unknown) => void; onTokens?: (t: number) => void }) => {
    const stage = context.stageName ?? '';
    const pipelineId = String(context.metadata?.pipelineId);
    const n = perStage.get(stage) ?? 0;
    perStage.set(stage, n + 1);
    calls.push({
      stage,
      item: /CURRENT PLAN ITEM \(#\d+\): ([^\n]*)/.exec(text)?.[1] ?? null,
      feedback: text.startsWith('Previous attempt had issues:'),
      contract: text.includes('Previous attempt failed its stage contract'),
      repair: text.includes('Your audit REPORT below was rejected'),
      decision: text.includes('RECORDED USER DECISION'),
      correction: text.includes('ENVIRONMENT REPORT NEEDS CORRECTION'),
      recheck: text.includes('RECHECK: '),
      verify: text.includes('VERIFY COMMAND'),
      readOnly: text.startsWith('READ-ONLY STAGE: '),
      coordinator: text.includes('Coordinator verified these visible-plan checks'),
      hooks: text.includes('EVIDENCE HOOKS (run by the pipeline'),
      hookRepair: text.includes("The project's evidence hooks failed against your work"),
    });
    const sql = scenario.sqlAt?.[stage];
    if (sql && sql[0] === n) await executeRaw(sql[1].replaceAll('$PIPELINE', `'${pipelineId}'`));
    if (scenario.stopAt?.[stage] === n) await manager.stop(pipelineId, scenario.stopActor);
    if (scenario.pauseAt?.[stage] === n) await manager.pause(pipelineId);
    if (project && scenario.writeAt?.[stage]?.includes(n)) await writeFile(join(project, `probe-${n}.txt`), 'probe');
    const broken = scenario.contractFail?.[stage]?.includes(n);
    options?.onCounters?.({ filesChanged: 0, commandsRun: broken || scenario.noCommands?.[stage]?.includes(n) ? 0 : 1, toolCalls: 1, toolErrors: 0, approvalsRequired: 0,
      approvalsDenied: 0, autoApproved: 0, permissionDenials: 0, byName: {},
      ...(scenario.uncertain?.[stage]?.includes(n) ? { uncertainActionIds: ['act-1'] } : {}) });
    if (scenario.tokens?.[stage]) options?.onTokens?.(scenario.tokens[stage]);
    const failure = scenario.fail?.[stage]?.[String(n)];
    if (failure) {
      const kind = scenario.failKind?.[stage];
      if (kind === 'role') throw new UnknownRoleError('ghost');
      if (kind === 'interrupted') throw new WorkerInterruptedError({ reason: 'shutdown', actor: 'system', at: '2026-12-04T00:00:00.000Z' });
      throw new Error(failure);
    }
    if (stage === 'Plan') {
      if ((await pipelineRepository.getPlanItems(pipelineId)).length) return 'retained existing plan';
      await pipelineRepository.addPlanItems([
        { pipelineId, ordinal: 0, title: 'item one' },
        { pipelineId, ordinal: 1, title: 'item two' },
      ]);
      return 'planned 2 items';
    }
    const scripted = scenario.replies[stage];
    if (!scripted?.length) return `${stage} ok`;
    const reply = (scripted.length > 1 ? scripted.shift() : scripted[0]) as string;
    if (!reply.includes('{{item1}}')) return reply;
    const second = (await pipelineRepository.getPlanItems(pipelineId)).find(item => item.ordinal === 1);
    return reply.replaceAll('{{item1}}', second?.id ?? '');
  };

  const out = [];
  for (const s of input.scenarios) {
    scenario = structuredClone(s);
    calls = [];
    asks = [];
    questions = [];
    answers = scenario.answers;
    fields = undefined;
    perStage.clear();
    project = undefined;
    if (s.writeAt || s.evidenceHooks) {
      project = await mkdtemp(join(tmpdir(), 'walk-peer-'));
      await executeRaw(`UPDATE sessions SET context = COALESCE(context, '{}'::jsonb)
        || jsonb_build_object('devMode', true, 'projectPath', '${project.replace(/'/g, "''")}') WHERE id = '${input.sessionId}'`);
    }
    if (s.setupSql) await executeRaw(s.setupSql);
    if (s.sessionContext) await executeRaw(`UPDATE sessions SET context = COALESCE(context, '{}'::jsonb)
      || '${JSON.stringify(s.sessionContext).replace(/'/g, "''")}'::jsonb WHERE id = '${input.sessionId}'`);
    securityConfig.executionEnvironments = s.environments ?? [];
    const dir = project ?? '';
    agentConfig.evidenceHooks = (s.evidenceHooks ?? []).map(hook => ({ name: hook.name,
      command: hook.command.replaceAll('$PROJECT', dir), root: hook.root.replaceAll('$PROJECT', dir) }));
    const context = { userId: input.userId, sessionId: input.sessionId, agentId: 'orch-parity',
      ...(s.attended === undefined ? {} : { attended: s.attended }), ...(s.workspaceId ? { workspaceId: s.workspaceId } : {}),
      ...(s.sessionContext ? { metadata: s.sessionContext } : {}) };
    const { pipelineId } = await manager.createAndRun('orch-parity', input.sessionId, input.userId, s.name, s.template, `parity ${s.name}`,
      context as never);
    // What each run (the first and every resume) left saved, before the next.
    const snapshots: unknown[] = [];
    const snapshot = async () => {
      const p = await manager.getPipeline(pipelineId);
      const nodes = (await pipelineRepository.getNodes(pipelineId)).sort((a, b) => a.ordinal - b.ordinal);
      const items = (await pipelineRepository.getPlanItems(pipelineId)).sort((a, b) => a.ordinal - b.ordinal);
      snapshots.push({
        status: p?.status, summaryHead: (p?.summary ?? '').split('\n')[0], asks: asks.length, calls: calls.length,
        nodes: nodes.map(n => [n.name, n.visits, n.status]), items: items.map(i => [i.title, i.status]),
      });
    };
    await snapshot();
    for (let i = 0; i < (s.resumes ?? 0); i++) {
      await manager.resume(pipelineId);
      await snapshot();
    }
    agentConfig.evidenceHooks = [];
    securityConfig.executionEnvironments = [];
    if (s.sessionContext) await executeRaw(`UPDATE sessions SET context = context - ${Object.keys(s.sessionContext).map(k => `'${k}'`).join(' - ')} WHERE id = '${input.sessionId}'`);
    if (s.teardownSql) await executeRaw(s.teardownSql);
    if (project) {
      await executeRaw(`UPDATE sessions SET context = context - 'devMode' - 'projectPath' WHERE id = '${input.sessionId}'`);
      await rm(project, { recursive: true, force: true });
    }
    out.push({ name: s.name, pipelineId, calls, asks, questions, snapshots });
  }
  console.log(JSON.stringify(out));
} finally {
  await closeDb();
}
